package sdk

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"os"
	"strconv"
	"sync"
	"time"
)

func timeoutMillis(deadline time.Time, fallback int64) int64 {
	if deadline.IsZero() {
		return fallback
	}
	return min(30000, max(1, time.Until(deadline).Milliseconds()))
}

func (h *Host) DialSSH(ctx context.Context, nodeID, host string, port uint16) (net.Conn, error) {
	deadline, _ := ctx.Deadline()
	raw, err := h.Call(ctx, "sshStream", "open", Object{
		"nodeId": nodeID, "host": host, "port": port, "timeoutMs": timeoutMillis(deadline, 10000),
	})
	if err != nil {
		return nil, err
	}
	var opened struct{ StreamID string }
	if json.Unmarshal(raw, &opened) != nil || opened.StreamID == "" {
		return nil, errors.New("invalid SSH stream ID")
	}
	// The dial context expires after the handshake, not at stream close.
	closeCtx, cancel := context.WithCancelCause(context.Background())
	return &sshStreamConn{
		host: h, id: opened.StreamID, remote: sshAddr(net.JoinHostPort(host, strconv.Itoa(int(port)))),
		closeCtx: closeCtx, cancel: cancel,
	}, nil
}

type sshAddr string

func (a sshAddr) Network() string { return "ssh-stream" }
func (a sshAddr) String() string  { return string(a) }

type sshStreamConn struct {
	host      *Host
	id        string
	remote    sshAddr
	closeCtx  context.Context
	cancel    context.CancelCauseFunc
	closeOnce sync.Once

	readMu, writeMu             sync.Mutex
	readDeadline, writeDeadline streamDeadline
	unread                      []byte
	eof                         bool
}

func (c *sshStreamConn) LocalAddr() net.Addr  { return sshAddr("ssh-stream") }
func (c *sshStreamConn) RemoteAddr() net.Addr { return c.remote }

// Each direction has at most one active operation. Moving a deadline must
// reschedule its timer without resending a write or discarding a pending read.
type streamDeadline struct {
	mu     sync.Mutex
	when   time.Time
	timer  *time.Timer
	cancel context.CancelCauseFunc
}

func (d *streamDeadline) set(t time.Time) {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.when = t
	d.arm()
}

func (d *streamDeadline) arm() {
	if d.timer != nil {
		d.timer.Stop()
		d.timer = nil
	}
	if d.when.IsZero() || d.cancel == nil {
		return
	}
	if delay := time.Until(d.when); delay <= 0 {
		d.cancel(os.ErrDeadlineExceeded)
	} else {
		d.timer = time.AfterFunc(delay, func() {
			d.mu.Lock()
			defer d.mu.Unlock()
			// An earlier timer may already have fired when the deadline moved.
			if d.cancel != nil && !d.when.IsZero() && !time.Now().Before(d.when) {
				d.cancel(os.ErrDeadlineExceeded)
			}
		})
	}
}

func (d *streamDeadline) begin(parent context.Context) (context.Context, time.Time) {
	d.mu.Lock()
	defer d.mu.Unlock()
	ctx, cancel := context.WithCancelCause(parent)
	d.cancel = cancel
	d.arm()
	return ctx, d.when
}

func (d *streamDeadline) end() {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.cancel(nil)
	d.cancel = nil
	d.arm()
}

func (c *sshStreamConn) SetDeadline(t time.Time) error {
	c.readDeadline.set(t)
	c.writeDeadline.set(t)
	return context.Cause(c.closeCtx)
}

func (c *sshStreamConn) SetReadDeadline(t time.Time) error {
	c.readDeadline.set(t)
	return context.Cause(c.closeCtx)
}

func (c *sshStreamConn) SetWriteDeadline(t time.Time) error {
	c.writeDeadline.set(t)
	return context.Cause(c.closeCtx)
}

func (c *sshStreamConn) Read(p []byte) (int, error) {
	c.readMu.Lock()
	defer c.readMu.Unlock()
	for {
		if err := context.Cause(c.closeCtx); err != nil {
			return 0, err
		}
		if len(p) == 0 || len(c.unread) > 0 {
			n := copy(p, c.unread)
			c.unread = c.unread[n:]
			return n, nil
		}
		if c.eof {
			return 0, io.EOF
		}
		ctx, deadline := c.readDeadline.begin(c.closeCtx)
		raw, err := c.host.Call(ctx, "sshStream", "read", Object{
			"streamId": c.id, "maxBytes": min(len(p), 64<<10), "timeoutMs": timeoutMillis(deadline, 30000),
		})
		if ctx.Err() != nil && err != nil {
			err = context.Cause(ctx)
		}
		c.readDeadline.end()
		if err != nil {
			return 0, err
		}
		var result struct {
			DataBase64    []byte
			EOF, TimedOut bool
		}
		// encoding/json decodes base64 strings directly into byte slices.
		if err := json.Unmarshal(raw, &result); err != nil {
			return 0, err
		}
		if !result.TimedOut && len(result.DataBase64) == 0 && !result.EOF {
			return 0, io.ErrNoProgress
		}
		c.unread, c.eof = result.DataBase64, result.EOF
	}
}

func (c *sshStreamConn) Write(p []byte) (int, error) {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	ctx, _ := c.writeDeadline.begin(c.closeCtx)
	defer c.writeDeadline.end()
	if err := context.Cause(ctx); err != nil {
		return 0, err
	}
	n := 0
	for n < len(p) {
		chunk := p[n : n+min(len(p)-n, 128<<10)]
		raw, err := c.host.Call(ctx, "sshStream", "write", Object{
			"streamId": c.id, "dataBase64": chunk,
		})
		if ctx.Err() != nil && err != nil {
			return n, context.Cause(ctx)
		}
		if err != nil {
			return n, err
		}
		var result struct{ BytesWritten int }
		if err := json.Unmarshal(raw, &result); err != nil {
			return n, err
		}
		if result.BytesWritten <= 0 || result.BytesWritten > len(chunk) {
			return n, io.ErrShortWrite
		}
		n += result.BytesWritten
	}
	return n, nil
}

func (c *sshStreamConn) Close() error {
	c.closeOnce.Do(func() {
		c.cancel(net.ErrClosed)
		// Run may itself be closing the session. Bound the send, but never
		// wait for an acknowledgement that only Run can read.
		sent := make(chan struct{})
		go func() {
			id := c.host.nextID("close")
			_ = c.host.sendCall(id, "sshStream", "close", Object{"streamId": c.id})
			close(sent)
		}()
		select {
		case <-sent:
		case <-time.After(2 * time.Second):
		}
	})
	return nil
}
