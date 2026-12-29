package workbench

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"slices"
	"strconv"
	"strings"
	"testing"
	"testing/synctest"
	"time"

	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sdk"
	db "github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver"
)

const pluginID = "com.oxideterm.mysql"

type recorder struct {
	states   []string
	latest   string
	calls    []hostCall
	closeAck bool
}

type hostCall struct {
	Type, Method, Namespace string
	RequestID               any
	Args                    struct {
		Status, ParentNodeID, Error string
		ConnectionID, NodeID, Host  string
		Port                        int
	}
	Registration struct {
		PluginID string
		Metadata struct{ Schema json.RawMessage }
	}
}

func (r *recorder) Write(b []byte) (int, error) {
	var frame struct {
		Payload hostCall
	}
	if err := json.Unmarshal(b, &frame); err != nil {
		return 0, err
	}
	switch frame.Payload.Type {
	case "callHostApi":
		r.calls = append(r.calls, frame.Payload)
		if frame.Payload.Method == "updateState" {
			r.states = append(r.states, frame.Payload.Args.Status)
		}
	case "registerContribution":
		if frame.Payload.Registration.PluginID != pluginID {
			return 0, errors.New("wrong plugin registration")
		}
		r.latest = string(frame.Payload.Registration.Metadata.Schema)
	default:
		if frame.Payload.RequestID == float64(3) {
			r.closeAck = true
		}
	}
	return len(b), nil
}

type fixture struct {
	requests                    []db.BrowseRequest
	started, cancelled, release chan struct{}
	closed                      bool
}

func (f *fixture) Ping(context.Context) error { return nil }
func (f *fixture) Close() error               { f.closed = true; return nil }

func (f *fixture) ListSchemas(context.Context) ([]string, error) {
	return []string{"reports", "shop"}, nil
}

func (f *fixture) ListTables(_ context.Context, schema string) ([]db.TableSummary, error) {
	if schema == "reports" {
		return []db.TableSummary{{Name: "sales", Kind: "VIEW"}, {Name: "summary", Kind: "BASE TABLE"}}, nil
	}
	return []db.TableSummary{{Name: "items", Kind: "BASE TABLE", EstimatedRows: new(int64(1250))}}, nil
}

func (f *fixture) DescribeTable(context.Context, string, string) (*db.TableStructure, error) {
	return &db.TableStructure{Columns: []db.Column{{Name: "id", Type: "BIGINT", PrimaryKey: true}}, Indexes: []db.Index{{Name: "PRIMARY", Unique: true}}}, nil
}

func (f *fixture) BrowseTable(_ context.Context, r db.BrowseRequest) (*db.ResultSet, error) {
	f.requests = append(f.requests, r)
	return &db.ResultSet{Columns: []db.Column{{Name: "id", Type: "BIGINT"}}, Rows: [][]db.TypedValue{}, Total: 1240}, nil
}

func resultSet(text string) *db.ResultSet {
	return &db.ResultSet{Columns: []db.Column{{Name: "message", Type: "TEXT"}}, Rows: [][]db.TypedValue{{{Kind: db.Text, Value: text}}}}
}

func (f *fixture) ExecuteQuery(ctx context.Context, text string) (*db.QueryResult, error) {
	if text == "slow" {
		close(f.started)
		<-ctx.Done()
		close(f.cancelled)
		// A late successful result must not overwrite the next Run.
		<-f.release
		return &db.QueryResult{ResultSet: resultSet("stale")}, nil
	}
	return &db.QueryResult{ResultSet: resultSet("ran:" + text)}, nil
}

func (f *fixture) ExplainQuery(_ context.Context, text string) (*db.ResultSet, error) {
	return resultSet("plan:" + text), nil
}

// Inspect the serialized controls the host receives, including absent grid fields.
type control struct {
	Kind, ID, Size, Gap, Label, Text, Icon, Placeholder string
	Value                                               any
	Height, SidebarWidth, Badge                         *int
	Expanded, Expandable, LineNumbers                   bool
	Nodes, Children                                     []control
}

