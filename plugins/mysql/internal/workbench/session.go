package workbench

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sdk"
	db "github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver"
)

type session struct {
	host         *sdk.Host
	id           string
	cfg          sessionConfig
	parentNodeID string
	connect      db.ConnectFunc
	adapter      db.Adapter
	ctx          context.Context
	stop         context.CancelFunc
	workers      sync.WaitGroup
	events       chan sdk.Event
	results      chan completion
	model
}

type model struct {
	status, tab                      string
	readOnly, sshUnavailable         bool
	treeFilter                       string
	schemas                          []string
	tables                           []db.TableSummary
	request                          db.BrowseRequest
	structure                        *db.TableStructure
	data, output                     *db.ResultSet
	sql, sqlSeed, filter, filterSeed string
	meta, query                      operation
}

// Each lane has its own generation. Refreshing the catalog must not cancel
// a running SQL statement or invalidate its eventual result.
type operation struct {
	seq    uint64
	cancel context.CancelFunc
	notice string
}

func (op *operation) invalidate() {
	op.seq++
	if op.cancel != nil {
		op.cancel()
		op.cancel = nil
	}
	op.notice = ""
}

type completion struct {
	op    *operation
	seq   uint64
	apply func()
}

func newSession(h *sdk.Host, id string, c sessionConfig, dial db.ConnectFunc) *session {
	ctx, cancel := context.WithCancel(context.Background())
	return &session{host: h, id: id, cfg: c, connect: dial, ctx: ctx, stop: cancel,
		events: make(chan sdk.Event, 32), results: make(chan completion),
		model: model{status: "connecting", tab: "browse", readOnly: c.ReadOnly, request: db.BrowseRequest{Limit: 100}}}
}

func (s *session) InitialSchema() sdk.Object { return s.schema() }
func (s *session) Start()                    { s.workers.Go(s.run) }

func (s *session) TrySend(e sdk.Event) bool {
	select {
	case s.events <- e:
		return true
	default:
		return false
	}
}

func (s *session) Close() {
	s.stop()
	s.workers.Wait()
	if s.adapter != nil {
		s.adapter.Close()
	}
	s.cfg.Password = ""
}

func (s *session) state(status, problem string) {
	s.status = status
	if s.host.UpdateConnectionState(s.id, status, fmt.Sprintf("%s:%d", s.cfg.Host, s.cfg.Port), problem, s.parentNodeID) != nil {
		s.stop()
	}
}

func (s *session) publish() {
	err := s.host.RegisterTabSchema(s.id, s.schema())
	if errors.Is(err, sdk.ErrFrameSize) {
		err = s.host.RegisterTabSchema(s.id, workbench(s.header(), alert("oversize")))
	}
	if err != nil {
		s.stop()
	}
}

func (s *session) activeNode(ctx context.Context) (string, error) {
	raw, err := s.host.Call(ctx, "sessions", "getActiveNodes", sdk.Object{})
	if err != nil {
		return "", err
	}
	var nodes []struct{ NodeID, SavedConnectionID, ConnectionState string }
	if err := json.Unmarshal(raw, &nodes); err != nil {
		return "", err
	}
	var fallback string
	for _, node := range nodes {
		if node.NodeID == "" || (node.ConnectionState != "connected" && node.ConnectionState != "active") {
			continue
		}
		if node.SavedConnectionID == s.cfg.SSHConnectionID {
			return node.NodeID, nil
		}
		if node.NodeID == s.cfg.SSHConnectionID {
			fallback = node.NodeID
		}
	}
	return fallback, nil
}

func (s *session) resolveNode(ctx context.Context) (string, error) {
	if id, err := s.activeNode(ctx); id != "" || err != nil {
		return id, err
	}
	if _, err := s.host.Call(ctx, "connections", "connect", sdk.Object{"connectionId": s.cfg.SSHConnectionID}); err != nil {
		return "", err
	}
	ticker := time.NewTicker(250 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return "", ctx.Err()
		case <-ticker.C:
			if id, err := s.activeNode(ctx); id != "" || err != nil {
				return id, err
			}
		}
	}
}

// Pool and cancellation dials can outlive the initial connection context.
// Cancel both those dials and any live stream I/O when the session stops.
type sessionConn struct {
	net.Conn
	stop func() bool
}

func (c *sessionConn) Close() error {
	c.stop()
	return c.Conn.Close()
}

func (s *session) dialSSH(dialCtx context.Context, _ string, addr string) (net.Conn, error) {
	host, portStr, err := net.SplitHostPort(addr)
	if err != nil {
		return nil, err
	}
	port, err := strconv.ParseUint(portStr, 10, 16)
	if err != nil || port == 0 {
		return nil, db.ErrConfig
	}
	ctx, cancel := context.WithCancel(dialCtx)
	defer cancel()
	stop := context.AfterFunc(s.ctx, cancel)
	defer stop()
	if err := s.ctx.Err(); err != nil {
		return nil, err
	}
	conn, err := s.host.DialSSH(ctx, s.parentNodeID, host, uint16(port))
	if err != nil {
		return nil, err
	}
	return &sessionConn{conn, context.AfterFunc(s.ctx, func() { conn.Close() })}, nil
}

