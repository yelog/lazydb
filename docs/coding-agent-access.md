# Coding Agent Database Access

The JSON CLI and the default local stdio MCP server resolve saved connections
from the current canonical Git project. This guide covers those interfaces.
For a single read-only database configured through environment variables,
see the [HTTP MCP server and Docker guide](mcp-http.md).

## Visibility And Selection

Agent-visible connections are:

```text
current-project profiles + global profiles
```

Profiles assigned only to another project are hidden and cannot be selected by
name or UUID. A single current-project profile is selected before a global
profile. If multiple candidates exist, pass `--connection`; LazyDB never uses
storage order as a selection rule.

Global connections are intentionally visible to agents. Visibility does not
override `read_only`, database grants, or the MCP server write policy.

To choose a default for one MCP session, start
`lazydb mcp serve --project . --connection orders-dev`. The server resolves
the name or UUID at startup. Tools that omit `connection` use that profile.
An explicit `connection` overrides it for that request only. Other visible
profiles remain available and each request follows the selected profile's
write restrictions. Without a server default, the usual selection rules apply.
MCP `get_context` reports the selected UUID and a `selection_source` of
`explicit` (request), `server_default` (startup flag), or `automatic` (sole
eligible profile).

## CLI

Connections can be created without starting the TUI. Set the password in the
calling environment rather than placing it in the URL or process arguments:

```bash
lazydb connections add --name orders-dev \
  --url 'postgresql://app@localhost:5432/orders' \
  --scope project --project . \
  --password-env ORDERS_DB_PASSWORD --json
lazydb agent connections --project .
lazydb agent query --project . --connection orders-dev --sql 'SELECT 1'
```

The password is saved using LazyDB's local encrypted credential store. `add`
does not connect to the database; use `lazydb connections test orders-dev` to
check connectivity. Use `--upsert` together with an explicit `--scope` for
repeatable project setup. `--config` overrides the profile file while the
credential key remains in the LazyDB application directory. Restart an already
running MCP or LSP process after changing profiles so it reloads the new file.

```bash
lazydb agent connections --project .
lazydb agent context --project .
lazydb agent schema-search users --project . --connection orders-dev
lazydb agent query --project . --connection orders-dev --sql 'SELECT * FROM users LIMIT 20'
lazydb agent describe users --project . --connection orders-dev
lazydb agent describe public.users --project . --connection orders-dev --ddl
lazydb agent relationships public.users --project . --connection orders-dev
lazydb agent relationships public.teams --project . --connection orders-dev --direction incoming --limit 10
```

Use `schema-search` to find candidates, then `agent describe` or MCP
`describe_object` to inspect one table, view, or materialized view. Use the
exact catalog spelling of `name`, `schema.name`, or `database.schema.name`.
For drivers where the database is the schema, use `database.name`. Double
quote individual names containing dots, as in `public."order.items"`. The
profile's catalog scope applies. Pass the `describe_name` from a relation
search hit to either inspection command. The display label `qualified_path`
can omit repeated names. Ambiguous names return up to five qualified
candidates. PostgreSQL and SQLite look up the exact name independently of
fuzzy search limits. For other drivers, narrow the profile's catalog scope
if a truncated search cannot establish a unique match.

Both interfaces return `target`, `object`, `columns`, `constraints`, `indexes`
and `truncated`. Column types use the driver's native spelling. LazyDB omits
`comment` and `default_expression` where the adapter lacks that metadata.
A JSON `null` means the adapter checked the field and found no value.
When the driver reports primary key membership for a column,
`primary_key_position` gives its one-based position in the key. Constraints
and indexes reflect the metadata the driver provides. Pass `--ddl` or set
`include_ddl` to `true` in MCP to also fetch the adapter's DDL. LazyDB reads
additional metadata pages as needed. A true `truncated` means the response
size limit prevented returning all metadata. If the DDL alone exceeds the
budget, retry without DDL. When present, `ddl_provenance` is
`native_catalog` or `adapter_generated`.

Check `metadata_status` for `columns`, `primary_keys`, `foreign_keys` and
`indexes`. An empty collection confirms absence within the catalog scope
only for a `complete` field. `partial` denotes incomplete metadata, including
a response cut short by the byte limit. `unsupported` means the adapter does
not supply this category. DuckDB, for example, exposes primary key positions
on columns but does not return a full constraint entry.

### Direct foreign keys

Use `agent relationships` or enable the read-only MCP tool
`get_relationships` in the client's allowlist. Both inspect one hop of
declared foreign keys using catalog metadata. They never sample business rows
or infer links from similar column names. An example MCP request is