func (r *recorder) panes(t *testing.T) (header, sidebar, content []control) {
	t.Helper()
	var root struct {
		ComponentVersion int
		Kind, Title      string
		Translations     map[string]map[string]string
		Controls         []control
	}
	if err := json.Unmarshal([]byte(r.latest), &root); err != nil {
		t.Fatal(err)
	}
	if root.ComponentVersion != 1 || root.Kind != "workbench" || root.Title != "MySQL / MariaDB" ||
		root.Translations["en"]["db.filter_objects"] == "" || len(root.Controls) != 2 {
		t.Fatal("unexpected workbench root")
	}
	bar, split := root.Controls[0], root.Controls[1]
	if bar.Kind != "toolbar" || bar.Size != "compact" || bar.Gap != "compact" || split.Kind != "split" ||
		split.Size != "fill" || split.Gap != "none" || split.SidebarWidth == nil || *split.SidebarWidth != 232 || len(split.Children) != 2 {
		t.Fatal("expected compact toolbar and full-height split")
	}
	for _, pane := range split.Children {
		if pane.Kind != "stack" || pane.Size != "fill" || pane.Gap != "none" {
			t.Fatal("pane does not fill the split")
		}
	}
	return bar.Children, split.Children[0].Children, split.Children[1].Children
}

func checkGrid(t *testing.T, grid control, id string) {
	t.Helper()
	if grid.Kind != "dataGrid" || grid.ID != id || grid.Size != "fill" || grid.Height != nil || grid.Label != "" {
		t.Fatalf("expected a flush %s grid, got %+v", id, grid)
	}
}

