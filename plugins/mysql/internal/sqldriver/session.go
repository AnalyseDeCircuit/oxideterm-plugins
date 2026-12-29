package sqldriver

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"errors"
)

// Catalog queries bind database and table names as parameters.
type Catalog struct {
	Schemas, Tables, Columns, Indexes string
}

type session struct {
	catalog Catalog
	pool    *sql.DB
	editor  *sql.Conn
	gate    chan struct{}
}

func Open(ctx context.Context, c ConnectConfig, db *sql.DB, catalog Catalog) (Adapter, error) {
	ctx, cancel := context.WithTimeout(ctx, c.Timeout)
	defer cancel()
	db.SetMaxOpenConns(3)
	db.SetMaxIdleConns(1)
	editor, err := db.Conn(ctx)
	if err != nil {
		db.Close()
		return nil, ErrConnect
	}
	s := &session{catalog, db, editor, make(chan struct{}, 1)}
	if c.ReadOnly {
		_, err = editor.ExecContext(ctx, "SET SESSION TRANSACTION READ ONLY")
	}
	if err != nil || s.Ping(ctx) != nil {
		s.Close()
		return nil, ErrConnect
	}
	return s, nil
}

func (s *session) Ping(ctx context.Context) error {
	if s.editor.PingContext(ctx) != nil {
		return ErrLost
	}
	return nil
}

func (s *session) Close() error {
	// Close the pool first so the pinned session can never be checked out again.
	err := s.pool.Close()
	if e := s.editor.Close(); err == nil && !errors.Is(e, sql.ErrConnDone) {
		err = e
	}
	return err
}

func collect[T any](ctx context.Context, db *sql.DB, query string, scan func(*sql.Rows, *T) error, args ...any) ([]T, error) {
	rows, err := db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, ErrStatement
	}
	defer rows.Close()
	var items []T
	for rows.Next() {
		if len(items) >= 4096 {
			return nil, ErrTooLarge
		}
		var item T
		if scan(rows, &item) != nil {
			return nil, ErrStatement
		}
		items = append(items, item)
	}
	if rows.Err() != nil {
		return nil, ErrStatement
	}
	return items, nil
}

func (s *session) ListSchemas(ctx context.Context) ([]string, error) {
	return collect(ctx, s.pool, s.catalog.Schemas, func(r *sql.Rows, v *string) error { return r.Scan(v) })
}

func (s *session) ListTables(ctx context.Context, schema string) ([]TableSummary, error) {
	return collect(ctx, s.pool, s.catalog.Tables, func(r *sql.Rows, v *TableSummary) error {
		return r.Scan(&v.Name, &v.Kind, &v.EstimatedRows)
	}, schema)
}

func (s *session) columns(ctx context.Context, schema, table string) ([]Column, error) {
	return collect(ctx, s.pool, s.catalog.Columns, func(r *sql.Rows, v *Column) error {
		return r.Scan(&v.Name, &v.Type, &v.Nullable, &v.PrimaryKey, &v.Default)
	}, schema, table)
}

func (s *session) DescribeTable(ctx context.Context, schema, table string) (*TableStructure, error) {
	columns, err := s.columns(ctx, schema, table)
	if err != nil {
		return nil, err
	}
	indexes, err := collect(ctx, s.pool, s.catalog.Indexes, func(r *sql.Rows, v *Index) error {
		return r.Scan(&v.Name, &v.Definition, &v.Unique)
	}, schema, table)
	if err != nil {
		return nil, err
	}
	return &TableStructure{columns, indexes}, nil
}

func (s *session) BrowseTable(ctx context.Context, r BrowseRequest) (*ResultSet, error) {
	var columns []Column
	var err error
	if r.SortColumn != "" {
		columns, err = s.columns(ctx, r.Schema, r.Table)
		if err != nil {
			return nil, err
		}
	}
	count, page, err := browseSQL(r, columns)
	if err != nil {
		return nil, err
	}
	// Keep count and page on the same read-only snapshot, outside editor transactions.
	tx, err := s.pool.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, ErrStatement
	}
	defer tx.Rollback()
	var total int64
	if tx.QueryRowContext(ctx, count).Scan(&total) != nil {
		return nil, ErrStatement
	}
	rows, err := tx.QueryContext(ctx, page)
	if err != nil {
		return nil, ErrStatement
	}
	result, err := readRows(rows, r.Limit)
	if err != nil {
		return nil, safeError(ctx, err)
	}
	if result.Truncated && int64(len(result.Rows)) < min(int64(r.Limit), total-int64(r.Offset)) {
		return nil, ErrTooLarge
	}
	result.Total = total
	return result, nil
}

func safeError(ctx context.Context, err error) error {
	switch {
	case errors.Is(err, ErrTooLarge):
		return ErrTooLarge
	case errors.Is(err, driver.ErrBadConn), errors.Is(err, sql.ErrConnDone):
		return ErrLost
	case ctx.Err() != nil:
		return ctx.Err()
	default:
		return ErrStatement
	}
}

func (s *session) ExecuteQuery(ctx context.Context, text string) (*QueryResult, error) {
	// Cancellation can race the next Run. Never interleave two result streams
	// or silently replace a lost editor connection in the middle of a transaction.
	select {
	case s.gate <- struct{}{}:
		defer func() { <-s.gate }()
	case <-ctx.Done():
		return nil, ctx.Err()
	}
	rows, err := s.editor.QueryContext(ctx, text)
	if err != nil {
		return nil, safeError(ctx, err)
	}
	result, err := readRows(rows, 500)
	if err != nil {
		return nil, safeError(ctx, err)
	}
	return &QueryResult{result}, nil
}

func (s *session) ExplainQuery(ctx context.Context, text string) (*ResultSet, error) {
	result, err := s.ExecuteQuery(ctx, "EXPLAIN "+text)
	if err != nil {
		return nil, err
	}
	return result.ResultSet, nil
}
