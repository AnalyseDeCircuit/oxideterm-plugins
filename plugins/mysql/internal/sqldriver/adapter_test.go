package sqldriver

import (
	"bytes"
	"encoding/json"
	"math"
	"strings"
	"testing"
)

func TestBrowseSQL(t *testing.T) {
	if quoteIdent("a`b") != "`a``b`" {
		t.Fatal("embedded delimiter")
	}
	r := BrowseRequest{Schema: "test", Table: "order", SortColumn: "order id", Descending: true, Limit: 50, Offset: 100, Where: "active = 1 OR amount > 0"}
	cols := []Column{{Name: "order id"}}
	count, page, err := browseSQL(r, cols)
	if err != nil || count != "SELECT COUNT(*) FROM `test`.`order` WHERE (active = 1 OR amount > 0)" ||
		page != "SELECT * FROM `test`.`order` WHERE (active = 1 OR amount > 0) ORDER BY `order id` DESC LIMIT 50 OFFSET 100" {
		t.Fatal(count, page, err)
	}
	r.Where, r.Descending = "", false
	_, page, err = browseSQL(r, cols)
	if err != nil || page != "SELECT * FROM `test`.`order` ORDER BY `order id` ASC LIMIT 50 OFFSET 100" {
		t.Fatal(page, err)
	}
	for _, alter := range []func(*BrowseRequest){
		func(r *BrowseRequest) { r.SortColumn = "missing" },
		func(r *BrowseRequest) { r.SortColumn = "order id DESC" },
		func(r *BrowseRequest) { r.Limit = 501 },
		func(r *BrowseRequest) { r.Offset = -1 },
		func(r *BrowseRequest) { r.Where = "1); DELETE FROM x; --" },
	} {
		invalid := r
		alter(&invalid)
		if _, _, err := browseSQL(invalid, cols); err == nil {
			t.Fatal(invalid)
		}
	}
}

func TestGridValues(t *testing.T) {
	for _, tc := range []struct {
		cell TypedValue
		want string
	}{
		{cell("TEXT", nil), "null"},
		{cell("BOOL", true), "true"},
		{cell("BIGINT", int64(9007199254740991)), "9007199254740991"},
		{cell("BIGINT", []byte("9007199254740992")), `"9007199254740992"`},
		{cell("BIGINT", int64(math.MinInt64)), `"-9223372036854775808"`},
		{cell("UNSIGNED BIGINT", []byte("18446744073709551615")), `"18446744073709551615"`},
		{cell("DECIMAL", []byte("12000000000000000.00100")), `"12000000000000000.00100"`},
		{cell("JSON", []byte(`{"n":9007199254740993}`)), `"{\"n\":9007199254740993}"`},
		{cell("VARBINARY", []byte{0, 15, 255}), `"0x000fff"`},
		{cell("BLOB", bytes.Repeat([]byte{0xab}, 1<<20)), `"0x` + strings.Repeat("ab", 64) + `…"`},
	} {
		got, err := json.Marshal(tc.cell)
		if err != nil || string(got) != tc.want {
			t.Fatalf("%s, want %s (%v)", got, tc.want, err)
		}
	}
}