func TestWorkbench(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		host := &recorder{}
		adapter := &fixture{started: make(chan struct{}), cancelled: make(chan struct{}), release: make(chan struct{})}
		ready := make(chan struct{})
		factory := Factory(func(ctx context.Context, c db.ConnectConfig) (db.Adapter, error) {
			if c.Port != 3306 || c.Password != "secret" || !c.ReadOnly || c.Database != "shop" || c.DialFunc != nil {
				t.Error("wrong open settings")
			}
			<-ready
			return adapter, nil
		})
		s, code := factory(sdk.NewHost(host, pluginID), sdk.OpenArgs{InstanceID: "x", TypeID: "mysql", Config: object{"root/read_only": true, "root/database": "shop"}, Credentials: map[string]string{"root/password": "secret"}})
		if code != "" {
			t.Fatal(code)
		}
		if schema := s.InitialSchema(); schema["kind"] != "workbench" || schema["title"] != "MySQL / MariaDB" {
			t.Fatal("initial schema")
		}
		s.Start()
		synctest.Wait()
		if !slices.Equal(host.states, []string{"connecting"}) {
			t.Fatal(host.states)
		}
		close(ready)
		synctest.Wait()
		if !slices.Equal(host.states, []string{"connecting", "connected"}) || len(adapter.requests) != 1 || strings.Contains(host.latest, "secret") {
			t.Fatal("connect")
		}
		event := func(id, kind string, value any) {
			t.Helper()
			if !s.TrySend(sdk.Event{ControlID: id, Type: kind, Value: value}) {
				t.Fatal("event rejected")
			}
			synctest.Wait()
		}
		check := func(fragment string) {
			t.Helper()
			if !strings.Contains(host.latest, fragment) {
				t.Fatalf("schema missing %s", fragment)
			}
		}
		check(`"showRowNumbers":true`)
		header, sidebar, pane := host.panes(t)
		if len(header) != 5 || header[0].Label != "@db.read_only" || header[1].Text != "shop.items" ||
			header[1].Icon != "table" || header[2].Kind != "spacer" || header[3].Kind != "tabs" || header[4].ID != "refresh" {
			t.Fatal("unexpected header", header)
		}
		if sidebar[0].Size != "compact" || sidebar[0].Children[0].ID != "tree_filter" ||
			sidebar[0].Children[0].Placeholder != "@db.filter_objects" || sidebar[1].Size != "fill" || sidebar[1].Kind != "tree" {
			t.Fatal("expected search and tree")
		}
		tree := sidebar[1]
		shop := tree.Nodes[1]
		if tree.Value != "tbl:shop\x00items" || !shop.Expanded || !shop.Expandable || shop.Icon != "database" ||
			shop.Badge == nil || *shop.Badge != 1 || shop.Children[0].Icon != "table" ||
			shop.Children[0].Badge == nil || *shop.Children[0].Badge != 1250 || tree.Nodes[0].Badge != nil {
			t.Fatal("wrong active database or badges", tree)
		}
		if pane[0].Size != "compact" || pane[0].Kind != "toolbar" || pane[0].Children[6].Text != "1–100 / 1,240" {
			t.Fatal("data toolbar", pane[0])
		}
		checkGrid(t, pane[1], "data")

		event("objects", "change", "db:reports")
		_, sidebar, _ = host.panes(t)
		if sidebar[1].Value != "db:reports" || !sidebar[1].Nodes[0].Expanded || len(sidebar[1].Nodes[0].Children) != 2 {
			t.Fatal("database selection did not load reports")
		}
		event("objects", "toggle", object{"nodeId": "db:shop", "expanded": true})
		_, sidebar, _ = host.panes(t)
		if sidebar[1].Value != "db:shop" || sidebar[1].Nodes[1].Children[0].Label != "items" {
			t.Fatal("expansion did not reload shop")
		}
		event("objects", "toggle", object{"nodeId": "db:reports", "expanded": true})
		event("tree_filter", "input", "SaLe")
		_, sidebar, _ = host.panes(t)
		reports := sidebar[1].Nodes[0]
		if len(reports.Children) != 1 || reports.Children[0].ID != "tbl:reports\x00sales" ||
			reports.Children[0].Icon != "eye" || reports.Badge == nil || *reports.Badge != 2 {
			t.Fatal("live filter changed the catalog or lost the view", reports)
		}
		event("tree_filter", "input", "")
		event("objects", "change", "tbl:shop\x00sales")
		event("objects", "toggle", object{"nodeId": "db:shop", "expanded": false})
		_, sidebar, _ = host.panes(t)
		if len(adapter.requests) != 1 || len(sidebar[1].Nodes[0].Children) != 2 {
			t.Fatal("filter, stale selection or collapse changed the database")
		}
		event("objects", "change", "tbl:reports\x00sales")
		check("reports.sales")
		event("where", "input", "id > 10")
		event("apply", "click", nil)
		event("size", "change", "50")
		event("data", "sort", object{"column": "c0", "direction": "desc"})
		check(`"sortDir":"desc"`)
		event("next", "click", nil)
		want := db.BrowseRequest{Schema: "reports", Table: "sales", Where: "id > 10", SortColumn: "id", Descending: true, Limit: 50, Offset: 50}
		if got := adapter.requests[len(adapter.requests)-1]; got != want {
			t.Fatalf("browse %+v", got)
		}
		event("prev", "click", nil)
		if adapter.requests[len(adapter.requests)-1].Offset != 0 {
			t.Fatal("previous page")
		}
		event("tab", "change", "structure")
		check("PRIMARY")
		_, _, pane = host.panes(t)
		if pane[0].Kind != "stack" || pane[0].Gap != "compact" || pane[0].Size != "fill" {
			t.Fatal("structure layout")
		}
		pane = pane[0].Children
		checkGrid(t, pane[1], "columns")
		if pane[2].ID != "indexes" || pane[2].Height == nil || *pane[2].Height != 220 {
			t.Fatal("index layout")
		}
		event("tab", "change", "query")
		check(`"language":"sql"`)
		_, sidebar, pane = host.panes(t)
		if sidebar[1].Value != "tbl:reports\x00sales" || pane[0].Kind != "toolbar" || pane[0].Size != "compact" ||
			pane[1].Kind != "codeEditor" || pane[1].Height == nil || *pane[1].Height != 200 || !pane[1].LineNumbers {
			t.Fatal("SQL layout")
		}
		checkGrid(t, pane[2], "output")
		event("sql", "input", "slow")
		event("run", "click", nil)
		<-adapter.started
		check(`"label":"@db.running"`)
		event("cancel", "click", nil)
		<-adapter.cancelled
		check(`"text":"@db.cancelled"`)
		event("sql", "input", "select 2")
		event("run", "click", nil)
		check("ran:select 2")
		close(adapter.release)
		synctest.Wait()
		check("ran:select 2")
		event("explain", "click", nil)
		check("plan:select 2")
		_, _, pane = host.panes(t)
		checkGrid(t, pane[2], "output")
		event("objects", "change", "tbl:reports\x00summary")
		if got := adapter.requests[len(adapter.requests)-1]; got != (db.BrowseRequest{Schema: "reports", Table: "summary", Limit: 50}) {
			t.Fatal("new table inherited filters, sort or pagination", got)
		}
		event("tab", "change", "query")
		check(`"value":"select 2"`)
		s.Close()
		if !adapter.closed {
			t.Fatal("adapter not closed")
		}
	})
}

