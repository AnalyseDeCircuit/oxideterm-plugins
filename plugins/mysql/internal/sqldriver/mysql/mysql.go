package mysql

import (
	"context"
	"database/sql"
	"io"
	"log"
	"net"
	"strconv"

	"github.com/AnalyseDeCircuit/oxideterm-plugins/plugins/mysql/internal/sqldriver"
	driver "github.com/go-sql-driver/mysql"
)

func Connect(ctx context.Context, c sqldriver.ConnectConfig) (sqldriver.Adapter, error) {
	cfg := driver.NewConfig()
	cfg.Net = "tcp"
	cfg.Addr = net.JoinHostPort(c.Host, strconv.Itoa(int(c.Port)))
	cfg.User, cfg.Passwd, cfg.DBName = c.Username, c.Password, c.Database
	cfg.Timeout = c.Timeout
	cfg.DialFunc = c.DialFunc
	cfg.Logger = log.New(io.Discard, "", 0)
	tlsConfig, err := c.TLS()
	if err != nil {
		return nil, err
	}
	cfg.TLS = tlsConfig
	cfg.AllowFallbackToPlaintext = c.TLSMode == "preferred" && tlsConfig.RootCAs == nil
	connector, err := driver.NewConnector(cfg)
	if err != nil {
		return nil, sqldriver.ErrConfig
	}
	return sqldriver.Open(ctx, c, sql.OpenDB(connector), catalog)
}

var catalog = sqldriver.Catalog{
	Schemas: "SHOW DATABASES",
	Tables: `SELECT TABLE_NAME,TABLE_TYPE,TABLE_ROWS FROM information_schema.TABLES
 WHERE TABLE_SCHEMA=? ORDER BY TABLE_NAME`,
	Columns: `SELECT COLUMN_NAME,COLUMN_TYPE,IS_NULLABLE='YES',COLUMN_KEY='PRI',COLUMN_DEFAULT
 FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=? AND TABLE_NAME=? ORDER BY ORDINAL_POSITION`,
	Indexes: `SELECT INDEX_NAME,CONCAT(INDEX_TYPE,' (',
 GROUP_CONCAT(CONCAT(COALESCE(COLUMN_NAME,'<expression>'),IF(COLLATION='D',' DESC',''))
 ORDER BY SEQ_IN_INDEX SEPARATOR ', '),')'),NON_UNIQUE=0
 FROM information_schema.STATISTICS WHERE TABLE_SCHEMA=? AND TABLE_NAME=?
 GROUP BY INDEX_NAME,INDEX_TYPE,NON_UNIQUE ORDER BY INDEX_NAME`,
}