func (s *session) open(ctx context.Context) (db.Adapter, error) {
	cfg := s.cfg.ConnectConfig
	if s.cfg.SSHConnectionID != "" {
		id, err := s.resolveNode(ctx)
		if err != nil {
			return nil, err
		}
		s.parentNodeID = id
		s.state("connecting", "")
		cfg.DialFunc = s.dialSSH
	}
	return s.connect(ctx, cfg)
}

func (s *session) run() {
	s.state("connecting", "")
	ctx, cancel := context.WithTimeout(s.ctx, s.cfg.Timeout)
	adapter, err := s.open(ctx)
	cancel()
	s.cfg.Password = ""
	s.adapter = adapter
	if s.ctx.Err() != nil {
		return
	}
	if err != nil {
		if s.cfg.SSHConnectionID != "" && s.parentNodeID == "" {
			s.sshUnavailable = true
			s.state("failed", "SSH connection unavailable.")
		} else {
			s.state("failed", "Database connection failed.")
		}
		s.publish()
		return
	}
	s.state("connected", "")
	s.load(refresh)
	s.publish()
	for {
		select {
		case <-s.ctx.Done():
			return
		case e := <-s.events:
			if !s.handle(e) {
				continue
			}
		case result := <-s.results:
			if result.seq != result.op.seq {
				continue
			}
			result.op.invalidate()
			result.apply()
		}
		if s.ctx.Err() == nil {
			s.publish()
		}
	}
}

// Only the actor mutates the model. Workers receive snapshots and return
// closures which are applied on the actor after the generation check.
func (s *session) start(op *operation, work func(context.Context) func()) {
	op.invalidate()
	ctx, cancel := context.WithCancel(s.ctx)
	op.cancel = cancel
	seq := op.seq
	s.workers.Go(func() {
		defer cancel()
		done := completion{op, seq, work(ctx)}
		select {
		case s.results <- done:
		case <-s.ctx.Done():
		}
	})
}

type loadKind int

const (
	refresh loadKind = iota
	changeSchema
	changeTable
	page
)

func (s *session) load(kind loadKind) {
	r, schemas, tables := s.request, s.schemas, s.tables
	initial := len(schemas) == 0
	if kind != page {
		s.structure = nil
	}
	s.data = nil
	// A size change during a table switch must still load its structure.
	if kind == page && s.structure == nil {
		kind = changeTable
	}
	s.start(&s.meta, func(ctx context.Context) func() {
		ctx, cancel := context.WithTimeout(ctx, 60*time.Second)
		defer cancel()
		var err error
		if kind == refresh {
			schemas, err = s.adapter.ListSchemas(ctx)
			if err == nil && !slices.Contains(schemas, r.Schema) {
				r = db.BrowseRequest{Limit: r.Limit}
				if slices.Contains(schemas, s.cfg.Database) {
					r.Schema = s.cfg.Database
				} else if len(schemas) > 0 {
					r.Schema = schemas[0]
				}
			}
		}
		if err == nil && kind <= changeSchema {
			tables = nil
			if r.Schema != "" {
				tables, err = s.adapter.ListTables(ctx, r.Schema)
				if err == nil && tables == nil {
					tables = []db.TableSummary{}
				}
			}
			if !hasTable(tables, r.Table) {
				r = db.BrowseRequest{Schema: r.Schema, Limit: r.Limit}
				// Show a first page on open, but a database click selects just that database.
				if kind == refresh && initial && len(tables) > 0 {
					r.Table = tables[0].Name
				}
			}
		}
		var structure *db.TableStructure
		if err == nil && kind != page && r.Table != "" {
			structure, err = s.adapter.DescribeTable(ctx, r.Schema, r.Table)
		}
		problem := "meta_error"
		var data *db.ResultSet
		if err == nil && r.Table != "" {
			problem = "browse_error"
			data, err = s.adapter.BrowseTable(ctx, r)
		}
		return func() {
			if kind != page {
				s.structure = structure
			}
			if s.request.Schema != r.Schema || s.request.Table != r.Table {
				s.filter, s.filterSeed = "", ""
			}
			s.schemas, s.tables, s.request, s.data = schemas, tables, r, data
			if err != nil {
				s.meta.notice = notice(err, problem)
			}
		}
	})
}

func hasTable(tables []db.TableSummary, name string) bool {
	return slices.ContainsFunc(tables, func(t db.TableSummary) bool { return t.Name == name })
}

