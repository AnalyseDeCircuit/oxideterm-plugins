package sqldriver_test

import (
	"context"
	"errors"
	"net"
	"strings"
	"testing"
	"time"

	db "github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver"
	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver/mysql"
)

func TestTunnelDialAndErrorBoundary(t *testing.T) {
	for _, mode := range []string{"true", "preferred", "skip-verify", "false"} {
		called := false
		c := db.ConnectConfig{Host: "private.invalid", Port: 1234, Username: "user", Password: "sensitive", TLSMode: mode, Timeout: time.Second,
			DialFunc: func(ctx context.Context, network, addr string) (net.Conn, error) {
				called = true
				if _, ok := ctx.Deadline(); !ok || network != "tcp" || addr != "private.invalid:1234" {
					t.Error("wrong tunnel destination or timeout")
				}
				return nil, errors.New("sensitive")
			}}
		if _, err := mysql.Connect(t.Context(), c); !called || err == nil || strings.Contains(err.Error(), "sensitive") {
			t.Errorf("%s: dial called=%t, unexpected error boundary", mode, called)
		}
		c.CAPEM = "invalid certificate"
		called = false
		if _, err := mysql.Connect(t.Context(), c); called || err == nil {
			t.Error("invalid CA must fail before dialing")
		}
	}
}
