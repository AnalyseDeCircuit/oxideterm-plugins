package sdk

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"sync"
	"testing"
)

type probe struct{ events *[]string }

func (p probe) InitialSchema() Object { return Object{"kind": "workbench"} }

func (p probe) Start()               { *p.events = append(*p.events, "start") }
func (p probe) TrySend(e Event) bool { *p.events = append(*p.events, e.ControlID); return true }

func (p probe) Close() { *p.events = append(*p.events, "close") }

func TestLifecycle(t *testing.T) {
	const activate = `{"type":"activate","permissions":{"capabilities":["ui.write","credentials.raw.read"]}}`
	const open = `{"type":"dispatchCommand","command":"connection.open","args":{"instanceId":"a","typeId":"example","credentials":{"root/password":"secret!"}}}`
	const click = `{"type":"sendEvent","event":{"name":"ui.event","payload":{"surfaceId":"a","controlId":"run","type":"click"}}}`
	const closeRequest = `{"type":"dispatchCommand","command":"connection.close","args":{"instanceId":"a"}}`
	var input, output bytes.Buffer
	kinds := []string{`{"type":"activate"}`, `{"type":"activate","permissions":{"capabilities":["ui.write"]}}`, open, activate,
		`{"type":"health"}`, open, click, open, closeRequest, click, open, `{"type":"cancelRequest"}`, `{"type":"deactivate"}`, open}
	for i, k := range kinds {
		fmt.Fprintf(&input, "{\"protocolVersion\":1,\"payload\":{\"requestId\":%d,\"kind\":%s}}\n", i, k)
		if i == 5 {
			fmt.Fprintln(&input, `{"protocolVersion":1,"payload":{"requestId":"org.example.plugin-state-1","result":{"status":"ok","value":null}}}`)
		}
	}
	var events []string
	err := Run(&input, NewHost(&output, "org.example.plugin"), func(h *Host, a OpenArgs) (Session, string) {
		if a.Credentials["root/password"] != "secret!" || a.TypeID != "example" {
			t.Fatal("missing open arguments")
		}
		return probe{&events}, ""
	})
	if err != nil || strings.Contains(output.String(), "secret!") {
		t.Fatal("protocol failure or credential disclosure", err)
	}
	if !slices.Equal(events, []string{"start", "run", "close", "start", "close", "start", "close"}) {
		t.Fatal(events)
	}
	replies, ready := 0, 0
	for _, line := range bytes.Split(bytes.TrimSpace(output.Bytes()), []byte{'\n'}) {
		var f struct {
			ProtocolVersion int
			RequestID       *int
			Payload         struct {
				Type      string
				RequestID int
				Result    struct {
					Status string
					Error  struct{ Code string }
					Value  Object
				}
			}
		}
		if err := json.Unmarshal(line, &f); err != nil {
			t.Fatal(err)
		}
		if f.ProtocolVersion != 1 {
			t.Fatal("version")
		}
		if f.Payload.Type == "runtimeReady" && f.RequestID == nil {
			ready++
			continue
		}
		if f.RequestID == nil || *f.RequestID != replies || f.Payload.RequestID != replies {
			t.Fatal("request mismatch", string(line))
		}
		result := f.Payload.Result
		switch replies {
		case 0, 2:
			if result.Error.Code != "permission_denied" {
				t.Fatal(string(line))
			}
		case 9:
			if result.Error.Code != "instance_closed" {
				t.Fatal(string(line))
			}
		default:
			if result.Status != "ok" {
				t.Fatal(string(line))
			}
		}
		if replies == 4 && result.Value["ok"] != true {
			t.Fatal("health")
		}
		if replies == 5 && (result.Value["kind"] != "workbench" || result.Value["status"] != "connecting") {
			t.Fatal("open")
		}
		replies++
	}
	if ready != 2 || replies != 13 {
		t.Fatal(ready, replies)
	}
}

func TestFraming(t *testing.T) {
	var out bytes.Buffer
	frame := `{"protocolVersion":1,"payload":{"kind":{"type":"health"},"requestId":"x"}}`
	if err := Run(strings.NewReader(frame+strings.Repeat(" ", MaxFrame-len(frame)-1)+"\n"), NewHost(&out, "org.example.plugin"), nil); err != nil || out.Len() == 0 {
		t.Fatal(err)
	}
	out.Reset()
	if err := Run(strings.NewReader(strings.Repeat("x", MaxFrame+1)), NewHost(&out, "org.example.plugin"), nil); !errors.Is(err, ErrFrameSize) {
		t.Fatal(err)
	}
	if err := NewHost(&out, "org.example.plugin").RegisterTabSchema("x", Object{"body": strings.Repeat("x", MaxFrame)}); !errors.Is(err, ErrFrameSize) || out.Len() != 0 {
		t.Fatal("oversized frame was not rejected")
	}
	if err := Run(strings.NewReader(`{"protocolVersion":2}`), NewHost(&out, "org.example.plugin"), nil); err == nil {
		t.Fatal("accepted unsupported protocol")
	}
}

func TestConcurrentPublications(t *testing.T) {
	var out bytes.Buffer
	host := NewHost(&out, "org.example.plugin")
	var wg sync.WaitGroup
	for i := range 64 {
		wg.Go(func() {
			id := fmt.Sprint(i)
			if err := host.UpdateConnectionState(id, "connected", "example", "", ""); err != nil {
				t.Error(err)
			}
			if err := host.RegisterTabSchema(id, Object{"kind": "workbench"}); err != nil {
				t.Error(err)
			}
		})
	}
	wg.Wait()
	calls, tabs := map[string]bool{}, map[string]bool{}
	for _, line := range bytes.Split(bytes.TrimSpace(out.Bytes()), []byte{'\n'}) {
		var f struct {
			Payload struct {
				Type, RequestID, Method, Namespace string
				Registration                       struct {
					RegistrationID, PluginID, Kind string
					Metadata                       struct {
						ConnectionID string
						Schema       Object
					}
				}
			}
		}
		if err := json.Unmarshal(line, &f); err != nil {
			t.Fatal(err)
		}
		p := f.Payload
		switch p.Type {
		case "callHostApi":
			if p.Method != "updateState" || p.Namespace != "pluginConnection" {
				t.Fatal(string(line))
			}
			calls[p.RequestID] = true
		case "registerContribution":
			r := p.Registration
			if r.Kind != "tab" || r.PluginID != "org.example.plugin" || r.RegistrationID != "org.example.plugin-"+r.Metadata.ConnectionID || r.Metadata.Schema["kind"] != "workbench" {
				t.Fatal(string(line))
			}
			tabs[r.RegistrationID] = true
		}
	}
	if len(tabs) != 64 || len(calls) != 64 {
		t.Fatal("missing frames or duplicate host request IDs")
	}
}
