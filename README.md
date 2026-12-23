# dbx

Terminal database explorer — DataGrip-like UX, opencode-like UI.

> **Status: early development.** See [ROADMAP.md](ROADMAP.md) and
> [docs/ui-ux.md](docs/ui-ux.md) for the design concept.

## What is this?

`dbx` is a TUI (terminal UI) database client. Browse schemas, run queries in
multi-tab consoles, inspect DDL, visualize ERD, and edit table data inline
(insert / update / delete) — all without leaving your terminal. Works great
over SSH.

## Install

Prebuilt binaries ship on every [release](https://github.com/go-routine-id/dbx/releases/latest).

### One-line install (macOS & Linux)

Detects your platform, downloads the right binary, and installs it:

```bash
curl -fsSL https://raw.githubusercontent.com/go-routine-id/dbx/main/install.sh | bash
```

### Manual install

Not sure which asset to grab? Check your platform first:

```bash
uname -s -m
# Darwin arm64  → dbx-macos-arm64
# Darwin x86_64 → dbx-macos-x86_64
# Linux  x86_64 → dbx-linux-x86_64
```

### macOS

```bash
# Apple Silicon (M1/M2/M3)
curl -L -o dbx https://github.com/go-routine-id/dbx/releases/latest/download/dbx-macos-arm64
chmod +x dbx && sudo mkdir -p /usr/local/bin && sudo mv dbx /usr/local/bin/

# Intel
curl -L -o dbx https://github.com/go-routine-id/dbx/releases/latest/download/dbx-macos-x86_64
chmod +x dbx && sudo mkdir -p /usr/local/bin && sudo mv dbx /usr/local/bin/
```

Gatekeeper may block the unsigned binary — allow it with `xattr -d com.apple.quarantine /usr/local/bin/dbx`.

### Linux (x86_64)

```bash
curl -L -o dbx https://github.com/go-routine-id/dbx/releases/latest/download/dbx-linux-x86_64
chmod +x dbx && sudo mkdir -p /usr/local/bin && sudo mv dbx /usr/local/bin/
```

### Windows (x64)

Download `dbx-windows-x86_64.exe` from the [latest release](https://github.com/go-routine-id/dbx/releases/latest), rename it to `dbx.exe`, and drop it into a folder on your `PATH`.

### Run

```bash
dbx
```

Press `a` to add a connection, `t` to test-ping it, then `Enter` to connect.

### Upgrade

```bash
dbx --self-update
```

Downloads the latest release for your platform and swaps it in place. If the
binary lives in a root-owned directory, re-run it with `sudo`. Your config
(`~/.config/dbx/config.toml`) is untouched.

## Features

| | Feature |
|---|---|
| ✅ | Database explorer tree (schema → table → columns/indexes) — seven drivers |
| ✅ | Multi-tab query consoles with persistent scratch files |
| ✅ | Result grid with paging + CSV / SQL export |
| ✅ | DDL popup (table definition, indexes, foreign keys) |
| ✅ | **ERD view rendered in-terminal** — braille canvas with crow's-foot notation, pannable |
| ✅ | In-place data editing: `Enter` to edit cell, `i` to insert row, `x` to delete (with SQL preview) |
| ✅ | `NULL` assignment via `Ctrl+N` on nullable columns |
| ✅ | Confirm-before-delete for saved connections |
| ✅ | Contextual autocomplete (tables, columns, keywords) with `Enter` / `Tab` to accept |
| ✅ | Saved query collections + per-connection query history |
| ✅ | SQLite support — point a connection at a `.db` file, no server needed |
| ✅ | Startup update check + in-place `dbx --self-update` |
| ✅ | Row detail view (`v`) + free-text cell search (`Ctrl+F` / `Ctrl+G`) |
| ✅ | **EXPLAIN plan tree** with the costliest node highlighted (`Ctrl+P`) |
| ✅ | Foreign-key navigation both ways — follow a key (`f`) or find what references a row (`F`) |
| ✅ | Schema diff against another saved connection, with migration SQL (`Alt+D`) |
| ✅ | Running-query monitor with cancel (`Ctrl+K`) |
| ✅ | Console watch mode — auto re-run every 1/5/15/60s (`Ctrl+W`) |
| ✅ | ERD export to SVG + Mermaid (`E`) |
| ✅ | SQL Server support (tiberius / TDS) |
| ✅ | SSH tunnel per connection (`[connections.ssh]`) |
| ✅ | Light theme (`theme = "light"`) |
| ✅ | Excel (xlsx) + SQL dump export formats |
| ✅ | Transactions — autocommit toggle (`Ctrl+T`) with commit / rollback |
| ✅ | Automatic reconnect on dropped connections, with query retry |
| ✅ | Per-node context menu in the explorer tree (`Ctrl+O`) |
| ✅ | Create Table / Create Database forms with live SQL preview — type-aware per driver |
| ✅ | Grid column resize (`<` / `>`, or Alt+drag the header separator) + multi-column sort stack |
| ✅ | mTLS client certificates for MySQL / PostgreSQL / Redis / ClickHouse (`ssl_ca` / `ssl_cert` / `ssl_key`) |
| ✅ | ClickHouse, MongoDB and Redis drivers (see driver table below) |
| ✅ | Create table (column form with live SQL preview, `a` → table) and create database (`N` on a database node) |

The ERD renderer uses [flowmaid](https://github.com/go-routine-id/flowmaid)
for automatic layout and crow's-foot geometry, painted into a
`ratatui::widgets::canvas` with the `Braille` marker so curves stay smooth
inside a terminal grid.

## Preview
<img width="1314" height="1044" alt="image" src="https://github.com/user-attachments/assets/a8b3a8e1-30b6-4998-aecf-864842dac0bd" />
<img width="1314" height="1044" alt="image" src="https://github.com/user-attachments/assets/c86ebb64-bd8e-43a3-a204-bd14fdeaacd5" />
<img width="1314" height="1044" alt="image" src="https://github.com/user-attachments/assets/30e780b7-43b4-42fe-b577-778f9cd4c9d3" />
<img width="1314" height="1044" alt="image" src="https://github.com/user-attachments/assets/a149d6d6-2b2d-4dff-9d6e-ff23470bd452" />




## Driver support

| Driver | Status |
|---|---|
| MySQL | ✅ implemented |
| PostgreSQL | ✅ implemented |
| SQL Server | ✅ implemented (tiberius; 2012+ for OFFSET/FETCH paging) |
| SQLite | ✅ implemented (file-based — set the file path in the `database` field) |
| ClickHouse | ✅ implemented (HTTP interface, port 8123/8443; read/query-focused) |
| MongoDB | ✅ implemented (browse collections, inferred schema, read-only JSON console) |
| Redis | ✅ implemented (keys grouped by `:` prefix, raw command console, INFO/SLOWLOG) |

### MongoDB console format

The query console on a MongoDB connection takes one JSON object per command,
run against the selected database:

```json
{ "collection": "users", "find": { "filter": {"age": {"$gte": 18}}, "sort": {"_id": 1}, "limit": 50 } }
{ "collection": "users", "aggregate": [ {"$group": {"_id": "$city", "n": {"$sum": 1}}} ] }
```

Extended values: `{"$oid": "<24-hex>"}` for ObjectId, `{"$date": "<rfc3339>"}`
for BSON dates. v1 is read-only (find/aggregate, hard cap 1000 rows): a
pipeline containing `$out` or `$merge` — including inside a `$lookup` or
`$facet` sub-pipeline — is rejected before it reaches the server, since those
stages rewrite a collection. Commands are separated by object boundaries, not
`;` — several objects in one console run as several commands.

### Redis console

The console on a Redis connection accepts raw commands (`SCAN 0 MATCH user:*`,
`HGETALL user:1`, `INFO`, `SLOWLOG GET 10`) with shell-style quoting; replies
render in the result grid. **One command per line** — a `;` is data, not a
separator — and `#` starts a comment line. Keyspace-clearing commands
(`FLUSHDB`, `FLUSHALL`, `SCRIPT`/`FUNCTION FLUSH`, `SHUTDOWN`, `SWAPDB`,
`REPLICAOF`/`SLAVEOF`, `CLUSTER RESET`/`FLUSHSLOTS`, and an `EVAL` whose
script calls a flush) go through the same confirm dialog as `DROP` /
`TRUNCATE` do in SQL. `SELECT` is refused: every pane shares one connection,
so switching db in the console would silently move the explorer with it —
pick the database in the tree instead. The explorer groups keys into
collections by their first `:` prefix.

All SQL is built through a generic helper layer (`quote_ident`,
`single_row_suffix`, `render_*`, `build_where_for_row`, `build_insert_sql`)
keyed off `DriverInfo::name`, so the same code path produces valid SQL for
every driver. New drivers only need to implement the `Driver` async trait
and the rest of the app just works.

## Keyboard shortcuts (Explorer)

| Key | Action |
|---|---|
| `Tab` | Toggle focus between tree and workspace |
| `c` | New SQL console tab |
| `g` | **Generate ERD** for the selected database |
| `0` (in ERD tab) | Reset ERD viewport (pan + zoom) |
| `h` / `j` / `k` / `l` (in ERD tab) | Pan ERD viewport |
| `PageUp` / `PageDown` (in ERD tab) | Scroll ERD viewport one page |
| `+` / `-` (in ERD tab) | Zoom in / out |
| `.` / `,` (in ERD tab) | Select next / previous node |
| `Enter` (on ERD node) | Open that table's DDL |
| `Ctrl+Enter` / `Alt+Enter` | Run the statement under the cursor |
| `F5` | Run every statement in the console |
| `Ctrl+Z` / `Ctrl+Y` | Undo / redo in the editor |
| `Enter` / `Space` | Open / expand tree node |
| `i` (in table tab) | Insert a new row |
| `Enter` (on cell, in table tab) | Edit cell |
| `x` (on row, in table tab) | Delete row (with SQL confirm) |
| `Ctrl+N` (in cell edit / insert) | Set cell to `NULL` (nullable columns only) |
| `Ctrl+G` (in cell edit / insert) | Revert to the original value / leave the column to its default |
| `Alt+Enter` (in cell edit / insert) | Insert a line break |
| `Ctrl+←` / `Ctrl+→`, `Ctrl+W`, `Ctrl+U` (in cell edit / insert) | Jump by word, delete word, clear to line start |
| `y` / `Y` | Copy cell / row |
| `w` / `Alt+W` | Close active tab (`Alt+W` also from the console editor) |
| `?` | Help overlay |

### Mouse

Mouse capture is enabled so you can click an ERD node to open its context
menu, click a workspace tab to switch to it, and click outside a popup to
dismiss it. Two-finger scrolling works in both axes: vertically it walks rows,
horizontally it walks columns (and pans the ERD). Consequence: **selecting/copying text in
the terminal requires holding `Shift`** (standard for TUI apps with mouse
support). Mouse capture is released automatically when the app exits.

## Configuration

Config lives in `config.toml` (`~/.config/dbx/config.toml`, or `$DBX_CONFIG` /
`--config`). Keys:

| Key | Default | Description |
|---|---|---|
| `connections` | `[]` | Saved connection entries |
| `page_size` | `50` | Rows fetched per page in the data grid |
| `theme` | `"dark"` | Colour palette: `dark` or `light` (for bright terminals) |

A connection can reach its database through an SSH bastion — add an
`[connections.ssh]` table to the entry (config file only; the add/edit form
preserves it). dbx spawns the system `ssh` with `-N -L` and points the driver
at the forwarded loopback port; authentication comes from your agent /
`~/.ssh/config` (BatchMode is on, so interactive prompts are never expected):

```toml
[[connections]]
name = "prod-pg"
driver = "postgres"
host = "db.internal"      # resolved on the bastion side
port = 5432
user = "app"
password = "$ENV:PROD_PG_PASS"
database = "appdb"

[connections.ssh]
host = "bastion.example.com"
# port = 22                     # optional, this is the default
# user = "deploy"               # optional, falls back to ssh's own default
# identity_file = "~/.ssh/id_ed25519"  # optional, ~ is expanded
# local_port = 15432            # optional, a free port is picked when 0/missing
```

A connection can also use mTLS (client-certificate authentication) or a
custom CA — set PEM file **paths** on the entry (config file only; the
add/edit form preserves them). Only paths are stored; the key material
itself never enters the config:

| Key | Default | Description |
|---|---|---|
| `ssl_ca` | unset | Path to the CA certificate (PEM) used to verify the server |
| `ssl_cert` | unset | Path to the client certificate (PEM); must be set together with `ssl_key` |
| `ssl_key` | unset | Path to the client private key (PEM); must be set together with `ssl_cert` |

```toml
[[connections]]
name = "prod-mysql"
driver = "mysql"
host = "db.example.com"
user = "app"
ssl_mode = "verify"
ssl_ca = "/etc/dbx/certs/ca.pem"
ssl_cert = "/etc/dbx/certs/client.pem"
ssl_key = "/etc/dbx/certs/client-key.pem"
```

Client certificates are read by the MySQL, PostgreSQL, Redis and ClickHouse
drivers. SQL Server (tiberius) has no client-certificate API in the pinned
driver version, and the MongoDB driver builds its URI without them — the
fields are ignored there.

`ssl_mode` takes `disable` (plaintext), `require` (encrypt) or `verify`
(encrypt **and** validate the server certificate). What `require` means in
practice differs per driver, because each one delegates to its own TLS stack:

| Driver | `require` | `verify` |
|---|---|---|
| Redis | Encrypted, certificate **not** checked | Validated against `ssl_ca`, else the OS trust store |
| ClickHouse | Encrypted, certificate **not** checked (`ssl_ca` is ignored — pin with `verify`) | Validated against `ssl_ca`, else the OS trust store |
| MySQL | Encrypted; sqlx verifies when `ssl_ca` is set | Validated against `ssl_ca` |
| PostgreSQL | sqlx upgrades to verification when `ssl_ca` is set | Validated against `ssl_ca` |
| MongoDB | Encrypted **and** verified — the rustls backend always verifies | Same as `require` |
| SQL Server | Encrypted; trust settings come from tiberius | Validated |

Redis connects over TLS (`rediss://` in URL terms) as soon as `ssl_mode` is
set — before v0.5.2 the field was accepted but ignored on Redis, so an
existing entry carrying `ssl` / `ssl_mode` against a plaintext server now
fails to connect and needs the field removed. ClickHouse defaults to `verify`
when the port is 8443 and nothing is configured. The legacy `ssl = true`
boolean means `verify` (never accept-any) on Redis and ClickHouse.

On Redis and ClickHouse, setting a certificate path while TLS is off is
rejected at connect time rather than silently ignored.

Environment variables:

| Env | Description |
|---|---|
| `DBX_CONFIG` | Config file path override (same as `--config`) |
| `DBX_DEFAULT_HOST` | Default host pre-filled in the "New Connection" form |
| `DBX_DEFAULT_PORT` | Default port pre-filled in the form |
| `DBX_DEFAULT_USER` | Default username pre-filled in the form |
| `DBX_DEFAULT_PASSWORD` | Default password pre-filled in the form |
| `DBX_DEFAULT_DATABASE` | Default database pre-filled in the form |

Passwords may reference environment variables directly: `password = "$ENV:MY_DB_PASS"`.

## Tests

`cargo test` is hermetic and offline. The driver tests that need real servers
are `#[ignore]`d and run separately against Docker containers (Redis,
MongoDB, ClickHouse — including TLS with a generated self-signed CA, so
`ssl_mode = "require"` and `"verify"` are proven to behave differently):

```bash
cargo test -- --ignored --test-threads=2
```

On Colima, point Docker at its socket first:

```bash
export DOCKER_HOST="unix://$HOME/.colima/default/docker.sock"
```

## Tech

Built in Rust with [ratatui](https://github.com/ratatui-org/ratatui),
[sqlx](https://github.com/launchbadge/sqlx), and
[flowmaid](https://github.com/go-routine-id/flowmaid).

## License

GPL-3.0-or-later — see [LICENSE](LICENSE).