```json
{"name":"public.orders","connection":"orders-dev","direction":"both","limit":50}
```

Each entry in `relationships` contains the constraint name, a child table
(`from`), a parent table (`to`) and ordered `column_pairs`. For example,
`[["tenant_id","tenant_id"],["customer_id","id"]]` requires both comparisons
in a join. An unresolved mapping has `column_pairs: null`. Self-references
appear once. Two constraints between the same tables remain separate.

Choose `outgoing`, `incoming` or `both` (default). PostgreSQL and SQLite
support both directions. MySQL, MariaDB, TiDB and SQL Server supply outgoing
keys. Check the per-direction `coverage` before interpreting an empty result.
Both endpoints must be within the selected profile's catalog scope. The
request timeout for metadata reads is ten seconds.

The default page contains at most 50 whole keys. Set `--limit` or `limit` to
1–100. When `truncated` is true, pass `next_cursor` as `--cursor` or `cursor`
on the same request. Even an empty page can have a continuation because
SQLite scans at most 128 tables per reverse lookup. A changed target, scope,
direction or relationship revision invalidates the cursor. Restart the
lookup without a cursor in that case. A single constraint too large to fit
the response budget produces an error.

SQL files must be below the explicitly supplied project path:

```bash
lazydb agent execute --project . --connection orders-dev \
  --file db/migrations/001.sql --write-policy non-production
```

Every successful command returns JSON. Diagnostics use stderr. Passwords,
credential references, and encrypted credential payloads are never returned.

## Permission Layers

| Layer | Responsibility |
| --- | --- |
| Database role and grants | Final data and write authority |
| LazyDB profile and MCP `--write-policy` | Database write permissions |
| MCP `--backup-dir`, `--restore-dir`, and `--copy-dir` | Enable each native operation and scope its archive paths |
| Agent MCP permission configuration | Tool visibility and human approval |

MCP annotations and `AGENTS.md` are guidance, not authorization. Use a real
read-only database role for read-only profiles. `--write-policy deny` is the
default; `non-production` permits writable development/staging profiles; `all`
is required before a production write can be attempted.

Approving an MCP tool call only permits OpenCode to send the request. It does
not override the LazyDB process policy. If the MCP command contains
`--write-policy deny`, every `execute_change` and `execute_file` call is
rejected after client approval and before database connection.

### Native data operations

`lazydb mcp setup` leaves backup, restore, and copy execution disabled.
To enable an operation, add its directory option to your client's LazyDB
server command and restart the MCP server. For example, append
`"--backup-dir", "backups"` to the argument list to enable backups in an
existing `backups` directory under the project root. Backup works with
`--write-policy deny`. Check `get_context.backup_capabilities` for the
selected engine. Pass an exact table list or PostgreSQL schema list in
`plan_data_operation.scope` to limit a backup. Omission selects the full
database. Review `plan.native.selection` before calling `execute_backup`.
Restore and copy each require their own directory option, a writable
destination profile and a write policy that permits the target environment.

