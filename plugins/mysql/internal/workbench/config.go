package workbench

import (
	"fmt"
	"net"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sdk"
	db "github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver"
)

func Factory(dial db.ConnectFunc) sdk.Factory {
	return func(h *sdk.Host, a sdk.OpenArgs) (sdk.Session, string) {
		if a.TypeID != "mysql" {
			return nil, "unsupported_command"
		}
		cfg, ok := config(a)
		if !ok {
			return nil, "invalid_config"
		}
		return newSession(h, a.InstanceID, cfg, dial), ""
	}
}

type sessionConfig struct {
	db.ConnectConfig
	SSHConnectionID string
}

func config(a sdk.OpenArgs) (sessionConfig, bool) {
	text := func(key, def string) string {
		v, ok := a.Config["root/"+key].(string)
		if !ok || v == "" {
			return def
		}
		return v
	}
	number := func(key string, def int) int {
		v := a.Config["root/"+key]
		if v == nil || v == "" {
			return def
		}
		n, _ := strconv.Atoi(fmt.Sprint(v))
		return n
	}
	modes := []string{"preferred", "false", "skip-verify", "true"}
	port := number("port", 3306)
	timeout := number("connect_timeout", 10)
	// Never downgrade an unrecognized verification setting to opportunistic TLS.
	for _, name := range []string{"tls_mode", "ca_pem", "host", "username", "database", "ssh_connection_id"} {
		if v := a.Config["root/"+name]; v != nil {
			if _, ok := v.(string); !ok {
				return sessionConfig{}, false
			}
		}
	}
	mode := text("tls_mode", modes[0])
	sshID := text("ssh_connection_id", "")
	if strings.IndexFunc(sshID, unicode.IsControl) >= 0 {
		return sessionConfig{}, false
	}
	sshID = strings.TrimSpace(sshID)
	if utf8.RuneCountInString(sshID) > 128 {
		return sessionConfig{}, false
	}
	host := strings.TrimSpace(text("host", "localhost"))
	if host == "" || len(host) > 255 || strings.ContainsAny(host, "/@\\,") ||
		strings.IndexFunc(host, func(r rune) bool { return unicode.IsControl(r) || unicode.IsSpace(r) }) >= 0 ||
		(strings.Contains(host, ":") && net.ParseIP(host) == nil) ||
		port < 1 || port > 65535 || timeout < 1 || timeout > 300 || !slices.Contains(modes, mode) {
		return sessionConfig{}, false
	}
	readOnly, ok := a.Config["root/read_only"].(bool)
	if !ok && a.Config["root/read_only"] != nil {
		return sessionConfig{}, false
	}
	cfg := db.ConnectConfig{Host: host, Port: uint16(port), Username: text("username", "root"), Database: text("database", ""),
		Password: a.Credentials["root/password"], TLSMode: mode, CAPEM: text("ca_pem", ""),
		ReadOnly: readOnly, Timeout: time.Duration(timeout) * time.Second}
	return sessionConfig{ConnectConfig: cfg, SSHConnectionID: sshID}, true
}
