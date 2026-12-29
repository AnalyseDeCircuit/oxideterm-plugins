// Package sqldriver manages MySQL and MariaDB sessions.
package sqldriver

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"net"
	"slices"
	"strings"
	"time"
)

type DialFunc func(ctx context.Context, network, addr string) (net.Conn, error)

type ConnectConfig struct {
	Host, Database, Username, Password string
	Port                               uint16
	TLSMode, CAPEM                     string
	Timeout                            time.Duration
	ReadOnly                           bool
	DialFunc                           DialFunc
}

type ConnectFunc func(context.Context, ConnectConfig) (Adapter, error)
type Adapter interface {
	Ping(context.Context) error
	Close() error
	ListSchemas(context.Context) ([]string, error)
	ListTables(context.Context, string) ([]TableSummary, error)
	DescribeTable(context.Context, string, string) (*TableStructure, error)
	BrowseTable(context.Context, BrowseRequest) (*ResultSet, error)
	ExecuteQuery(context.Context, string) (*QueryResult, error)
	ExplainQuery(context.Context, string) (*ResultSet, error)
}

type TableSummary struct {
	Name, Kind    string
	EstimatedRows *int64
}

type Column struct {
	Name, Type           string
	Nullable, PrimaryKey bool
	Default              *string
}

type Index struct {
	Name, Definition string
	Unique           bool
}

type TableStructure struct {
	Columns []Column
	Indexes []Index
}

type BrowseRequest struct {
	Schema, Table, Where, SortColumn string
	Descending                       bool
	Limit, Offset                    int
}

type ResultSet struct {
	Columns   []Column
	Rows      [][]TypedValue
	Total     int64
	Truncated bool
}

type QueryResult struct{ *ResultSet }

var (
	ErrConfig    = errors.New("invalid connection configuration")
	ErrConnect   = errors.New("database connection failed")
	ErrLost      = errors.New("SQL session lost")
	ErrTooLarge  = errors.New("result exceeds display limits")
	ErrStatement = errors.New("statement failed")
)

// A supplied CA is an explicit trust boundary, never a reason to fall back to plaintext.
func (c ConnectConfig) TLS() (*tls.Config, error) {
	cfg := &tls.Config{ServerName: c.Host, MinVersion: tls.VersionTLS12}
	custom := strings.TrimSpace(c.CAPEM) != ""
	if custom {
		cfg.RootCAs = x509.NewCertPool()
		if !cfg.RootCAs.AppendCertsFromPEM([]byte(c.CAPEM)) {
			return nil, ErrConfig
		}
	}
	switch c.TLSMode {
	case "false":
		if custom {
			return nil, ErrConfig
		}
		return nil, nil
	case "preferred", "skip-verify":
		cfg.InsecureSkipVerify = !custom
	case "true":
	default:
		return nil, ErrConfig
	}
	return cfg, nil
}

func quoteIdent(s string) string {
	return "`" + strings.ReplaceAll(s, "`", "``") + "`"
}

func browseSQL(r BrowseRequest, columns []Column) (count, page string, err error) {
	if r.Schema == "" || r.Table == "" || r.Offset < 0 || !slices.Contains([]int{50, 100, 200, 500}, r.Limit) ||
		strings.ContainsAny(r.Where, ";\x00") || strings.ContainsRune(r.Schema+r.Table, 0) {
		return "", "", ErrStatement
	}
	from := " FROM " + quoteIdent(r.Schema) + "." + quoteIdent(r.Table)
	// The filter is a user-authored SQL expression, never an identifier or a value.
	if strings.TrimSpace(r.Where) != "" {
		from += " WHERE (" + r.Where + ")"
	}
	count = "SELECT COUNT(*)" + from
	page = "SELECT *" + from
	if r.SortColumn != "" {
		if !slices.ContainsFunc(columns, func(c Column) bool { return c.Name == r.SortColumn }) {
			return "", "", ErrStatement
		}
		page += " ORDER BY " + quoteIdent(r.SortColumn)
		if r.Descending {
			page += " DESC"
		} else {
			page += " ASC"
		}
	}
	return count, fmt.Sprintf("%s LIMIT %d OFFSET %d", page, r.Limit, r.Offset), nil
}
