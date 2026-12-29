package workbench

import (
	"strconv"
	"strings"

	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql"
	db "github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver"
)

type object = map[string]any

func workbench(controls ...object) object {
	return object{"componentVersion": 1, "kind": "workbench", "title": "MySQL / MariaDB",
		"translations": mysql.Translations, "controls": controls}
}

func toolbar(items ...object) object {
	return object{"kind": "toolbar", "size": "compact", "gap": "compact", "children": items}
}

func stack(gap string, items ...object) object {
	return object{"kind": "stack", "size": "fill", "gap": gap, "children": items}
}

func alert(key string) object {
	return object{"kind": "alert", "tone": "warning", "text": "@db." + key}
}

func badge(key, tone string) object {
	return object{"kind": "statusBadge", "label": "@db." + key, "tone": tone, "size": "small"}
}

func button(id, variant string, disabled bool) object {
	return object{"kind": "button", "id": id, "label": "@db." + id, "size": "small", "variant": variant, "disabled": disabled}
}

func iconButton(id, icon string, disabled bool) object {
	b := button(id, "outline", disabled)
	b["kind"], b["icon"] = "iconButton", icon
	return b
}

func (m *model) header() object {
	var items []object
	if m.status != "connected" {
		items = append(items, badge(m.status, "warning"))
	}
	if m.readOnly {
		items = append(items, badge("read_only", "neutral"))
	}
	if m.request.Table != "" {
		items = append(items, object{"kind": "readout", "id": "active_table", "icon": "table",
			"text": m.request.Schema + "." + m.request.Table})
	}
	if m.status == "connecting" || m.status == "failed" {
		return toolbar(items...)
	}
	tabs := object{"kind": "tabs", "id": "tab", "value": m.tab, "options": []object{
		{"label": "@db.browse", "value": "browse"}, {"label": "@db.structure", "value": "structure"}, {"label": "@db.query", "value": "query"},
	}}
	refresh := iconButton("refresh", "refresh", m.meta.cancel != nil)
	refresh["loading"] = m.meta.cancel != nil
	return toolbar(append(items, object{"kind": "spacer"}, tabs, refresh)...)
}

func (m *model) schema() object {
	controls := []object{m.header()}
	switch m.status {
	case "connecting":
		return workbench(controls...)
	case "failed":
		if m.sshUnavailable {
			return workbench(controls[0], alert("ssh_unavailable"))
		}
		return workbench(controls[0], alert("connect_error"))
	case "degraded":
		controls = append(controls, alert("reconnect"))
	}
	var pane object
	switch m.tab {
	case "query":
		pane = m.editor()
	case "structure":
		pane = stack("none", m.describe())
	default:
		pane = m.browse()
	}
	split := object{"kind": "split", "size": "fill", "gap": "none", "sidebarWidth": 232,
		"children": []object{m.sidebar(), pane}}
	return workbench(append(controls, split)...)
}

func tableID(schema, name string) string { return "tbl:" + schema + "\x00" + name }

func (m *model) sidebar() object {
	search := object{"kind": "searchBar", "id": "tree_filter", "size": "compact",
		"placeholder": "@db.filter_objects"}
	// The host seeds expansion when the tree mounts, not on subsequent updates.
	if m.tables == nil && m.meta.cancel != nil {
		return stack("none", toolbar(search), badge("loading", "info"))
	}
	filter := strings.ToLower(strings.TrimSpace(m.treeFilter))
	nodes := make([]object, 0, len(m.schemas))
	selected := ""
	for _, schema := range m.schemas {
		active := schema == m.request.Schema
		node := object{"id": "db:" + schema, "label": schema, "icon": "database", "expandable": true, "expanded": active}
		if active {
			selected = "db:" + schema
			if m.request.Table != "" {
				selected = tableID(schema, m.request.Table)
			}
			if m.tables != nil {
				node["badge"] = len(m.tables)
			}
			children := make([]object, 0, len(m.tables))
			for _, table := range m.tables {
				if filter != "" && !strings.Contains(strings.ToLower(table.Name), filter) {
					continue
				}
				icon := "table"
				if strings.Contains(table.Kind, "VIEW") {
					icon = "eye"
				}
				child := object{"id": tableID(schema, table.Name), "label": table.Name, "icon": icon}
				if table.EstimatedRows != nil {
					child["badge"] = *table.EstimatedRows
				}
				children = append(children, child)
			}
			node["children"] = children
		}
		nodes = append(nodes, node)
	}
	tree := object{"kind": "tree", "id": "objects", "size": "fill", "value": selected, "nodes": nodes}
	return stack("none", toolbar(search), tree)
}

func rowCount(n int64) string {
	s := strconv.FormatInt(n, 10)
	for i := len(s) - 3; i > 0; i -= 3 {
		s = s[:i] + "," + s[i:]
	}
	return s
}