If your client restricts tool visibility, include `plan_data_operation`,
`get_data_task` and the execution tools you enabled. In a Codex configuration
with an `enabled_tools` list, add those tool names to the list. To request
approval for each execution, add the matching action to your client's
permissions. For example, use the `ask` effect on `lazydb_execute_restore`
in OpenCode, or add `mcp__lazydb__execute_restore` to Claude Code's
`permissions.ask` array. Backup and copy have corresponding actions.
See [the MCP planning and execution workflow](data-operations.md#mcp).

## Codex

Create `.codex/config.toml`:

```toml
[mcp_servers.lazydb]
command = "lazydb"
args = ["mcp", "serve", "--project", ".", "--write-policy", "deny"]
required = true
enabled_tools = ["get_context", "list_connections", "search_schema", "describe_object", "get_relationships", "query"]
```

For a development-only writable session, explicitly use
`--write-policy non-production`, enable write tools, and configure them to
require approval. Never put passwords in this file.

## OpenCode

Create or merge the project `opencode.json` (OpenCode V2 native format):

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "lazydb": {
        "type": "local",
        "command": ["lazydb", "mcp", "serve", "--project", ".", "--write-policy", "deny"],
        "cwd": ".",
        "codemode": false
      }
    }
  },
  "permissions": [
    { "action": "lazydb_get_context", "resource": "*", "effect": "allow" },
    { "action": "lazydb_list_connections", "resource": "*", "effect": "allow" },
    { "action": "lazydb_search_schema", "resource": "*", "effect": "allow" },
    { "action": "lazydb_describe_object", "resource": "*", "effect": "allow" },
    { "action": "lazydb_get_relationships", "resource": "*", "effect": "allow" },
    { "action": "lazydb_query", "resource": "*", "effect": "allow" },
    { "action": "lazydb_execute_change", "resource": "*", "effect": "ask" },
    { "action": "lazydb_execute_file", "resource": "*", "effect": "ask" }
  ]
}
```

OpenCode V1 uses the same MCP server command under `mcp.lazydb`. LazyDB setup
reads both layouts and preserves the existing layout. Use
`--opencode-format v1` or `--opencode-format v2` to select the format for a new
entry; `auto` preserves an existing entry and can detect an explicit
`opencode1`/`opencode2` entrypoint.

Use the diagnostic command before starting OpenCode:

```bash
lazydb mcp doctor --client opencode --opencode-bin opencode2 --probe --json
```

`--probe` starts the configured local OpenCode LazyDB server, verifies MCP
initialization and `tools/list`, and does not execute a database query. It is
currently implemented for OpenCode local servers only; Claude Code and Codex
are statically inspected when selected. If it reports a profile parsing error,
rebuild LazyDB and point the server command at that verified binary. The
installed binary and the profiles file must support the same database drivers.

For an explicitly writable development or staging session, use this variant
instead of the secure read-only example above:

```jsonc
{
  "mcp": {
    "servers": {
      "lazydb": {
      "type": "local",
      "command": [
        "lazydb", "mcp", "serve", "--project", ".",
        "--write-policy", "non-production"
      ],
      "cwd": ".",
      "codemode": false
      }
    }
  },
  "permissions": [
    { "action": "lazydb_execute_change", "resource": "*", "effect": "ask" },
    { "action": "lazydb_execute_file", "resource": "*", "effect": "ask" }
  ]
}
```

Keep both write tools set to `ask`; client approval is an additional
confirmation layer and cannot override a read-only profile, production
restrictions, or database grants. Use `all` for production only as part of an
approved workflow.

OpenCode merges global and project configuration. A project LazyDB MCP does not
remove unrelated global database MCP servers; disable obsolete global servers
if they expose duplicate query tools.

## Claude Code

Create `.mcp.json`:

```json
{
  "mcpServers": {
    "lazydb": {
      "type": "stdio",
      "command": "lazydb",
      "args": ["mcp", "serve", "--project", ".", "--write-policy", "deny"]
    }
  }
}
```

Use `.claude/settings.json` for client-side approval:

```json
{
  "permissions": {
    "allow": ["mcp__lazydb__get_context", "mcp__lazydb__list_connections", "mcp__lazydb__search_schema", "mcp__lazydb__describe_object", "mcp__lazydb__get_relationships", "mcp__lazydb__query"],
    "ask": ["mcp__lazydb__execute_change", "mcp__lazydb__execute_file"]
  }
}
```

For noninteractive automation:

```bash
claude --strict-mcp-config --mcp-config ./.mcp.json -p "Inspect the schema"
```

## Troubleshooting

`get_context` reports the MCP process policy and the selected connection's
effective write capability:

```json
{
  "server_write_policy": "deny",
  "write_capability": {
    "allowed": false,
    "denial_reason": "server_policy",
    "message": "the MCP server write policy is deny; restart it with --write-policy non-production for writable development or staging connections"
  }
}
```

| `denial_reason` | Cause | Correct action |
| --- | --- | --- |
| `server_policy` | MCP started with `deny` | Change to `non-production` for development/staging and restart OpenCode |
| `profile_read_only` | LazyDB profile has `read_only = true` | Keep it read-only or deliberately edit the profile; MCP approval cannot override it |
| `production_policy` | Production profile under `non-production` | Use an approved production workflow and explicitly start with `all` only when required |

`connection_ambiguous` means multiple current-project or global profiles are
visible. Retry with the exact profile name or UUID. `connection_not_found` also
covers a profile assigned only to another project. `credential_failure` means
LazyDB could not resolve a password without interaction; Prompt profiles are
not usable by headless agents.

The MCP process loads profile metadata at startup. Restart the session to
refresh the connection list, discover new profiles or change MCP command
arguments. OpenCode also loads its configuration at startup.

For PostgreSQL `query` calls, MCP rechecks the selected saved profile, project
access, SQL policy and credentials on each request. Eligible direct connections
with explicit identity and password share one pool per service. The pool holds
up to two connections, with a 30-second idle timeout and a 120-second maximum
lifetime. Profile or credential changes replace the pool. Successful sessions
run `DISCARD ALL` before reuse. Failed cleanup retires the connection.
SSH, custom PostgreSQL options, implicit credentials, CLI queries and writes
retain their existing connection paths.

## Automated Setup

The supported setup entry point is:

```bash
lazydb mcp setup
```

The Unix and Windows installers offer the same optional MCP onboarding. On a
first interactive installation, answer `y` to enter the setup wizard. The
wizard lets you choose a user-level or project-level configuration and shows
the exact file before writing it. Answer `n` or use `--mcp-setup skip` to defer
the setup; retry later with `lazydb mcp setup` or select a project explicitly:

```sh
curl -fsSL https://lazydb.yelog.org/install.sh | sh -s -- --mcp-setup ask
curl -fsSL https://lazydb.yelog.org/install.sh | sh -s -- --mcp-setup skip
lazydb mcp setup --project "/path/to/project"
```

Upgrades and non-interactive installs do not block waiting for MCP input. A
non-interactive install prints the same manual retry command instead.

It discovers existing Claude Code, Codex and OpenCode configuration and lets you
choose where to register LazyDB. Existing LazyDB entries are recommended first,
followed by existing user configuration. `--scope user` makes the server available
across projects; `--scope project` selects project configuration. Claude Code also
supports `--scope local` (private to the current project, stored in `.claude.json`).
Scripts that omit `--scope` retain the project default. All generated entries use
`--write-policy deny`. Use `--dry-run` to preview changes and `lazydb mcp doctor`
to inspect configuration without connecting to a database.

Installers and Homebrew print this command after installation but do not modify
agent configuration automatically. This keeps package installation safe for
unattended environments and leaves the project choice to the user.

The project directory defaults to the current directory; use `--project` to select
another directory. A project-scoped client configuration does not hide LazyDB
global profiles; the same profile visibility and selection rules above still
apply.

Setup preserves JSONC/TOML comments and unrelated fields when adding a server.
Plans distinguish `create`, `add`, `unchanged`, `conflict`, and `invalid`. Running
setup again leaves matching entries untouched, including custom options. A
different existing LazyDB entry is never overwritten by `--yes`; review it
manually. Disabled entries remain disabled and are reported as such.

Discovery includes OpenCode's XDG user directory, `OPENCODE_CONFIG`, project and
`.opencode` files, and `OPENCODE_CONFIG_DIR`; Codex's `CODEX_HOME` (default
`~/.codex`) and repository config layers; and Claude Code's user/local
`~/.claude.json` plus project `.mcp.json`. A custom `CLAUDE_CONFIG_DIR` uses its
`.claude.json`. Multiple existing targets in an explicitly selected scope require
`--client-config <path>` (one client only). This option is also available to doctor.
An explicit path does not cause a client to load that file automatically.

User registration does not pin the project used during setup: `--project .` is
resolved when the MCP process starts. OpenCode uses workspace-relative `cwd`;
Codex uses the server's launch directory. Generated Claude Code entries omit
`--project` so LazyDB can use the client's `CLAUDE_PROJECT_DIR`, falling back to
the working directory on older clients. Explicit `--project` takes precedence. LazyDB
`--config` paths supplied to setup are resolved to absolute paths. Codex project
configuration requires project trust; generated Codex entries are optional and
do not make Codex startup fail if LazyDB cannot initialize.

Useful non-interactive forms are:

```bash
lazydb mcp setup --client claude-code --client codex --project . --dry-run --json
lazydb mcp setup --client opencode --project . --yes --json
lazydb mcp setup --client opencode --scope user --dry-run --json
lazydb mcp setup --client codex --scope user --yes
lazydb mcp setup --client claude-code --scope local --project . --yes
lazydb mcp setup --client opencode --scope user --client-config ~/.config/opencode/opencode.jsonc --yes
lazydb mcp doctor --project . --json
```

`doctor --probe` adds an OpenCode local-process protocol probe to the static
diagnosis. A successful probe confirms process startup, MCP initialization, and
the advertised tool count, but still does not perform database I/O. Static
diagnosis does not verify client trust, remote/managed settings, or CLI
overrides. Doctor lists discovered LazyDB sources in file precedence order and
reports duplicate definitions and disabled entries.
Runtime CLI overrides, inline OpenCode configuration, remote/managed settings and
client-specific trust decisions are not fully resolved by static inspection.
