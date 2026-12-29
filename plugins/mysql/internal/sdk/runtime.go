package sdk

import (
	"bufio"
	"encoding/json"
	"errors"
	"io"
	"slices"
	"sync"
)

type OpenArgs struct {
	InstanceID, TypeID string
	Config             Object
	Credentials        map[string]string
}

type Event struct {
	SurfaceID, SectionID, ControlID, Type string
	Value                                 any
}

// Start runs only after the open reply. Close must stop all publications before
// returning: a reconnect can immediately reuse the same surface ID.
type Session interface {
	InitialSchema() Object
	Start()
	TrySend(Event) bool
	Close()
}

type Factory func(*Host, OpenArgs) (Session, string)

type request struct {
	ProtocolVersion int
	Payload         struct {
		RequestID json.RawMessage
		Result    json.RawMessage
		Kind      *struct {
			Type, Command string
			Permissions   struct{ Capabilities []string }
			Args          OpenArgs
			Event         struct {
				Name    string
				Payload Event
			}
		}
	}
}

func Run(in io.Reader, host *Host, open Factory) error {
	reader := bufio.NewReaderSize(in, MaxFrame)
	sessions := map[string]Session{}
	closeAll := sync.OnceFunc(func() {
		// No more replies can be routed while we wait for sessions to stop.
		host.shutdown()
		var wg sync.WaitGroup
		for _, s := range sessions {
			wg.Go(s.Close)
		}
		clear(sessions)
		wg.Wait()
	})
	defer closeAll()
	var active, credentials bool
	for {
		line, err := reader.ReadSlice('\n')
		if err == bufio.ErrBufferFull {
			clear(line)
			return ErrFrameSize
		}
		if err != nil && (err != io.EOF || len(line) == 0) {
			if err == io.EOF {
				return nil
			}
			return err
		}
		var req request
		err = json.Unmarshal(line, &req)
		clear(line)
		if err != nil || req.ProtocolVersion != 1 {
			return errors.New("invalid protocol frame")
		}
		p := req.Payload
		if p.Kind == nil && p.Result != nil {
			host.resolve(p.RequestID, p.Result)
			continue
		}
		k := p.Kind
		if k == nil {
			return errors.New("missing request kind")
		}
		var value any
		var code string
		var start Session
		stopping := false
		switch {
		case k.Type == "activate":
			caps := k.Permissions.Capabilities
			active = slices.Contains(caps, "ui.write")
			credentials = slices.Contains(caps, "credentials.raw.read")
			if !active {
				code = "permission_denied"
				break
			}
			if err := host.frame(nil, Object{"type": "runtimeReady"}); err != nil {
				return err
			}
			value = Object{"activated": true}
		case k.Type == "health":
			value = Object{"ok": true}
		case k.Type == "kill" || k.Type == "deactivate":
			stopping = true
			closeAll()
		case active && k.Type == "dispatchCommand":
			a := k.Args
			id := a.InstanceID
			switch {
			case k.Command == "connection.close":
				if old := sessions[id]; old != nil {
					old.Close()
					delete(sessions, id)
				}
			case k.Command == "connection.open" && id != "":
				if sessions[id] == nil && len(sessions) >= 16 {
					code = "instance_limit"
					break
				}
				if len(a.Credentials) > 0 && !credentials {
					code = "permission_denied"
					break
				}
				start, code = open(host, a)
				if code != "" {
					break
				}
				if old := sessions[id]; old != nil {
					old.Close()
				}
				sessions[id] = start
				value = Object{"kind": "workbench", "status": "connecting", "schema": start.InitialSchema()}
			default:
				code = "unsupported_command"
			}
		case active && k.Type == "sendEvent":
			if k.Event.Name == "ui.event" {
				event := k.Event.Payload
				if s := sessions[event.SurfaceID]; s == nil {
					code = "instance_closed"
				} else if !s.TrySend(event) {
					code = "queue_full"
				}
			}
		case k.Type == "cancelRequest":
		// Commands acknowledge dispatch, not operation completion. UI cancellation is a separate event.
		default:
			code = "unsupported_request"
		}
		clear(k.Args.Credentials)
		if err := host.reply(p.RequestID, value, code); err != nil {
			return err
		}
		if stopping {
			return nil
		}
		if start != nil && code == "" {
			start.Start()
		}
	}
}
