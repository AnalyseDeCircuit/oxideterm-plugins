package sdk

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"testing"
	"testing/synctest"
	"time"
)

type apiCall struct {
	Type, Namespace, Method string
	RequestID               any
	Args                    struct {
		NodeID, Host, StreamID    string
		Port, TimeoutMs, MaxBytes int
		DataBase64                []byte
	}
}

type wire struct {
	t     *testing.T
	in    *io.PipeWriter
	host  *Host
	calls chan apiCall
}

func (w *wire) Write(b []byte) (int, error) {
	var frame struct {
		ProtocolVersion int
		RequestID       any
		Payload         apiCall
	}
	if err := json.Unmarshal(b, &frame); err != nil {
		return 0, err
	}
	if frame.Payload.Type == "callHostApi" {
		if id, ok := frame.Payload.RequestID.(string); !ok || id == "" || frame.ProtocolVersion != 1 || frame.RequestID != nil {
			w.t.Error("invalid callHostApi envelope")
		}
		w.calls <- frame.Payload
	}
	return len(b), nil
}

func runWire(t *testing.T) *wire {
	reader, writer := io.Pipe()
	w := &wire{t: t, in: writer, calls: make(chan apiCall, 16)}
	go func() {
		defer reader.Close()
		var events []string
		err := Run(reader, NewHost(w, "org.example.tunnel"), func(h *Host, _ OpenArgs) (Session, string) {
			w.host = h
			return probe{&events}, ""
		})
		if err != nil {
			t.Error(err)
		}
	}()
	fmt.Fprintln(writer, `{"protocolVersion":1,"payload":{"requestId":1,"kind":{"type":"activate","permissions":{"capabilities":["ui.write"]}}}}`)
	fmt.Fprintln(writer, `{"protocolVersion":1,"payload":{"requestId":2,"kind":{"type":"dispatchCommand","command":"connection.open","args":{"instanceId":"example"}}}}`)
	synctest.Wait()
	return w
}

func (w *wire) next(method string) apiCall {
	w.t.Helper()
	synctest.Wait()
	select {
	case c := <-w.calls:
		if c.Method != method || c.Namespace != "sshStream" {
			w.t.Fatalf("want sshStream.%s, got %s.%s", method, c.Namespace, c.Method)
		}
		if method != "open" && c.Args.StreamID != "stream" {
			w.t.Fatal("wrong stream")
		}
		return c
	default:
		w.t.Fatalf("missing %s call", method)
		return apiCall{}
	}
}

func (w *wire) reply(c apiCall, result string) {
	w.t.Helper()
	_, err := fmt.Fprintf(w.in, "{\"protocolVersion\":1,\"requestId\":%q,\"payload\":{\"requestId\":%q,\"result\":%s}}\n", c.RequestID, c.RequestID, result)
	if err != nil {
		w.t.Fatal(err)
	}
}

func TestCallRouting(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		w := runWire(t)
		defer w.in.Close()
		var value json.RawMessage
		var first, second error
		go func() { value, first = w.host.Call(t.Context(), "sshStream", "open", Object{}) }()
		a := w.next("open")
		go func() { _, second = w.host.Call(t.Context(), "sshStream", "open", Object{}) }()
		b := w.next("open")
		if a.RequestID == b.RequestID {
			t.Fatal("duplicate request IDs")
		}
		w.reply(b, `{"status":"error","error":{"code":"denied","message":"unavailable"}}`)
		w.reply(b, `{"status":"ok","value":"duplicate"}`)
		w.reply(a, `{"status":"ok","value":{"streamId":"first"}}`)
		synctest.Wait()
		var problem *HostError
		if first != nil || string(value) != `{"streamId":"first"}` || !errors.As(second, &problem) ||
			problem.Code != "denied" || problem.Message != "unavailable" {
			t.Fatal(string(value), first, second)
		}
		ctx, cancel := context.WithCancel(t.Context())
		go func() { _, first = w.host.Call(ctx, "sshStream", "open", Object{}) }()
		late := w.next("open")
		cancel()
		synctest.Wait()
		if !errors.Is(first, context.Canceled) || len(w.host.pending) != 0 {
			t.Fatal("pending call survived cancellation")
		}
		w.reply(late, `{"status":"ok","value":null}`)
	})
}

func TestRunStopsPendingCalls(t *testing.T) {
	for _, stop := range []string{"EOF", "kill", "deactivate"} {
		t.Run(stop, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				w := runWire(t)
				defer w.in.Close()
				done := make(chan error, 2)
				for range 2 {
					go func() {
						_, err := w.host.DialSSH(t.Context(), "node", "localhost", 3306)
						done <- err
					}()
					if w.next("open").Args.TimeoutMs != 10000 {
						t.Fatal("default dial timeout")
					}
				}
				if stop == "EOF" {
					w.in.Close()
				} else {
					fmt.Fprintf(w.in, "{\"protocolVersion\":1,\"payload\":{\"requestId\":3,\"kind\":{\"type\":%q}}}\n", stop)
				}
				synctest.Wait()
				if len(done) != 2 || <-done == nil || <-done == nil {
					t.Fatal("pending dials were not stopped")
				}
				if _, err := w.host.Call(t.Context(), "sessions", "getActiveNodes", Object{}); err == nil {
					t.Fatal("call after shutdown")
				}
			})
		})
	}
}

