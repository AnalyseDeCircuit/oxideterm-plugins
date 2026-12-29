// Package sdk implements the OxideTerm process protocol over JSON Lines.
package sdk

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"sync"
	"sync/atomic"
)

const MaxFrame = 4 << 20

var ErrFrameSize = errors.New("frame exceeds 4 MiB")

type Object = map[string]any

type Host struct {
	pluginID string
	out      io.Writer
	mu       sync.Mutex
	seq      atomic.Uint64

	pendingMu sync.Mutex
	pending   map[string]chan json.RawMessage
}

func NewHost(out io.Writer, pluginID string) *Host {
	return &Host{pluginID: pluginID, out: out, pending: make(map[string]chan json.RawMessage)}
}

func (h *Host) nextID(kind string) string {
	return fmt.Sprintf("%s-%s-%d", h.pluginID, kind, h.seq.Add(1))
}

type HostError struct {
	Code, Message string
}

func (e *HostError) Error() string { return e.Code + ": " + e.Message }

func (h *Host) sendCall(id, namespace, method string, args Object) error {
	return h.frame(nil, Object{"type": "callHostApi", "requestId": id,
		"namespace": namespace, "method": method, "args": args})
}

func (h *Host) Call(ctx context.Context, namespace, method string, args Object) (json.RawMessage, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	id := h.nextID("call")
	reply := make(chan json.RawMessage, 1)
	h.pendingMu.Lock()
	if h.pending == nil {
		h.pendingMu.Unlock()
		return nil, io.ErrClosedPipe
	}
	h.pending[id] = reply
	h.pendingMu.Unlock()
	defer func() {
		h.pendingMu.Lock()
		delete(h.pending, id)
		h.pendingMu.Unlock()
	}()

	if err := h.sendCall(id, namespace, method, args); err != nil {
		return nil, err
	}
	select {
	case <-ctx.Done():
		return nil, ctx.Err()
	case raw, ok := <-reply:
		if !ok {
			return nil, io.ErrClosedPipe
		}
		defer clear(raw)
		var result struct {
			Status string
			Value  json.RawMessage
			Error  *HostError
		}
		if err := json.Unmarshal(raw, &result); err != nil {
			return nil, err
		}
		if result.Status == "ok" {
			return result.Value, nil
		}
		if result.Status == "error" && result.Error != nil {
			return nil, result.Error
		}
		return nil, errors.New("invalid host response")
	}
}

func (h *Host) shutdown() {
	h.pendingMu.Lock()
	defer h.pendingMu.Unlock()
	for _, ch := range h.pending {
		close(ch)
	}
	h.pending = nil
}

func (h *Host) resolve(requestID, result json.RawMessage) {
	var id string
	if json.Unmarshal(requestID, &id) == nil {
		h.pendingMu.Lock()
		ch := h.pending[id]
		delete(h.pending, id)
		h.pendingMu.Unlock()
		if ch != nil {
			ch <- result
			return
		}
	}
	clear(result)
}

func (h *Host) frame(id any, payload Object) error {
	b, err := json.Marshal(Object{"protocolVersion": 1, "requestId": id, "payload": payload})
	if err != nil {
		return err
	}
	b = append(b, '\n')
	defer clear(b)
	if len(b) > MaxFrame {
		return ErrFrameSize
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	n, err := h.out.Write(b)
	if err == nil && n != len(b) {
		return io.ErrShortWrite
	}
	return err
}

func (h *Host) reply(id any, value any, code string) error {
	result := Object{"status": "ok", "value": value}
	if code != "" {
		// Neither internal errors nor request data belong in protocol diagnostics.
		result = Object{"status": "error", "error": Object{"code": code, "message": "Check the connection settings and plugin status.", "recoverable": true}}
	}
	return h.frame(id, Object{"requestId": id, "result": result})
}

func (h *Host) RegisterTabSchema(instanceID string, schema Object) error {
	return h.frame(nil, Object{"type": "registerContribution", "registration": Object{
		"registrationId": h.pluginID + "-" + instanceID, "kind": "tab", "pluginId": h.pluginID,
		"metadata": Object{"connectionId": instanceID, "schema": schema},
	}})
}

func (h *Host) UpdateConnectionState(instanceID, status, summary, errMsg, parentNodeID string) error {
	var problem, parent any
	if errMsg != "" {
		problem = errMsg
	}
	if parentNodeID != "" {
		parent = parentNodeID
	}
	return h.sendCall(h.nextID("state"), "pluginConnection", "updateState", Object{
		"instanceId": instanceID, "status": status, "summary": summary, "error": problem, "parentNodeId": parent,
	})
}
