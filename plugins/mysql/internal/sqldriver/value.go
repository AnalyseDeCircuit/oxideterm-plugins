package sqldriver

import (
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

type Kind uint8

const (
	Null Kind = iota
	Bool
	Int
	Uint
	Decimal
	Float
	Text
	Json
	Timestamp
	Blob
)

type TypedValue struct {
	Kind  Kind
	Value any
}

const maxExactInteger = 1<<53 - 1
const blobPreview = 64

func (v TypedValue) MarshalJSON() ([]byte, error) {
	switch v.Kind {
	case Null:
		return []byte("null"), nil
	case Int:
		if n := v.Value.(int64); n > maxExactInteger || n < -maxExactInteger {
			return json.Marshal(strconv.FormatInt(n, 10))
		}
	case Uint:
		if n := v.Value.(uint64); n > maxExactInteger {
			return json.Marshal(strconv.FormatUint(n, 10))
		}
	case Float:
		if n := v.Value.(float64); math.IsInf(n, 0) || math.IsNaN(n) {
			return json.Marshal(fmt.Sprint(n))
		}
	case Blob:
		b := v.Value.([]byte)
		s := "0x" + hex.EncodeToString(b[:min(len(b), blobPreview)])
		if len(b) > blobPreview {
			s += "…"
		}
		return json.Marshal(s)
	case Decimal, Json:
		// Keep scale and nested JSON numeric literals intact through the host's JSON parser.
		return json.Marshal(fmt.Sprint(v.Value))
	}
	return json.Marshal(v.Value)
}

func cell(dbType string, v any) TypedValue {
	switch x := v.(type) {
	case nil:
		return TypedValue{}
	case bool:
		return TypedValue{Bool, x}
	case int64:
		return TypedValue{Int, x}
	case uint64:
		return TypedValue{Uint, x}
	case float64:
		return TypedValue{Float, x}
	case time.Time:
		return TypedValue{Timestamp, x.Format(time.RFC3339Nano)}
	case []byte:
		switch dbType {
		case "BLOB", "TINYBLOB", "MEDIUMBLOB", "LONGBLOB", "BINARY", "VARBINARY", "BIT", "GEOMETRY", "VECTOR":
			// Retain only a prefix and one byte of lookahead, not the driver's backing array.
			return TypedValue{Blob, append([]byte(nil), x[:min(len(x), blobPreview+1)]...)}
		}
		v = string(x)
	}
	s := fmt.Sprint(v)
	switch dbType {
	case "DECIMAL", "NUMERIC":
		return TypedValue{Decimal, s}
	case "JSON":
		return TypedValue{Json, s}
	case "DATE", "TIME", "TIMESTAMP", "DATETIME":
		return TypedValue{Timestamp, s}
	case "INT", "SMALLINT", "BIGINT", "TINYINT", "MEDIUMINT", "YEAR":
		if n, err := strconv.ParseInt(s, 10, 64); err == nil {
			return TypedValue{Int, n}
		}
	case "DOUBLE", "FLOAT":
		if n, err := strconv.ParseFloat(s, 64); err == nil {
			return TypedValue{Float, n}
		}
	}
	if strings.HasPrefix(dbType, "UNSIGNED ") {
		if n, err := strconv.ParseUint(s, 10, 64); err == nil {
			return TypedValue{Uint, n}
		}
	}
	return TypedValue{Text, s}
}

func readRows(rows *sql.Rows, limit int) (*ResultSet, error) {
	defer rows.Close()
	types, err := rows.ColumnTypes()
	if err != nil {
		return nil, err
	}
	if len(types) > 256 {
		return nil, ErrTooLarge
	}
	result := &ResultSet{Rows: [][]TypedValue{}}
	values := make([]any, len(types))
	dest := make([]any, len(types))
	for i, t := range types {
		result.Columns = append(result.Columns, Column{Name: t.Name(), Type: t.DatabaseTypeName()})
		dest[i] = &values[i]
	}
	// Reserve space for translated controls and metadata inside the frame budget.
	budget := 2 << 20
	for rows.Next() {
		if len(result.Rows) == limit {
			result.Truncated = true
			break
		}
		if err := rows.Scan(dest...); err != nil {
			return nil, err
		}
		row := make([]TypedValue, len(types))
		for i, col := range result.Columns {
			value := cell(col.Type, values[i])
			if s, ok := value.Value.(string); ok && len(s) > 32768 && value.Kind != Decimal {
				n := 32768
				for n > 0 && !utf8.RuneStart(s[n]) {
					n--
				}
				value.Value = s[:n] + "…"
				result.Truncated = true
			}
			row[i] = value
		}
		b, err := json.Marshal(row)
		if err != nil {
			return nil, err
		}
		budget -= len(b) + 1
		clear(b)
		if budget < 0 {
			if len(result.Rows) == 0 {
				return nil, ErrTooLarge
			}
			result.Truncated = true
			break
		}
		result.Rows = append(result.Rows, row)
	}
	if err := rows.Close(); err != nil {
		return nil, err
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	result.Total = int64(len(result.Rows))
	return result, nil
}