func notice(err error, fallback string) string {
	if errors.Is(err, db.ErrTooLarge) {
		return "oversize"
	}
	return fallback
}

func (s *session) execute(explain bool) {
	if s.query.cancel != nil || s.status != "connected" {
		return
	}
	sql := strings.TrimSpace(s.sql)
	s.output = nil
	if sql == "" || len(s.sql) > 256<<10 {
		s.query.notice = "invalid_sql"
		return
	}
	s.start(&s.query, func(ctx context.Context) func() {
		var result *db.ResultSet
		var err error
		if explain {
			result, err = s.adapter.ExplainQuery(ctx, sql)
		} else {
			var q *db.QueryResult
			q, err = s.adapter.ExecuteQuery(ctx, sql)
			if q != nil {
				result = q.ResultSet
			}
		}
		return func() {
			if errors.Is(err, db.ErrLost) {
				s.state("degraded", "SQL session lost. Reconnect to continue.")
				return
			}
			if err != nil {
				s.query.notice = notice(err, "query_error")
				return
			}
			s.output = result
		}
	})
}

func (s *session) selectObject(id string) bool {
	r := db.BrowseRequest{Limit: s.request.Limit}
	kind := changeSchema
	if schema, ok := strings.CutPrefix(id, "db:"); ok {
		if !slices.Contains(s.schemas, schema) {
			return false
		}
		r.Schema = schema
		s.tables = nil
	} else {
		path, ok := strings.CutPrefix(id, "tbl:")
		schema, table, found := strings.Cut(path, "\x00")
		if !ok || !found || schema != s.request.Schema || !hasTable(s.tables, table) {
			return false
		}
		r.Schema, r.Table = schema, table
		kind = changeTable
		if s.tab == "query" {
			s.tab, s.sqlSeed = "browse", s.sql
		}
	}
	s.request = r
	s.filter, s.filterSeed = "", ""
	s.load(kind)
	return true
}

func (s *session) handle(e sdk.Event) bool {
	value, _ := e.Value.(string)
	switch e.Type {
	case "toggle":
		node, _ := e.Value.(object)
		id, _ := node["nodeId"].(string)
		// The host manages collapsed branches locally.
		return e.ControlID == "objects" && node["expanded"] == true && strings.HasPrefix(id, "db:") && s.selectObject(id)
	case "input":
		switch e.ControlID {
		case "tree_filter":
			// Leave the search draft with the host; only the matching nodes change.
			s.treeFilter = value
			return true
		case "sql":
			s.sql = value
		case "where":
			s.filter = value
		}
		// Do not echo drafts over a newer edit or IME composition.
		return false
	case "change":
		switch e.ControlID {
		case "tab":
			if !slices.Contains([]string{"browse", "structure", "query"}, value) {
				return false
			}
			s.tab = value
			s.sqlSeed, s.filterSeed = s.sql, s.filter
		case "objects":
			return s.selectObject(value)
		case "size":
			n, _ := strconv.Atoi(value)
			if !slices.Contains([]int{50, 100, 200, 500}, n) || s.request.Table == "" {
				return false
			}
			s.request.Limit, s.request.Offset = n, 0
			s.load(page)
		default:
			return false
		}
	case "sort":
		if e.ControlID != "data" || s.data == nil {
			return false
		}
		sort, ok := e.Value.(map[string]any)
		if !ok {
			return false
		}
		column := ""
		if sort["column"] != nil {
			key, _ := sort["column"].(string)
			pos, valid := strings.CutPrefix(key, "c")
			index, err := strconv.Atoi(pos)
			if !valid || err != nil || index < 0 || index >= len(s.data.Columns) {
				return false
			}
			column = s.data.Columns[index].Name
		}
		s.request.SortColumn = column
		s.request.Descending = sort["direction"] == "desc"
		s.request.Offset = 0
		s.load(page)
	case "click":
		switch e.ControlID {
		case "refresh":
			s.load(refresh)
		case "apply":
			if s.request.Table == "" {
				return false
			}
			s.filterSeed = s.filter
			s.request.Where, s.request.Offset = s.filter, 0
			s.load(page)
		case "prev", "next":
			if s.data == nil {
				return false
			}
			offset := s.request.Offset + s.request.Limit
			if e.ControlID == "prev" {
				offset = s.request.Offset - s.request.Limit
			}
			if offset < 0 || (e.ControlID == "next" && int64(offset) >= s.data.Total) {
				return false
			}
			s.request.Offset = offset
			s.load(page)
		case "run", "explain":
			s.execute(e.ControlID == "explain")
		case "cancel":
			if s.query.cancel == nil {
				return false
			}
			s.query.invalidate()
			s.query.notice = "cancelled"
		default:
			return false
		}
	default:
		return false
	}
	return true
}