func (m *model) browse() object {
	r := m.request
	disabled := r.Table == "" || m.meta.cancel != nil
	size := object{"kind": "select", "id": "size", "tooltip": "@db.size", "value": strconv.Itoa(r.Limit),
		"disabled": r.Table == "", "options": []object{
			{"value": "50", "label": "50"}, {"value": "100", "label": "100"},
			{"value": "200", "label": "200"}, {"value": "500", "label": "500"},
		}}
	page := "—"
	last := true
	if m.data != nil {
		total := m.data.Total
		start, end := int64(r.Offset+1), min(int64(r.Offset+r.Limit), total)
		last = end >= total
		page = "0 / " + rowCount(total)
		if start <= end {
			page = rowCount(start) + "–" + rowCount(end) + " / " + rowCount(total)
		}
	}
	bar := toolbar(object{"kind": "readout", "id": "predicate_label", "text": "@db.where"},
		object{"kind": "text", "id": "where", "placeholder": "@db.predicate", "value": m.filterSeed, "disabled": r.Table == ""},
		button("apply", "default", disabled), object{"kind": "spacer"}, size,
		iconButton("prev", "chevronLeft", m.data == nil || r.Offset == 0),
		object{"kind": "readout", "id": "page", "text": page, "tooltip": "@db.page"},
		iconButton("next", "chevronRight", last))
	data := resultGrid("data", m.data, &r)
	if m.meta.cancel != nil {
		data["placeholder"] = "@db.loading"
	} else if r.Table == "" {
		data["placeholder"] = "@db.no_table"
	}
	return resultPane([]object{bar}, m.meta.notice, m.data, data)
}

func (m *model) editor() object {
	busy := m.query.cancel != nil
	disabled := busy || m.status != "connected"
	run := button("run", "default", disabled)
	run["icon"] = "play"
	actions := []object{run, button("explain", "outline", disabled), button("cancel", "outline", !busy)}
	if busy {
		actions = append(actions, badge("running", "info"))
	} else if m.output != nil {
		actions = append(actions, badge("done", "success"))
	}
	actions = append(actions, object{"kind": "spacer"})
	if m.output != nil && len(m.output.Columns) > 0 {
		actions = append(actions, object{"kind": "readout", "id": "rows", "icon": "list",
			"text": rowCount(int64(len(m.output.Rows))), "tooltip": "@db.rows"})
	}
	editor := object{"kind": "codeEditor", "id": "sql", "language": "sql", "lineNumbers": true,
		"height": 200, "placeholder": "SELECT 1;", "value": m.sqlSeed}
	output := resultGrid("output", m.output, nil)
	if busy {
		output["placeholder"] = "@db.running"
	}
	return resultPane([]object{toolbar(actions...), editor}, m.query.notice, m.output, output)
}

func resultPane(items []object, notice string, set *db.ResultSet, grid object) object {
	if notice != "" {
		items = append(items, alert(notice))
	} else if set != nil && set.Truncated {
		items = append(items, alert("limit"))
	}
	return stack("none", append(items, grid)...)
}

func resultGrid(id string, set *db.ResultSet, r *db.BrowseRequest) object {
	if set == nil {
		return grid(id, nil, []any{}, r)
	}
	return grid(id, set.Columns, set.Rows, r)
}

func (m *model) describe() object {
	var items []object
	if m.meta.notice != "" {
		items = append(items, alert(m.meta.notice))
	}
	if m.structure == nil {
		if m.meta.cancel != nil {
			items = append(items, badge("loading", "info"))
		} else if m.meta.notice == "" {
			items = append(items, object{"kind": "readout", "text": "@db.no_table"})
		}
		return stack("compact", items...)
	}
	cols := make([][]any, 0, len(m.structure.Columns))
	for _, c := range m.structure.Columns {
		cols = append(cols, []any{c.Name, c.Type, c.Nullable, c.PrimaryKey, c.Default})
	}
	indexes := make([][]any, 0, len(m.structure.Indexes))
	for _, idx := range m.structure.Indexes {
		indexes = append(indexes, []any{idx.Name, idx.Unique, idx.Definition})
	}
	columns := grid("columns", []db.Column{{Name: "@db.name"}, {Name: "@db.type"}, {Name: "@db.nullable", Type: "BOOL"},
		{Name: "@db.pk", Type: "BOOL"}, {Name: "@db.default"}}, cols, nil)
	keys := grid("indexes", []db.Column{{Name: "@db.name"}, {Name: "@db.unique", Type: "BOOL"}, {Name: "@db.definition"}}, indexes, nil)
	items = append(items, object{"kind": "readout", "text": "@db.columns"}, columns, keys)
	return stack("compact", items...)
}

func nonempty(v, fallback string) string {
	if strings.TrimSpace(v) == "" {
		return fallback
	}
	return v
}

func grid(id string, columns []db.Column, rows any, r *db.BrowseRequest) object {
	defs := make([]object, len(columns))
	g := object{"kind": "dataGrid", "id": id, "columnDefs": defs, "showRowNumbers": true, "rows": rows, "size": "fill", "placeholder": "@db.empty"}
	if id == "indexes" {
		g["label"] = "@db." + id
		g["size"] = "default"
		g["height"] = 220
	}
	for i, c := range columns {
		// SQL aliases can duplicate or be empty. Array rows and ordinal keys preserve both.
		key := "c" + strconv.Itoa(i)
		align := "left"
		switch strings.TrimPrefix(c.Type, "UNSIGNED ") {
		case "DECIMAL", "NUMERIC", "INT", "BIGINT", "SMALLINT", "MEDIUMINT", "TINYINT", "FLOAT", "DOUBLE":
			align = "right"
		case "BOOL":
			align = "center"
		}
		defs[i] = object{"key": key, "label": nonempty(c.Name, key), "dataType": nonempty(c.Type, "TEXT"), "align": align, "sortable": r != nil}
		if r != nil && r.SortColumn != "" && r.SortColumn == c.Name {
			g["sortBy"], g["sortDir"] = key, "asc"
			if r.Descending {
				g["sortDir"] = "desc"
			}
		}
	}
	return g
}