func TestConnectFailureIsRedacted(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		host := &recorder{}
		c, ok := config(sdk.OpenArgs{TypeID: "mysql", Config: object{"root/port": "3307"}})
		if !ok || c.Port != 3307 || c.Username != "root" || c.TLSMode != "preferred" {
			t.Fatal("mysql settings")
		}
		s := newSession(sdk.NewHost(host, pluginID), "x", c, func(context.Context, db.ConnectConfig) (db.Adapter, error) {
			return nil, errors.New("bad password: secret!")
		})
		s.Start()
		synctest.Wait()
		if !slices.Equal(host.states, []string{"connecting", "failed"}) || strings.Contains(host.latest, "secret!") {
			t.Fatal("failure handling")
		}
		s.Close()
	})
}

func TestSSHConfig(t *testing.T) {
	for _, v := range []any{42, true, "bad\n", "a\x00b", strings.Repeat("x", 129)} {
		if _, ok := config(sdk.OpenArgs{Config: object{"root/ssh_connection_id": v}}); ok {
			t.Errorf("accepted invalid SSH connection ID %q", v)
		}
	}
	for _, v := range []any{nil, "", "  "} {
		if c, ok := config(sdk.OpenArgs{Config: object{"root/ssh_connection_id": v}}); !ok || c.SSHConnectionID != "" {
			t.Fatal("direct connection rejected")
		}
	}
}

