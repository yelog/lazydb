# Configuration

For installation, upgrades, and removal, see the
[installation guide](installation.md).

This document is the reference for LazyDB's configuration surfaces. LazyDB has
four kinds of settings:

- **Application settings** are optional overrides in `settings.toml`. The
  complete built-in values live in [`config/default.toml`](../config/default.toml).
- **Command-line options** apply to the current process. Connection-selection
  options take precedence over saved-profile selection where stated below.
- **Connection profiles** are persisted in `connections.toml` and describe how
  LazyDB connects to a database.
- **Workspace state** is persisted separately in `workspace.toml` and the `sql/`
  directory. It stores open consoles and tabs, not credentials.

Unknown TOML fields are rejected. This helps catch spelling mistakes instead of
silently accepting a setting that LazyDB does not use.

## Connection driver categories

New and edited connection forms show **Category** above **Driver**. Choose
**Relational** for PostgreSQL, CockroachDB, MySQL, MariaDB, TiDB, Oracle,
SQL Server, SQLite, DuckDB, ClickHouse, Snowflake, or BigQuery; choose **Non-relational**
for Redis, Valkey, MongoDB, Elasticsearch, or OpenSearch. Left/Right
changes the focused category or cycles drivers within that category. Categories
and drivers also support mouse selection. Narrow forms keep full driver names
in a selection-following window.

The form remembers the last driver in each category for the current draft only.
Category is derived from the selected driver and is not saved as another profile
field. Switching drivers updates automatic ports, including switches through
SQLite; explicitly entered ports and ports loaded from saved profiles are kept.

Application settings use the following precedence, from highest to lowest:

1. Explicit command-line options
2. Values present in the user's `settings.toml`
3. The embedded [`config/default.toml`](../config/default.toml)

Tables are merged recursively, so a user file should contain only values that
depart from the defaults. Arrays, when introduced by a supported setting, are
replaced as a whole. LazyDB does not copy the complete defaults into the user
directory because doing so would prevent new defaults from being inherited on
upgrade.

## Configuration Files

`AppPaths` uses `~/lazydb/` for new users on macOS and Linux. Existing users
continue using the root selected by their installation during upgrades. Set
`LAZYDB_CONFIG_HOME` to override that directory, for example:

```bash
export LAZYDB_CONFIG_HOME=$HOME/lazydb
```

Windows continues to use the standard `%APPDATA%\\lazydb\\` directory.

`AppPaths` uses the following platform-specific user configuration directories:

| File | macOS | Linux | Windows | Purpose |
| --- | --- | --- | --- | --- |
| `connections.toml` | `~/lazydb/connections.toml` | `~/lazydb/connections.toml` | `%APPDATA%\\lazydb\\connections.toml` | Saved connection profiles |
| `credential.key` | Same directory as `connections.toml` | Same directory as `connections.toml` | Same directory as `connections.toml` | Device-local key for `local_encrypted` credentials |
| `workspace.toml` | `~/lazydb/workspace.toml` | `~/lazydb/workspace.toml` | `%APPDATA%\\lazydb\\workspace.toml` | Open profiles, consoles, and tabs |
| `sql/<UUID>.sql` | `~/lazydb/sql/<UUID>.sql` | `~/lazydb/sql/<UUID>.sql` | `%APPDATA%\\lazydb\\sql\\<UUID>.sql` | SQL text for persisted consoles |
| `favorites/<name>.sql` | `~/lazydb/favorites/` | `~/lazydb/favorites/` | `%APPDATA%\\lazydb\\favorites\\` | Personal SQL favorites |
| `settings.toml` | `~/lazydb/settings.toml` | `~/lazydb/settings.toml` | `%APPDATA%\\lazydb\\settings.toml` | Application settings |
| `install.json` | `~/lazydb/install.json` | `~/lazydb/install.json` | `%APPDATA%\\lazydb\\install.json` | Native installer ownership, channel, version, and target |

Native installation data also lives in this same application directory. The
`current` symlink selects the active version and `releases/<VERSION>/` contains
downloaded native releases. `LAZYDB_CONFIG_HOME` relocates all of these files
together on macOS and Linux.