func (w *wire) dial() net.Conn {
	ctx, cancel := context.WithTimeout(w.t.Context(), time.Minute)
	defer cancel()
	var conn net.Conn
	var err error
	go func() { conn, err = w.host.DialSSH(ctx, "node", "::1", 3306) }()
	open := w.next("open")
	if a := open.Args; a.NodeID != "node" || a.Host != "::1" || a.Port != 3306 || a.TimeoutMs != 30000 {
		w.t.Fatalf("bad dial: %+v", a)
	}
	w.reply(open, `{"status":"ok","value":{"streamId":"stream"}}`)
	synctest.Wait()
	if err != nil || conn == nil || conn.LocalAddr().Network() != "ssh-stream" || conn.RemoteAddr().String() != "[::1]:3306" {
		w.t.Fatal("dial", err)
	}
	return conn
}

func TestStreamDuplex(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		w := runWire(t)
		defer w.in.Close()
		conn := w.dial()
		defer conn.Close()
		buf := make([]byte, 2)
		var nr, nw int
		var readErr, writeErr error
		go func() { nr, readErr = conn.Read(buf) }()
		read := w.next("read")
		if read.Args.MaxBytes != 2 || read.Args.TimeoutMs != 30000 {
			t.Fatal("read limits")
		}
		data := bytes.Repeat([]byte{0, 255, 7}, 50000)
		go func() { nw, writeErr = conn.Write(data) }()
		// Keep the read outstanding while the host acknowledges a partial write.
		for _, part := range []struct{ offset, size, ack int }{{0, 131072, 131071}, {131071, 18929, 18929}} {
			write := w.next("write")
			if !bytes.Equal(write.Args.DataBase64, data[part.offset:part.offset+part.size]) {
				t.Fatal("wrong write chunk")
			}
			w.reply(write, fmt.Sprintf(`{"status":"ok","value":{"streamId":"stream","bytesWritten":%d}}`, part.ack))
		}
		synctest.Wait()
		if nw != len(data) || writeErr != nil {
			t.Fatal(nw, writeErr)
		}
		w.reply(read, `{"status":"ok","value":{"streamId":"stream","dataBase64":"YWJjZA==","eof":true}}`)
		synctest.Wait()
		if nr != 2 || string(buf) != "ab" || readErr != nil {
			t.Fatal(nr, string(buf), readErr)
		}
		if n, err := conn.Read(buf); n != 2 || string(buf) != "cd" || err != nil {
			t.Fatal("lost unread bytes")
		}
		if n, err := conn.Read(buf); n != 0 || err != io.EOF {
			t.Fatal(n, err)
		}
		go func() { nw, writeErr = conn.Write(data[:1]) }()
		w.reply(w.next("write"), `{"status":"ok","value":{"streamId":"stream","bytesWritten":0}}`)
		synctest.Wait()
		if nw != 0 || writeErr != io.ErrShortWrite {
			t.Fatal("accepted a stalled write")
		}
	})
}

func TestStreamDeadlinesAndClose(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		w := runWire(t)
		defer w.in.Close()
		conn := w.dial()
		buf := make([]byte, 128<<10)
		reads, writes := make(chan error, 1), make(chan error, 1)
		read := func() { _, err := conn.Read(buf); reads <- err }
		write := func() { _, err := conn.Write([]byte("x")); writes <- err }
		conn.SetReadDeadline(time.Now().Add(time.Second))
		go read()
		first := w.next("read")
		if first.Args.MaxBytes != 64<<10 || first.Args.TimeoutMs != 1000 {
			t.Fatal("read limits")
		}
		w.reply(first, `{"status":"ok","value":{"streamId":"stream","timedOut":true}}`)
		w.next("read")
		conn.SetReadDeadline(time.Now().Add(2 * time.Second))
		time.Sleep(time.Second)
		synctest.Wait()
		if len(reads) != 0 || len(w.calls) != 0 {
			t.Fatal("deadline extension interrupted the read")
		}
		time.Sleep(time.Second)
		if <-reads != os.ErrDeadlineExceeded {
			t.Fatal("read deadline")
		}
		conn.SetDeadline(time.Time{})
		go read()
		w.next("read")
		go write()
		w.next("write")
		conn.SetWriteDeadline(time.Now().Add(-time.Second))
		if <-writes != os.ErrDeadlineExceeded {
			t.Fatal("write deadline")
		}
		conn.SetReadDeadline(time.Now().Add(-time.Second))
		if <-reads != os.ErrDeadlineExceeded {
			t.Fatal("past read deadline")
		}
		conn.SetDeadline(time.Time{})
		go read()
		w.next("read")
		go write()
		w.next("write")
		conn.Close()
		conn.Close()
		w.next("close")
		if <-reads != net.ErrClosed || <-writes != net.ErrClosed || len(w.calls) != 0 || len(w.host.pending) != 0 {
			t.Fatal("close did not interrupt I/O exactly once")
		}
	})
}