func TestSSHSession(t *testing.T) {
	for _, scenario := range []string{"active", "queued", "not found", "cancel wait", "cancel dial", "timeout"} {
		t.Run(scenario, func(t *testing.T) {
			synctest.Test(t, func(t *testing.T) {
				reader, input := io.Pipe()
				defer input.Close()
				out := &recorder{}
				dialed := false
				connect := func(ctx context.Context, cfg db.ConnectConfig) (db.Adapter, error) {
					dialed = true
					if cfg.DialFunc == nil {
						t.Error("missing SSH dialer")
						return nil, db.ErrConnect
					}
					if scenario == "cancel dial" {
						// A pool dial may use its own context.
						ctx = context.Background()
					}
					addr := net.JoinHostPort(cfg.Host, strconv.Itoa(int(cfg.Port)))
					conn, err := cfg.DialFunc(ctx, "tcp", addr)
					if err != nil {
						return nil, err
					}
					conn.Close()
					return &fixture{}, nil
				}
				go func() {
					defer reader.Close()
					if err := sdk.Run(reader, sdk.NewHost(out, pluginID), Factory(connect)); err != nil {
						t.Error(err)
					}
				}()
				send := func(payload object) {
					t.Helper()
					if err := json.NewEncoder(input).Encode(object{"protocolVersion": 1, "requestId": payload["requestId"], "payload": payload}); err != nil {
						t.Fatal(err)
					}
					synctest.Wait()
				}
				next := func(method string) hostCall {
					t.Helper()
					if len(out.calls) == 0 || out.calls[0].Namespace+"."+out.calls[0].Method != method {
						t.Fatalf("expected %s, got %+v", method, out.calls)
					}
					c := out.calls[0]
					out.calls = out.calls[1:]
					return c
				}
				reply := func(c hostCall, value any) {
					send(object{"requestId": c.RequestID, "result": object{"status": "ok", "value": value}})
				}
				closeSession := func() {
					t.Helper()
					start := time.Now()
					send(object{"requestId": 3, "kind": object{"type": "dispatchCommand", "command": "connection.close", "args": object{"instanceId": "x"}}})
					if !out.closeAck || len(out.calls) != 0 || !time.Now().Equal(start) {
						t.Fatal("session close blocked or emitted unexpected calls")
					}
				}
				host, port := "db.intranet", 3306
				state := "connected"
				if scenario == "queued" {
					host, state = "localhost", "active"
				}
				send(object{"requestId": 1, "kind": object{"type": "activate", "permissions": object{"capabilities": []string{"ui.write", "network.ssh.stream", "sessions.read", "connections.control"}}}})
				send(object{"requestId": 2, "kind": object{"type": "dispatchCommand", "command": "connection.open", "args": object{
					"instanceId": "x", "typeId": "mysql", "config": object{"root/ssh_connection_id": " saved ", "root/host": host, "root/connect_timeout": 1},
				}}})
				initial := next("pluginConnection.updateState")
				if initial.Args.Status != "connecting" || initial.Args.ParentNodeID != "" {
					t.Fatal("unexpected initial state")
				}
				nodes := next("sessions.getActiveNodes")
				if scenario != "active" && scenario != "cancel dial" {
					reply(nodes, []object{{"nodeId": "other", "savedConnectionId": "saved", "connectionState": "connecting"}})
					request := next("connections.connect")
					if request.Args.ConnectionID != "saved" {
						t.Fatal("wrong saved connection")
					}
					if scenario == "not found" {
						send(object{"requestId": request.RequestID, "result": object{"status": "error", "error": object{"code": "saved_connection_not_found", "message": "secret!"}}})
					} else {
						reply(request, object{"queued": true})
					}
					switch scenario {
					case "cancel wait":
						closeSession()
						return
					case "timeout":
						time.Sleep(250 * time.Millisecond)
						synctest.Wait()
						next("sessions.getActiveNodes") // Hold the reply past the connect timeout.
						time.Sleep(time.Second)
						synctest.Wait()
					case "queued":
						time.Sleep(249 * time.Millisecond)
						synctest.Wait()
						if len(out.calls) != 0 {
							t.Fatal("polled too early")
						}
						time.Sleep(time.Millisecond)
						synctest.Wait()
						reply(next("sessions.getActiveNodes"), []object{})
						time.Sleep(250 * time.Millisecond)
						synctest.Wait()
						nodes = next("sessions.getActiveNodes")
					}
					if scenario == "not found" || scenario == "timeout" {
						failed := next("pluginConnection.updateState")
						if dialed || failed.Args.Status != "failed" || strings.Contains(failed.Args.Error+out.latest, "secret!") || !strings.Contains(out.latest, "@db.ssh_unavailable") {
							t.Fatal("SSH failure not handled safely")
						}
						closeSession()
						return
					}
				}
				reply(nodes, []object{
					{"nodeId": "unrelated", "savedConnectionId": "other", "connectionState": "active"},
					{"nodeId": "node", "savedConnectionId": "saved", "connectionState": state, "sessionId": "session"},
				})
				parent := next("pluginConnection.updateState")
				if parent.Args.Status != "connecting" || parent.Args.ParentNodeID != "node" {
					t.Fatal("missing SSH parent before dial")
				}
				open := next("sshStream.open")
				if !dialed || open.Args.Host != host || open.Args.Port != port || open.Args.NodeID != "node" {
					t.Fatalf("bad destination: %+v", open.Args)
				}
				if scenario != "cancel dial" {
					reply(open, object{"streamId": "stream"})
					next("sshStream.close")
					connected := next("pluginConnection.updateState")
					if connected.Args.Status != "connected" || connected.Args.ParentNodeID != "node" {
						t.Fatal("missing SSH parent after dial")
					}
				}
				closeSession()
			})
		})
	}
}