See [Prune old native releases](#prune-old-native-releases) for inspecting and
removing eligible historical releases.

`LAZYDB_CONFIG_HOME` applies to macOS and Linux only. Windows uses the standard
`%APPDATA%` roaming application-data directory. LazyDB creates private
configuration directories and writes profile files with owner-only permissions
on Unix. `--config PATH` overrides the complete
profile file for the current process; it does not relocate `credential.key` or
workspace state. On startup, LazyDB moves legacy files from
`~/Library/Application Support/dev.lazydb.lazydb/` and legacy native
installation data from `~/.local/share/lazydb/` into the selected config
directory when the destination entries do not already exist. This includes
`install.json`, `current`, and `releases/` for native installations.

The environment variable selects a different configuration root; it does not
copy profiles from the previous root. Existing roots are deliberately not
automatically merged. For example, after setting
`LAZYDB_CONFIG_HOME=$HOME/lazydb`, LazyDB reads connections from
`$HOME/lazydb/connections.toml`. Existing profiles under
`~/.config/lazydb/` remain there unless you explicitly migrate the complete
set of related files. When using `local_encrypted` credentials, migrate the
matching `credential.key` together with the profile file. Do not overwrite an
existing destination without first checking its contents.

To move a complete Unix application root, stop all LazyDB, MCP, and LSP
processes first and inspect the plan:

```bash
lazydb migrate-home --to "$HOME/lazydb" --dry-run
lazydb migrate-home --to "$HOME/lazydb" --yes
```

The migration only accepts a new destination on the same filesystem and does
not merge two existing roots. It keeps `~/.config/lazydb` as a compatibility
symlink after a successful move. If the source and destination are ambiguous,
select the source explicitly with `LAZYDB_CONFIG_HOME`.

The workspace stores open tabs in `workspace.toml` and SQL text in `sql/`.
LazyDB saves an empty welcome console as an empty workspace; a console with
user-entered SQL is treated as a draft and is not discarded merely because no
database profile is currently active.

If workspace saving fails while quitting, the UI offers retry, discard-and-quit,
or cancel-quit. Discarding applies to the current unsaved workspace snapshot;
it does not undo files that were successfully written by an earlier save.

## SQL history and temporary drafts

Use **F2 → >New Temporary SQL Console** or press **t** in **F6**. The new
TEMP tab starts unbound. Choose its target with **Space d**. Normal access,
read-only and production confirmation rules apply. Open temporary tabs stay
available in this process as you switch connections. Closing the tab or
a crash loses the text unless you explicitly save it.

LazyDB excludes temporary SQL from workspace saves, recovery exports,
conflict copies and execution history. Other information such as recent
connections and the catalog can still be saved. Database logs, terminal
scrollback, swap, the original editor file, clipboard, favorites, exports
and ordinary copies are outside this protection.

To change ordinary SQL execution history, edit `settings.toml` and restart.

```toml
[history.sql]
mode = "metadata"
# retention_days = 30
```

| Mode | Ordinary SQL executions |
| --- | --- |
| `full` (default) | Keep statements and execution metadata. |
| `metadata` | Keep timing, IDs, status, certainty, transaction outcome and row counts. Omit SQL, parameters, database and schema names, and errors. |
| `off` | Skip new execution records. |

**Ordinary SQL drafts still autosave in every mode.** Existing entries keep
their original contents. A request and its later pages keep the same policy.
MongoDB and REST history are separate.

By default there is no automatic cleanup. Set `retention_days` to a positive
integer and use **F7 → Ctrl-d** to review the count and dates, then **d** to
approve. A shorter period requires a new approval. After approval, startup
removes confirmed, terminal SQL entries requested before the cutoff, in
batches. A transaction stays until all its entries qualify. Pending and
uncertain outcomes stay for review. Manual cleanup uses the configured
period, or all eligible SQL when no period is configured. Filters do not
limit cleanup. Drafts and favorites are unaffected. SQLite and its WAL can
retain deleted data, so cleanup does not guarantee physical erasure.

## SQL favorites

Personal favorites live in `favorites/` under the application data directory.
To share a query, choose **Project** when saving. LazyDB writes a new file in
`.lazydb/queries/` under the project root (the nearest Git root or the startup
directory). Review project files before adding them to Git. SQL files contain
plain text, including any literal values in the saved statement. LazyDB adds
no connection settings or history metadata. History cleanup, workspace recovery
and deleting a console leave favorite files alone.

The [Omni SQL Favorites list](omni-bar.md#sql-favorites) includes those two
locations by default. To include other read-only SQL directories, add the
following to `settings.toml` and restart LazyDB.

```toml
[favorites]
project_dirs = ["queries", "reports/sql"]
```

The paths apply relative to each project's root. Use plain, relative directory
names. Absolute paths, parent traversal, hidden folders, linked paths, and
dependency folders such as `node_modules`, `vendor` and `target` are skipped.
Discovery visits up to 16 additional directories, eight levels deep, and
2,000 directory entries in total. It only reads file contents on request.
Files must be nonempty UTF-8 SQL up to 1 MiB. If a file changes after the
directory scan, review its new preview before pressing `Enter` again.
Use `Ctrl-r` to refresh the list after external edits.

## Command-Line Options

These options are global and can be placed before a subcommand. They are not
stored in `connections.toml`.

## Application Settings

Application settings are stored in `settings.toml` beside `connections.toml`.
The file may omit `version` and any table it does not override; omitted values
come from the embedded default configuration. The current schema version is
`1`. Dashboard monitoring uses a five-second interval by default. Change it
with:

```toml
[dashboard]
refresh_interval_seconds = 5
```

The value must be at least one second. The setting controls both metric and
process polling when the Dashboard is active.

Activating a workspace tab synchronizes the Explorer selection with that tab's
object by default (`explorer.auto_reveal_active_tab = true`). The Explorer
expands the object's ancestors and scrolls the selection into view; keyboard
focus is not changed by revealing. An active Explorer search/find view is
dismissed when an object is revealed. SQL console tabs use their execution schema
or database as the reveal target. When a tab has no matching object or its
Explorer nodes are not loaded, revealing is best effort and may fall back to
an available context or wait for metadata to load.

To disable automatic revealing, add this to `settings.toml`:

```toml
[explorer]
auto_reveal_active_tab = false
```

On PostgreSQL, MySQL, MariaDB and TiDB the Explorer requests up to 100
table names from the preferred schema during the login check. This also
works on the first connection and with caching disabled. Search and SQL
completion can use these names while the remaining pages, other schemas and
comments load. Column details are fetched on demand. If the server cannot
provide the initial page, LazyDB falls back to regular catalog discovery.

By default the Explorer remembers the first page for five minutes for up to
16 connection profiles. Reconnection checks the server, account, catalog
scope and ordered table names before reusing a page. PostgreSQL also checks
object IDs. A changed page is replaced with the fresh result.

Set `catalog_cache` under `[explorer]` in `settings.toml` to choose a mode.

| Mode | Behavior |
| --- | --- |
| `"memory"` (default) | Reuse the page during this app session. |
| `"disk"` | Also save the page on normal exit in `catalog-v1.json` in the state directory. Production profiles stay in memory. |
| `"off"` | Skip reuse and remove the disk cache on startup. |

The disk file contains profile IDs, hashes, timestamps, schema and table names
and native table IDs in plain JSON. It excludes passwords, SQL, comments, row
data, users and grants. Treat the names as potentially sensitive. Close LazyDB
and remove the file to clear it. Manual refresh always reads the server.

New connections are global by default. To restrict newly saved connections to
the current project instead, set:

```toml
[connections]
default_access = "project"
```

This setting only affects newly created connections. Editing an existing
connection preserves its current access scope.

Managed SSH tunnels use the system OpenSSH client and have one application-wide
connect deadline and keepalive policy:

```toml
[connections.ssh]
connect_timeout_seconds = 30
server_alive_interval_seconds = 30
server_alive_count_max = 3
```

`connect_timeout_seconds` accepts `1..=300`,
`server_alive_interval_seconds` accepts `1..=3600`, and
`server_alive_count_max` accepts `1..=10`. The connection deadline covers SSH
startup plus the database attempt. Per-profile SSH hosts, users, keys, config,
jump hosts, and known-hosts files are saved in `connections.toml`; see
[SSH tunnels](ssh-tunnel.md).

The complete schema and current values are best read directly in
[`config/default.toml`](../config/default.toml). Its sections are:

| Section | Settings |
| --- | --- |
| `terminal` | `mouse`, `color`, `clipboard.backend`, `clipboard.max_bytes` |
| `ui` | `icons`, `motion`, `help_panel`, `record_view` |
| `execution` | `confirmation` |
| `connections` | `default_access`, `ssh.connect_timeout_seconds`, `ssh.server_alive_interval_seconds`, `ssh.server_alive_count_max` |
| `dashboard` | `refresh_interval_seconds` |
| `explorer` | `auto_reveal_active_tab`, `catalog_cache` |
| `redis` | Scan/page sizes, value preview budgets, concurrency, temporary key-index, and metadata-cache limits |
| `updates` | `check_on_startup`, `check_interval_hours` |
| `keybindings` | `preset`, `sequence_timeout_ms`, and grouped `global`, `leader`, `panes`, `explorer`, `results`, `editor`, `overlays` tables |

Set `ui.help_panel = "help"` to open the contextual Help view first, or
`"omni"` to open Omni first. Pressing `Tab` switches between the two views and
updates this preference; the next Help shortcut uses the last selected view.
Set `ui.record_view = "fields"` to open Record View as the field list
(default), or `"json"` to open it as formatted JSON. Pressing `Tab` in Record
View switches between the two styles, and pressing `J` from the Fields view
switches to JSON; both update this preference so the next Record View opened
with `Enter` uses the last selected style. Pressing `J` on a Results grid or
Relation data view opens a temporary JSON view without changing the saved
preference.
Only the `vim` keybinding preset is currently supported. It denotes the full
command and editor contract in [Keyboard Reference](keybindings.md); text-entry
keys and modalkit's core Vim editing operations are intentionally not separate
application settings. The grouped keybinding tables contain `help`, `omni`,
`quit`, `notification-history`,
`focus-next-pane`, `focus-previous-pane`, `run-statement`, `run-buffer`,
`next-tab`, `previous-tab`, `move-tab-right`, `move-tab-left`, and `close-tab`.
Each value is a list of key
events or space-separated key sequences such as `F2`, `Ctrl-c`, `Shift-Tab`,
or `g t`; empty lists unbind a command. `omni` opens the global Omni Bar and
defaults to `F2`. The current Leader commands are
`open-dashboard`, `open-explorer`, `open-editors`, `run-leader-statement`,
`run-leader-buffer`, and `open-target-selector`.
The pane commands are `focus-pane-left`, `focus-pane-down`, `focus-pane-up`,
`focus-pane-right`, `toggle-pane-maximized`, and `reset-pane-sizes`.
The opt-in `smart-toggle-pane-maximized` command synchronizes the focused pane
with its Kitty tab's stack/previous layout. Bind it to a single key chord; see
[Kitty synchronized maximize](keybindings.md#kitty-synchronized-maximize).
The Explorer navigation commands are `explorer-move-down`, `explorer-move-up`,
`explorer-expand`, and `explorer-collapse`. The SQL Results grid commands are
`results-move-left`, `results-move-down`, `results-move-up`, and
`results-move-right`.
The remaining basic Explorer commands currently configurable are
`explorer-copy-selection`, `explorer-find`, `explorer-search`,
`explorer-new-profile`, `explorer-refresh`, and `explorer-toggle`.
`explorer-new-profile` has no default key; it remains available only as an
explicit custom binding. Use Enter on `No profiles`, or `a` followed by the
Connection option, for the default connection-creation flow.
Additional Results commands are `results-open-record`, `results-copy-cell`,
`results-copy-row`, `results-copy-row-headers`, `results-json-cell`,
`results-json-row`, `results-toggle-view`, `results-first-column`, and
`results-last-column`. Under `[keybindings.results]`, `next-set` and
`previous-set` control navigation between results from the same SQL batch.
Results row alignment is configured by `results-align-middle`,
`results-align-top`, and `results-align-bottom`.
An ordinary adjacent-key sequence remains active for 750 milliseconds by
default, and `sequence_timeout_ms` must be at least `1`. This timeout does not
apply to Space/Leader menus, including the editor's transaction submenu and `\`
alias. These menus remain active until execution, cancellation, or an input
context change; increasing the timeout is unnecessary to read Leader hints.

| Option | Values / argument | Default | Description |
| --- | --- | --- | --- |
| `--config PATH` | File path | Platform profile path | Use another `connections.toml` for this run. Parent directories are created when saving. |
| `--profile NAME` | Profile name | None | Select a saved profile at startup. Ignored as the connection source when `--url` is also supplied, although the name is used for the ad-hoc profile when available. |
| `--url URL` | Connection URL | None | Open a session-only profile. It is never persisted and takes precedence over `--profile`. |
| `--read-only` | Flag | Off | Force an ad-hoc connection to read-only. For a saved profile, the stored profile setting remains unchanged; adapter behavior is described below. |
| `connections add --name NAME --url URL` | Connection name and supported URL | None | Create a saved connection without opening the TUI. Use `--scope project|global`, `--project PATH`, and optionally `--password-env VAR` or `--password-stdin`. |
| `connections add --upsert` | Flag (requires `--scope`) | Off | Update one matching connection while retaining its UUID and saved metadata; repeated identical configuration is a no-op. |
| `connections add ... --ssh-host HOST [SSH options]` | SSH host or alias plus optional user, port, key, config, ProxyJump, and known-hosts paths | No tunnel | Attach managed SSH settings to a saved profile. `--no-ssh` clears the entire SSH table and conflicts with every SSH option. |
| `connections list [--all]` | Flag | Project-visible connections | List connections visible to the current project; `--all` includes profiles scoped to other projects. |
| `connections show SELECTOR` | Name or UUID | None | Show one saved profile without credentials. |
| `connections test SELECTOR` | Name or UUID; `--timeout 1..300` | 10 seconds | Connect and probe without changing saved configuration. The deadline covers SSH startup, the database connection, and the probe. |
| `--mouse MODE` | `auto`, `on`, `off` | `auto` | Enable mouse input automatically, force it on, or disable it. |
| `--color MODE` | `auto`, `always`, `never` | `auto` | Select automatic, forced, or disabled terminal color output. |
| `--icons MODE` | `nerd-font`, `unicode`, `ascii` | `nerd-font` | Select branded Nerd Font glyphs, standard Unicode fallbacks, or ASCII-only output. |
| `--theme-file PATH` | Theme-file-v1 JSON path | None | Load a complete external theme and watch it for changes. Ignored when color is `never`. |
| `--motion MODE` | `full`, `reduced`, `off` | `full` | Select full loading animation, reduced animation, or no animation. |
| `--confirm-execution POLICY` | `risky`, `always` | `risky` | Confirm only risky SQL statements, or confirm every execution. |

## External Theme File

`--theme-file PATH` loads a `theme-file-v1` JSON document at startup and polls
for replacements while LazyDB runs. It must contain `"version": 1` and a
`"colors"` object with all semantic UI and SQL syntax color keys. Values are
`"default"` or six-digit `#rrggbb` colors. Unknown or missing fields,
unsupported versions, invalid colors, unreadable or non-regular paths, and
input larger than 16 KiB are rejected.

Use `"default"` for `background` and `surface` to inherit the terminal
background. On solid accent and error fills, LazyDB chooses a contrasting
foreground from the palette, falling back to black or white when needed.
Active tab icons share their label color. Inactive tabs keep driver colors.

Invalid or unavailable files preserve the last valid theme, or the built-in
theme if none has loaded. `--color never` takes precedence and uses the plain
built-in theme without reading or watching the file. A valid replacement is
applied without restarting the TUI; polling means it is not necessarily
visible immediately.

The `lazydb.nvim` plugin follows Neovim colors by default. To use the same
built-in theme as a direct terminal launch, set `theme = { follow = false }`
in the [plugin options](sql-language-server.md#neovim-integration). This skips
the theme probe and omits `--theme-file`. Leave `color` unset to use LazyDB's
configured color mode. After reloading the plugin configuration, run
`:LazyDBRestart` in each tab with an existing session to apply the change.

With `theme.follow = true`, the plugin probes `lazydb capabilities --json`,
publishes a private owner-only snapshot atomically, and passes `--theme-file`
to LazyDB. `:LazyDBRefreshTheme` and `require("lazydb").refresh_theme()`
immediately publish a new snapshot for sessions that follow Neovim. The plugin
coalesces `ColorScheme` and `background` changes automatically.
Probe, permission, publication, and unsupported-CLI failures fall back to the
built-in theme and leave the session running. The result remains limited by
Neovim highlight groups and terminal color support.

Clipboard output uses the system clipboard by default. To explicitly send copy
operations as OSC 52 to the terminal, or disable clipboard writes, set:

```toml
[terminal.clipboard]
backend = "osc52" # "system", "osc52", or "off"
max_bytes = 1000000
```

`max_bytes` limits the base64-encoded OSC 52 payload. Oversized payloads are
rejected without truncation. OSC 52 is write-only and has no reliable delivery
confirmation, so successful sends are reported as sent to the terminal
clipboard. The system backend does not fall back to OSC 52, and no tmux
passthrough or automatic backend selection is performed. The terminal must
support OSC 52 and may need its own permission setting; SSH and tmux forwarding
are environment-dependent and are not established by LazyDB.

Clipboard copy actions are explicit: keyboard commands and view buttons issue a
copy request, while mouse drag previews and automatically copies text in
supported text views when the button is released. The preview then disappears.
Dragging does not copy grid cells, rows, form fields, or selector text.
The complete-value paths are the selected grid cell/row commands, Record View's
cell/row buttons, and the text-detail view's `Copy all` button. Visual mode
selection remains a separate persistent editor state; mouse drag is a one-shot
copy gesture.

The default `Ctrl-c` quit binding is unchanged. `Ctrl-Shift-s` is the separate
global command that releases mouse capture for terminal-native selection; it is
not a clipboard write and `Esc` restores capture.

`--color`, `--mouse`, `--icons`, `--motion`, and `--confirm-execution` override
`settings.toml` for the current process. The `--config` option is also accepted by agent and
MCP commands so they read the same profile set.

Subcommand-specific options are not connection-file settings. The available
machine-readable and operational commands are:

| Command | Purpose |
| --- | --- |
| `lazydb version [--json]` | Print version, CLI API, revision, and driver information |
| `lazydb capabilities [--json]` | Print the stable CLI feature/driver contract |
| `lazydb doctor [--json] [--profile NAME]` | Check locale, drivers, and credential-store readiness without database I/O |
| `lazydb agent connections/context/schema-search/query/describe/execute` | Run project-scoped JSON database operations |
| `lazydb mcp serve/setup/doctor` | Start, register, or inspect the local stdio MCP server |
| `lazydb lsp --stdio [--project PATH] [--dialect DIALECT]` | Start the SQL/MyBatis language server |
| `lazydb update [--check] [--channel stable\|beta] [--json]` | Check or apply a native installation update |
| `lazydb uninstall [--dry-run] [--yes] [--purge] [--json]` | Inspect or remove a native installation |
| `lazydb migrate-home --to PATH [--dry-run] [--yes] [--json]` | Move the complete Unix application root |

Agent and MCP execution options include `--project`, `--connection`, `--limit`,
`--sql`, `--file`, and `--write-policy`. The default database write policy is
`deny`. For MCP, `serve` also accepts `--backup-dir DIR`, `--restore-dir DIR`
and `--copy-dir DIR` to enable individual native operations in existing project
directories. See [Coding-Agent Database Access](coding-agent-access.md#native-data-operations).

## ClickHouse Profiles

ClickHouse uses its HTTP(S) interface. Use `clickhouse://host[:8123]/database`
for HTTP or `clickhouses://host[:8443]/database` for verified HTTPS. Explicit
ports are preserved. If no database or user is supplied, ClickHouse's `default`
database and user are used. Passwords are stored using the selected LazyDB
credential policy and sent in the `X-ClickHouse-Key` request header; they are
not embedded in the HTTP URL. `SSL mode = Disable` selects HTTP; every other
SSL mode uses HTTPS with certificate verification. The adapter does not convert
native TCP ports or silently downgrade TLS.

ClickHouse maps the selected database to LazyDB's database/schema catalog
namespace. The profile's visible-object selection scopes Explorer search and
catalog requests. See [database capabilities](database-capabilities.md#clickhouse)
for supported objects, mutation boundaries, monitoring and transaction limits.

## CockroachDB Profiles

Select CockroachDB before pasting a PostgreSQL connection URL, or use
`cockroachdb://` directly. The driver defaults to SQL port `26257`, database
`defaultdb`, and schema `public`. Non-interactive imports can use
`connections add --driver cockroachdb --url 'postgresql://...'`.

PostgreSQL and CockroachDB accept `sslrootcert`, `sslcert`, `sslkey`, and
`options` URL parameters. They are preserved in optional `pg_options` profile
configuration and through database/schema switches. Certificate parameters
contain local file paths. Use `sslmode=verify-full` for verified secure
connections. See [CockroachDB setup and tests](cockroachdb.md).

## Snowflake Profiles

Snowflake connects through its SQL API over certificate-verified HTTPS on port
`443`. Supply the full account hostname, such as
`org-account.snowflakecomputing.com`, and an explicit database:

```text
snowflake://alice@org-account.snowflakecomputing.com/ANALYTICS?schema=PUBLIC&warehouse=COMPUTE_WH&role=ANALYST&token_type=PROGRAMMATIC_ACCESS_TOKEN
```

Enter the token in **Access token** and choose the existing local encrypted or
system credential storage. A token in the URL password position is extracted
into the same secret flow; generated URLs omit it. Percent-encode reserved
characters when importing a URL with a token. `schema` defaults to `PUBLIC`;
`warehouse` and `role` are optional, and `token_type` defaults to
`PROGRAMMATIC_ACCESS_TOKEN`. The other supported types are `OAUTH` and
`KEYPAIR_JWT`. Unknown or repeated options, invalid token types, TLS downgrade
options, and ports other than `443` are rejected.

Saved profiles use `kind = "snowflake"`, `url_format = "snowflake"`,
`ssl_mode = "verify-full"`, and separate `database` and `default_schema` fields.
The optional `snowflake_options` table holds warehouse, role, and token type;
the access token stays in the selected credential store. URL and form edits
preserve these options. See [Snowflake](snowflake.md) for authentication setup,
SQL API session limits, and verification coverage.

## OpenSearch Profiles

Select **Non-relational → OpenSearch**, or import `opensearch://host:9200` for
HTTP / `opensearchs://user@host:9200` for verified HTTPS. Both default to `9200`.
Select **Basic Auth** and enter username/password, or explicitly select **None**
for a server that accepts unauthenticated requests. URL credentials select Basic;
generated OpenSearch URLs omit both username and password. API keys and AWS
SigV4 are not implemented.

Saved profiles use `kind = "opensearch"`, `url_format = "open-search"` or
`"open-search-tls"`, and `ssl_mode = "disable"` or `"verify-full"`. The optional
`opensearch_options` table holds `auth = "basic"` / `"none"` and `ca_cert_path`
for a PEM CA certificate/bundle. These options are separate from Elasticsearch's
options. A CA path requires verified HTTPS; hostname checks remain active.
Credentials use the existing `credential_policy`, not this options table. The
Database field is a virtual catalog namespace, defaulting to `default`, and does
not restrict native REST request paths. See [OpenSearch](opensearch.md) for
permission differences, write/cancellation behavior and verification limits.

## BigQuery Profiles

Choose **Relational → BigQuery**. Authentication uses ADC with automatic refresh;
complete developer login outside LazyDB with `gcloud auth application-default login`,
set `GOOGLE_APPLICATION_CREDENTIALS` to a service-account JSON, or select an
explicit ADC credentials file. No password field or token is stored in the profile.

```text
bigquery://billing-project/analytics?data_project=data-project&location=US&maximum_bytes_billed=1000000000&query_timeout_secs=120
```

`database` is the execution/billing project, `default_schema` is the dataset,
and `bigquery_options.data_project` is the default data project (otherwise the
execution project). The API endpoint is fixed verified Google HTTPS; the URL
project is not a server. Options are `data_project`, `location`, `credentials_file`,
`maximum_bytes_billed` (default 1 GB), `query_timeout_secs` (default 120, range
1–86400), and shared read-only flags. Credentials JSON and tokens are never
exported. File paths are nonsecret profile configuration. Every query, including
preview and DDL, uses the billing cap; result row/byte limits and SQL LIMIT do
not constrain scan cost. See [BigQuery](bigquery.md) for IAM, ADC sources,
project discovery limits, cancellation and verification scope.

## Connection Profile Fields

The current profile file format is version `6`:

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `id` | UUID string | Generated on creation | Stable identity used by workspace state and system credential references. Must be unique within the file. |
| `name` | String | Derived from the database, host, or SQLite filename | Name shown in the Explorer and accepted by `--profile` and agent `--connection`. |
| `access` | Table | `{ scope = "global" }` | Controls which projects can see a saved profile. |
| `kind` | `postgres`, `cockroachdb`, `mysql`, `mariadb`, `tidb`, `oracle`, `sqlserver`, `sqlite`, `duckdb`, `redis`, `valkey`, `mongodb`, `clickhouse`, `snowflake`, `bigquery`, `elasticsearch`, `opensearch` | Required | Database adapter to use. Oracle requires Oracle Instant Client; DuckDB requires an optional C API runtime. Redis/Valkey use key/value workflows; MongoDB uses document workflows. See [database capabilities](database-capabilities.md). |
| `url_format` | Kebab-case enum | Driver-specific | URL spelling used when LazyDB displays or regenerates the connection URL. |
| `host` | String or `null` | `null` | Server hostname or address. PostgreSQL/CockroachDB, MySQL/MariaDB/TiDB, Oracle, SQL Server, and Redis use this field. |
| `port` | Integer or `null` | Driver default when imported | Server port. PostgreSQL defaults to `5432`, CockroachDB to `26257`, MySQL/MariaDB to `3306`, TiDB to `4000`, Oracle to `1521`, SQL Server to `1433`, and Redis to `6379`. SQL Server profiles require an explicit TCP port when connecting. |
| `user` | String or `null` | `null` | Server login name. SQL Server uses SQL username/password authentication; SQLite does not use it. |
| `database` | String or `null` | `null` | Database name for PostgreSQL/CockroachDB, MySQL/MariaDB/TiDB, Snowflake, Oracle service, or SQL Server; BigQuery execution/billing project; logical SQLite path value; or non-negative Redis logical database number. |
| `default_schema` | String or `null` | `null` | PostgreSQL/CockroachDB `currentSchema`, SQL Server schema, Snowflake schema (defaults to `PUBLIC`), BigQuery default dataset, or SQLite `main`. MySQL, MariaDB, and TiDB have no separate default-schema field. |
| `sqlite_path` | Path or `null` | `null` | SQLite file path. It is `null` for an in-memory database. |
| `duckdb_path` | Path or `null` | `null` | DuckDB file path. It is `null` for an in-memory database. |
| `ssl_mode` | `disable`, `prefer`, `require`, `verify-ca`, `verify-full` | `prefer` | TLS policy for PostgreSQL/CockroachDB, MySQL/MariaDB/TiDB, Oracle, SQL Server, and Redis. SQLite always uses `disable`; Redis accepts `disable` or a TLS-enabled mode, not `prefer`. Snowflake requires `verify-full` and port `443`. OpenSearch accepts only `disable` (HTTP) or `verify-full` (verified HTTPS). |
| `pg_options` | Optional table | Absent | PostgreSQL/CockroachDB `ssl_root_cert`, `ssl_client_cert`, `ssl_client_key` paths and startup `options`. |
| `snowflake_options` | Table or omitted | PAT with no warehouse or role override | Snowflake `warehouse`, `role`, and `token_type`; accepts `PROGRAMMATIC_ACCESS_TOKEN`, `OAUTH`, or `KEYPAIR_JWT`. Contains no credentials. |
| `opensearch_options` | Optional table | Basic auth, no extra CA | OpenSearch `auth` (`basic`/`none`) and `ca_cert_path`; independent of Elasticsearch options, contains no credentials. |
| `bigquery_options` | Table or omitted | ADC, 1 GB billing cap, 120 second timeout | `credentials_file`, `data_project`, `location`, `maximum_bytes_billed`, `query_timeout_secs`; contains no credential contents. BigQuery `database` is the billing project and `default_schema` is its default data dataset. |
| `ssh` | Optional table | Absent (direct connection) | Managed SSH settings: `host`, optional `port`, `user`, `identity_file`, `config_file`, `proxy_jump`, and `known_hosts_file`. Contains paths but no SSH secrets. |
| `credential_policy` | Tagged table | `{ policy = "none" }` | Where the password or Snowflake access token comes from. |
| `read_only` | Boolean | `false` | Requests adapter-level read-only behavior. Use database grants for authorization. |
| `environment` | `development`, `staging`, `production` | `development` | Environment label used by the UI and agent write-policy checks. |
| `catalog_scope` | Table | Derived from database and schema | Databases and schemas visible to Explorer and completion. |

SSH settings are optional, and an absent `ssh` table means a direct connection.
The database `host` and `port` remain the logical endpoint used by the database
from the final bastion; do not replace them with a local forwarded port. SSH is
accepted for PostgreSQL, CockroachDB, MySQL, MariaDB, TiDB, SQL Server, Redis,
Valkey, MongoDB, ClickHouse, Elasticsearch, and OpenSearch. It is rejected for
Oracle, SQLite, DuckDB, Snowflake, and BigQuery. See [SSH tunnels](ssh-tunnel.md)
for authentication, ProxyJump, TLS, cleanup, verification status, and the
external port-forward alternative.

Oracle profiles use the native Oracle client. LazyDB first checks the
`LAZYDB_ORACLE_CLIENT_LIB_DIR` environment variable, then
`~/.local/share/lazydb/oracle/current`, and finally the Oracle client's normal
library search paths. The selected directory must contain the ARM64
`libclntsh.dylib` on Apple Silicon. Client discovery is process-wide; changing
the client directory requires restarting LazyDB.

`url_format` accepts `cockroachdb`, `postgres`, `postgresql`, `jdbc-postgresql`
for CockroachDB; `postgres`, `postgresql`, `jdbc-postgresql` for PostgreSQL;
`mysql`, `jdbc-mysql` for MySQL; `mariadb` for MariaDB; `tidb` for TiDB; `jdbc-oracle` for Oracle;
`sqlserver`, `mssql`, `jdbc-sqlserver` for SQL Server; `sqlite`, `file-uri`,
`jdbc-sqlite` for SQLite; `duckdb` for DuckDB; `snowflake` for Snowflake; `bigquery` for BigQuery; and `redis`, `rediss` for Redis. Defaults are
`postgresql`, `mysql`, `mariadb`, `tidb`, `jdbc-oracle`, `sqlserver`, `sqlite`, `duckdb`,
`snowflake`, and `redis` respectively. See the [DuckDB guide](duckdb.md) for its local file and memory URL formats.

OpenSearch additionally accepts `open-search` (default HTTP) and `open-search-tls`
(verified HTTPS); their URL schemes are `opensearch://` and `opensearchs://`.

TiDB profiles retain their own product identity and use `tidb://root@host:4000/database`
with MySQL-compatible TLS parameters. For TiDB Cloud, use `sslMode=verify-full`.
See [TiDB setup and capability limits](tidb.md).

### SSH Tunnel Settings

Add a `[profiles.ssh]` table to a saved profile. This example keeps the
database's logical hostname:

```toml
[[profiles]]
id = "1c73c7c0-f944-4adc-a73a-1265fe1260a9"
name = "orders-via-bastion"
kind = "postgres"
url_format = "postgresql"
host = "orders-db.internal"
port = 5432
user = "app_user"
database = "orders"
default_schema = "public"
ssl_mode = "verify-full"
credential_policy = { policy = "prompt" }
read_only = false
environment = "production"
catalog_scope = { databases = { mode = "all" } }

[profiles.ssh]
host = "bastion.example.com"
port = 2222
user = "alice"
identity_file = "~/.ssh/id_ed25519"
config_file = "~/.ssh/config"
proxy_jump = "ops@jump.example.com:2200"
known_hosts_file = "~/.ssh/known_hosts"
```

Only `host` is required. A leading `~` is expanded when the tunnel starts;
explicit key, config, and known-hosts paths must exist. Omitting `config_file`
uses OpenSSH's normal per-user configuration. Omitting `known_hosts_file` uses
OpenSSH's normal host-key files. `proxy_jump` accepts comma-separated
destinations and cannot contain whitespace.

From the CLI, `--ssh-host`, `--ssh-user`, `--ssh-port`,
`--ssh-identity-file`, `--ssh-config-file`, `--ssh-proxy-jump`, and
`--ssh-known-hosts-file` are available on `connections add`. During
`--upsert`, explicitly supplied SSH options update those fields, omitted fields
remain unchanged, and `--no-ssh` removes the complete SSH table. `--no-ssh`
conflicts with every SSH option. An ad-hoc `--url` session cannot carry managed
SSH settings, so save a profile first.

### Profile Access

Global profiles use `access = { scope = "global" }`. Project-scoped profiles use
absolute, canonical project roots:

```toml
access = { scope = "projects", roots = ["/Users/alice/src/orders"] }
```

The current project is the nearest Git root above the startup directory. Project
scope controls organization and discovery, not database authorization.

### Credential Policy

The `credential_policy` table is tagged by `policy`:

| Value | Example | Behavior |
| --- | --- | --- |
| `none` | `{ policy = "none" }` | Connect without a stored password. |
| `prompt` | `{ policy = "prompt" }` | Ask for a password for the current process. |
| `local_encrypted` | `{ policy = "local_encrypted", reference = { version = 1, nonce = "...", ciphertext = "..." } }` | Store authenticated ciphertext in `connections.toml`; the key is in `credential.key`. |
| `system` | `{ policy = "system", reference = "<profile UUID>" }` | Use macOS Login Keychain or Linux Secret Service. |

`keyring` may appear in legacy version 3 files and is normalized to `system` on
load. Do not hand-edit encrypted values or copy only `connections.toml` and
expect local-encrypted passwords to work; the key file is required too.

### Catalog Scope

`catalog_scope` contains a `databases` selection. Each selection is either `all`
or `selected`:

```toml
catalog_scope = { databases = { mode = "selected", items = [
  { name = "orders", schemas = { mode = "selected", items = ["public", "audit"] } },
  { name = "reporting", schemas = { mode = "all" } },
] } }
```

The unrestricted form is `catalog_scope = { databases = { mode = "all" } }`.
Selected names must be non-empty and unique. A new PostgreSQL or SQLite profile
selects its database; a PostgreSQL `default_schema` narrows that selection.
MySQL treats each selected database as its own schema and has no separate schema
toggle.

## Workspace File

LazyDB saves global and per-profile console records, tabs, and recent targets
in `workspace.toml`. The current format is version `5`. SQL text lives in
`sql/<UUID>.sql`. MongoDB stores console targets and open/closed state in
`mongodb/workspace.toml` and command text in `mongodb/<UUID>.mongodb.json`.
Closing a console keeps its draft on disk.

### Missing SQL drafts

When a SQL file is missing or contains invalid UTF-8, LazyDB opens the
readable drafts. The footer shows how many drafts are available and missing.
Press `F8` to see the skipped files and the path to
`workspace.recovery-<SHA256>.toml`. The hash identifies the exact original
manifest. Drafts created during recovery remain visible after a restart,
including after you repair the last missing file. Deleting a draft during
recovery keeps it out of the recovered workspace.

**Both manifests share the same SQL files.** Editing an existing draft
changes its saved text in both views. Returning to the original restores
the catalog and metadata only. It cannot undo edits to the shared files or
recover text that was never saved.

Open `F2` and search for **Workspace Recovery**.

- Use `↑` / `↓` to select a draft. `Enter` shows its path and readable text.
  SQL conflict copies appear under their original UUID. Press `c` in the
  preview to create a new, unbound SQL draft. Nothing runs or reconnects.
  For missing text, also check backups or a previous execution in `F7`.
- Restore the missing UTF-8 files under their original names and press `r`
  to retry. LazyDB also retries at startup. The recovery manifest retains
  the names, UUIDs and tab state of unreadable drafts under `[[skipped]]`.
- Press `e` to export. The destination defaults to your home folder.
  To choose a different folder, press `Ctrl-u` to clear the field and enter
  an existing writable path. LazyDB creates a new `lazydb-drafts-*` directory containing readable drafts as plain text and
  an `index.toml` mapping their new filenames to names, original UUIDs and
  sources. Treat the export as sensitive. Export works during partial
  recovery and includes in-memory edits.
- After repairing all files, press `m` to preview the merged workspace or
  `o` to preview returning to the original. Review additions, deletions,
  renames, tab state and target changes. Returning hides recovery-only
  drafts. Merging keeps distinct UUIDs even when names match and creates
  unbound copies for competing SQL text under one UUID.
- Press `Esc` to continue recovery, or `Enter` on a preview to confirm it.
  LazyDB checks for intervening changes under the lock, backs up both
  manifests in `conflicts/`, syncs new copies, then atomically publishes
  the primary manifest. A generation comment prevents a retained recovery
  file from being selected again when metadata is identical. Original
  recovery materials remain on disk. A stale preview requires a new review.

### Memory-only drafts

If a manifest is unreadable, newer than supported, contains unsafe paths,
or unexpectedly disappears, the affected workspace switches to **MEMORY
ONLY**. SQL and MongoDB drafts are independent. A failed shared lock
disables both. LazyDB leaves affected drafts untouched and skips cleanup.
A missing primary next to existing drafts or recovery files is treated
as damage. A new workspace starts normally in an empty directory.

The footer identifies the affected drafts. This changes draft persistence
only. Database permissions and query execution still follow your connection.
Use **Workspace Recovery** to retry or export. Closing an affected tab or
quitting offers `Enter` / `Esc` to stay, `e` to export before continuing, and
`d` to continue without saving the affected drafts. An export failure keeps
the editor content available. A failed quit save also offers `e` to export.

### Concurrent windows

Multiple windows can share the same workspace. Each save briefly locks it and
merges changes by console UUID. Edits to separate drafts survive in either save
order. When two windows edit the same draft, the later save keeps its text in
the console and writes the previous disk version to a recovery file. Deleting
a draft that another window has edited also saves the other window's text.

The Workspace notification gives the recovery file's path. Recovery files
are plain text in `conflicts/` beside `workspace.toml`, with names of the form
`<UUID>-<SHA256>.sql` or `<UUID>-<SHA256>.mongodb.json`. Open the file in a
text editor or preview a verified SQL copy in **Workspace Recovery**. The
files remain available after a restart. A stale window must reload recovery
before saving. Delayed deletions check the latest references under lock.

## Installation Updates

`lazydb update --check` checks the configured channel without changing the
installation. `lazydb update` applies a newer release only when the executable
is a native Pages installation; it verifies the channel manifest and archive
checksum before switching the active version. `--channel stable` and
`--channel beta` select the channel for that operation. Without the flag,
LazyDB uses the channel recorded by the native installer, falling back to
stable.

Installations owned by Homebrew, Debian, RPM, Arch, or Cargo are not
replaced by LazyDB. The command reports the corresponding manager action:
`brew upgrade yelog/tap/lazydb`, `sudo apt install --only-upgrade ./lazydb_VERSION_ARCH.deb`,
`sudo dnf upgrade ./lazydb_VERSION_ARCH.rpm`,
`sudo pacman -U ./lazydb_VERSION_ARCH.pkg.tar.zst`, or `cargo install lazydb`.
Use the owning manager for the actual update. These Linux packages are direct
Release assets, not configured distribution repositories. npm-managed files are
detected and protected from overwrite, but official npm distribution is
currently unavailable; use the Pages installer or Homebrew instead.

M0 loads connection profiles from the platform configuration directory:

- macOS/Linux: `$HOME/lazydb/connections.toml` by default, or
  `$LAZYDB_CONFIG_HOME/connections.toml` when the environment variable is set
- Windows: `%APPDATA%\\lazydb\\connections.toml`

Use `lazydb --config /path/to/connections.toml` to override the profile file for
the current run. This option will point to a broader app configuration in a later
migration; M0 treats it as the connection-profile file.

## Prune old native releases

`lazydb update --prune` previews eligible old releases and makes no filesystem
changes. Review the JSON report with `--json`; only pass `--yes` to explicitly
apply deletion. The command only operates on a native installation whose
`install.json` and `current` activation agree. It keeps the active release and
the previous version recorded in the release ownership chain. Legacy releases
without an ownership marker, releases with changed files or links, unknown
contents, and releases that may be used by another process are skipped. On
platforms where a complete process-use check is unavailable, the release is
kept. Homebrew, Cargo, and other package-manager installations are never pruned.

```sh
lazydb update --prune --json
lazydb update --prune --yes --json
```

Pruning verifies each managed release's ownership marker and file hashes.
It is not run automatically after an update. Preview and apply share the
installer's `.install.lock`; if that lock is busy or has an unknown owner, the
command fails closed. Do not delete user data or hand-created release files to
make an old installation appear eligible.

## Icon Mode

`--icons` selects the icon set for the current process:

```text
lazydb --icons nerd-font   # default; branded database and object glyphs
lazydb --icons unicode     # standard Unicode fallback
lazydb --icons ascii       # maximum compatibility
```

Nerd Fonts 3.x or a compatible Symbols Nerd Font fallback is recommended for
the branded PostgreSQL, MySQL, and SQLite glyphs. LazyDB does not detect or
install fonts, and the option is not stored in `connections.toml`. When using
SSH, glyph rendering depends on the font configured by the local terminal.

## Project-Scoped Connections

Saved profiles are stored in the user-level `connections.toml`. Profile file
version 6 stores connection groups and access metadata (version 5 profiles
migrate automatically). A profile is either global or
project-scoped with a list of canonical project roots; old profile versions
migrate to global. New saved profiles created from a project default to that
project. Project association controls Explorer organization, not database
authorization.

LazyDB identifies the current project from the nearest Git root above the
startup directory. A `.git` directory or file is accepted. Outside Git, the
canonical startup directory is used. `--config` still overrides the complete
profile file, including access metadata.

The Explorer shows current-project, global, and session connections directly.
Other project-scoped connections are under a collapsed `OTHERS` group and keep
all normal connection and catalog actions. Select a saved connection and press
`s` to open Connection access. Removing the last association leaves the
connection project-scoped and unassigned under `OTHERS`.

## Startup Selection

If the profile file is empty, LazyDB opens a new Profile Manager form instead of
creating an implicit connection. The Explorer contains a `No profiles` row
(`EmptyProfiles`) whose primary action starts that form. There is no profile-list
popup. `--profile NAME` selects a saved profile by name at startup. `--url URL`
creates an ad-hoc session profile for the current process and takes precedence
over `--profile`; it is never persisted.

`Space c` focuses the connection Explorer while LazyDB is running. The Explorer keeps roots by
profile UUID. Temporary roots are marked `SESSION`; saved roots have no
provenance label. Connection status is shown with a compact marker, with text
retained for connecting, syncing, and failed states. Refresh, expand, retry, and relation
actions target the selected UUID. `Test Connection` does not save metadata or
change the active connection; it probes and discovers databases/schemas for the
draft's scope picker. `Save` persists the profile and activates the new pool.

## Ad-hoc Connections

`--url` accepts:

```text
sqlite::memory:
sqlite:///absolute/path/database.db
postgresql://user@host:5432/database?sslmode=require
jdbc:postgresql://host:5432/database?currentSchema=tools
mysql://user@host:3306/database?sslMode=REQUIRED
jdbc:mysql://host:3306/database?useSSL=true
sqlserver://<username>:<password>@<host>:1433/<database>?encrypt=true&trustServerCertificate=false
mssql://<username>:<password>@<host>:1433/<database>?encrypt=true&trustServerCertificate=true
jdbc:sqlserver://<host>:1433;databaseName=<database>;user=<username>;password=<password>;encrypt=true;trustServerCertificate=false
```

SQL Server URLs use SQL username/password authentication and an explicit TCP
port. The `sqlserver://` and `mssql://` forms accept `schema` or
`currentSchema`, `encrypt`, `trustServerCertificate`, and `readOnly` query
parameters. JDBC uses the corresponding semicolon properties. Windows
Integrated Authentication, Kerberos, Entra authentication, Named Instance or
SQL Browser properties are not supported yet. The examples use placeholders;
do not put real passwords in command-line arguments.

Supply a session password through `LAZYDB_PASSWORD`. It is read at startup only,
bound to the selected profile, and is not reused for a different profile. Avoid
URL passwords because process arguments can be inspected by other local users.

The Profile Manager also accepts these forms in its URL field. Changing the URL
atomically fills the driver, host, port, user, database, default schema, SSL, and
read-only settings. Changing those settings regenerates a password-free URL.
Passwords parsed from URLs are moved into the secret-backed Password field and
are never retained in the displayed URL.

## Password Storage

New PostgreSQL and MySQL connections save entered passwords by default using
`LOCAL ENCRYPTED`. The password is authenticated-encrypted in
`connections.toml`; the separate device-local `credential.key` file contains
the encryption key. This default works in desktop and headless Linux sessions,
but copying only `connections.toml` does not copy the password. The local mode
protects against accidental disclosure, not a process running as the same OS
user with access to the complete LazyDB configuration directory.

When supported by the current session, the Profile Manager also offers
`MACOS LOGIN KEYCHAIN` or `SECRET SERVICE`. A locked provider remains visible as
`LOCKED`; a missing provider or session bus is not shown for new connections. If
writing a selected System provider fails, LazyDB falls back to Local Encrypted
storage and reports the actual storage mode. It does not keep a hidden local copy
for a successfully stored System credential.

## Persisted Profile Shape

Profiles are versioned TOML. Local encrypted profiles contain authenticated
ciphertext rather than a plaintext password:

```toml
version = 6

[[profiles]]
id = "1c73c7c0-f944-4adc-a73a-1265fe1260a9"
name = "local-app"
kind = "postgres"
url_format = "postgre-sql"
host = "127.0.0.1"
port = 5432
user = "app_user"
database = "app"
default_schema = "public"
ssl_mode = "require"
credential_policy = { policy = "local_encrypted", reference = { version = 1, nonce = "...", ciphertext = "..." } }
read_only = false
environment = "development"
catalog_scope = { databases = { mode = "selected", items = [{ name = "app", schemas = { mode = "selected", items = ["public"] } }] } }
```

Credential storage is explicit: `none` permits a passwordless connection,
`prompt` requires a current-process password, `local_encrypted` stores an
authenticated ciphertext in this file, and `system` references the native
credential service using the profile UUID as account. Local encryption uses a
random device-local key stored separately as `credential.key`. New PostgreSQL
and MySQL connections default to `LOCAL ENCRYPTED`, so saved passwords survive
restart on desktop and headless systems. `SYSTEM` is offered only when macOS
Login Keychain or Linux Secret Service is detected; a locked provider is shown
as `LOCKED`. If a System write fails, LazyDB saves using Local Encrypted storage
and reports the actual fallback. Copying only this file does not copy the local
encryption key.

The current profile serializer stores scope under `catalog_scope`, with
`databases` and `schemas` represented as `All` or `Selected` lists. PostgreSQL
and SQLite expose database then schema rows. MySQL treats each selected database
as its own schema and shows one read-only schema alias beneath it; the alias
cannot be toggled separately. If discovery is stale or unavailable, saved
selections remain visible with a warning.

PostgreSQL's optional `default_schema` is also the default derived visibility
scope. If it is non-empty and Visible Objects has not been customized, Explorer
loads only that database/schema. Clearing it allows all schemas in the selected
database. Explicit Visible Objects selections are preserved and must include the
configured default schema. MySQL has no separate default-schema field; SQLite
uses `main` by default.

TLS mode maps to native driver modes. For SQL Server, `disable` requests
plaintext, `require` enables encryption while trusting the server certificate,
and `verify-ca`/`verify-full` enable encryption with certificate verification.
`prefer` is the default and fails closed as verified TLS in the native TDS
adapter. `verify-full`/`verify-identity` is recommended for remote production
connections. SQL Server cancellation closes the active session. If LazyDB
cannot verify the rollback, it reports an unknown outcome.

## Environment and execution safety

The SQL editor and data views show the bound target, environment
(`DEV`, `STG`, `PROD`) and access (`RO` or `RW`). Selecting another
connection in Explorer leaves the running tab's target unchanged. Connection
summaries in the CLI include the environment and read-only setting.

Switching a profile to Production in the connection form selects read-only.
Explicitly turn it off to allow writes. Opening a saved profile preserves
its original choice. Pasting a new URL cannot silently remove read-only
protection from a production profile. Set the environment explicitly in
the form. LazyDB does not infer it from the connection name.

A normal single read keeps its usual behavior. Full-buffer execution,
batches and the configured confirmation policy still apply. The TUI reports
the highest risk in the batch and identifies the relevant statements.
Production requires a one-time target check for the following cases.

- An `UPDATE` or `DELETE` has no outer `WHERE` or an obviously true condition
  such as `1=1`. A filter inside a subquery does not protect the outer write.
- A destructive schema change can remove data, for example `DROP`,
  `TRUNCATE` or dropping a column.
- LazyDB cannot determine the effect of the SQL.

A filter can still match many rows. LazyDB does not issue extra queries
to predict the affected row count. Manual transactions keep these checks.
The dialog cannot override read-only restrictions, driver capabilities
or the independent CLI and MCP write policies. See
[Execution Confirmation](keybindings.md#execution-confirmation).

## Read-only

`--read-only` overrides an ad-hoc profile for the current run.

- SQLite uses read-only database open flags.
- PostgreSQL configures `default_transaction_read_only=on`.
- MySQL configures each pooled session as transaction read-only.
- TiDB validates the entire user SQL batch with the client read-only classifier;
  writes and unclassified statements are rejected before execution. TiDB's
  compatibility transaction flag is not treated as read-only enforcement. Use
  database grants as the authorization boundary; see [TiDB](tidb.md).
- SQL Server configures the session as read-only where supported by the driver.
- OpenSearch rejects writes, unknown/stateful REST APIs, and unsafe paths before
  HTTP dispatch. Server grants remain authoritative; see [OpenSearch](opensearch.md).

For PostgreSQL and MySQL, use a database role with read-only grants as the actual
security boundary. Session settings can be changed by sufficiently privileged
SQL.

## Coding Agents

LazyDB's coding-agent interfaces expose current-project and global profiles, but
hide profiles assigned only to other projects. See
[`coding-agent-access.md`](coding-agent-access.md) for JSON CLI, stdio MCP,
Codex, OpenCode, and Claude Code configuration. The MCP server defaults to
`--write-policy deny`; client-side MCP approval settings are an additional layer
and cannot relax LazyDB profile or database permissions. For writable
development or staging sessions, use `--write-policy non-production` and retain
per-call client approval. Restart the MCP client after changing the command.

## Update Checks

LazyDB checks for releases asynchronously after the first frame when startup
checking is enabled. Successful checks are cached for 24 hours by default; failed
checks are not cached.

```toml
[updates]
check_on_startup = true
check_interval_hours = 24
```

Press `F9` or click the version/update badge in the header to open the Update Center.
Only confirmed native installations can be updated directly. Package-manager and
source installations are never overwritten and instead show their upgrade guidance.
After a native update is installed, the current process continues running normally;
the UI distinguishes `Running` from `Installed` until the user chooses `Restart now`.
