# MySQL / MariaDB

Install the native ZIP for your platform in OxideTerm ≥ 2.7.0-beta.3, then create a **MySQL / MariaDB** connection. The default address is `localhost:3306`. The database is optional. OxideTerm supplies the password from its credential store when you connect.

## Workbench

Select or expand a database in the sidebar to load its tables and views. Type in the search box to filter those names locally. Table badges show row estimates; the Data toolbar shows the exact count for the current filter.

- **Data** — Select a table or view. Enter a predicate such as `id > 10` without the WHERE keyword, then choose **Apply**. Click a column header to sort on the server. Use a unique column for stable pagination. Each page runs a filtered count and a read-only query; counts on large tables can be expensive.
- **Structure** — Inspect column types, nullability, primary keys, defaults and indexes. Refresh after DDL changes.
- **SQL** — Run one statement at a time (up to 256 KiB), or choose **Explain** to prefix it with EXPLAIN. Runs share one session, including open transactions and session settings. Browsing uses separate connections: switching databases in the tree does not change the editor’s default database. Use qualified names or run `USE database_name` in the editor.

Results preview up to 500 rows within a 2 MiB row budget. Text previews are capped at 32 KiB and binary previews at 64 bytes.

**Cancel** requests interruption. It does not undo committed changes. Cancellation can close the SQL session. Reconnect to start a fresh session and verify transaction state before retrying.

## Connection settings

Leave **SSH tunnel** set to **Direct (no SSH)** or select a saved SSH connection. Enter the database host and port as seen from the SSH server: `localhost` means the SSH server itself. OxideTerm reuses an active session or prompts you to sign in, then lists the database under that SSH session. No local port forwarding is needed.

For server verification, choose **Verify CA and hostname**. Paste a PEM CA bundle under **Advanced** for private trust roots. Without a custom CA, **Prefer TLS** allows plaintext fallback and **Require TLS** requires encryption without verification. Neither authenticates the server. A custom CA disables fallback and enables verification. Remove it before disabling TLS.

**Read-only session** sets the database session's transaction default. For enforced read-only access, use an account without write privileges. Treat filters as SQL, not untrusted search terms. Connection errors omit server-supplied details to protect credentials.

## Development

Use Go 1.26+ and Node.js 22. From this directory:

```sh
node scripts/check.mjs
go test -mod=readonly ./...
CGO_ENABLED=0 go build -mod=readonly -trimpath -ldflags="-s -w" -o /tmp/oxideterm-mysql-smoke ./cmd/oxideterm-mysql
```

`bin/oxideterm-mysql` is a POSIX launcher for source checkouts. The MySQL workflow packages native arm64 and amd64 binaries for macOS, Linux and Windows. Run it manually for ZIP artifacts without publishing. Tags matching `mysql-v*` use the marketplace release automation.

MIT © AnalyseDeCircuit.
