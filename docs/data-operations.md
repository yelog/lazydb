# Backups, Restores, and Database Copies

LazyDB backs up entire databases by default. PostgreSQL, MySQL and MariaDB
also support selected tables. PostgreSQL can back up selected schemas.
Restore creates a **new** target. Same-engine copy always copies the entire
database. The TUI, `lazydb data` CLI and MCP share preflight, verification
and task history.

These operations read the database independently of the data grid and its
preview limits. CSV import/export, cross-engine conversion,
incremental backups, and continuous synchronization are separate, future
workflows.

## Supported Engines

| Engine | Backup | Restore | Requirements |
| --- | --- | --- | --- |
| PostgreSQL | Custom-format `pg_dump` archive | `pg_restore` into a new database | Compatible `pg_dump` and `pg_restore` on PATH or explicit tool paths |
| MySQL | Native SQL dump | Native `mysql` client into a new database | Compatible `mysqldump` and `mysql` |
| MariaDB | Native SQL dump | Native `mariadb` client into a new database | Compatible `mariadb-dump` and `mariadb` |
| SQLite | Online `VACUUM INTO` snapshot | Snapshot into a new file | Existing SQLx/SQLite runtime; no external client |

PostgreSQL clients must be version 12 or newer. The dump and restore tools use
the same major version, and a restore target must not be older than the dump
producer. MySQL clients require 8.0 or newer; MariaDB clients require 10.5 or
newer. This first release requires matching MySQL/MariaDB major/minor series
and rejects downgrade restores.

Capabilities use the actual driver identity. CockroachDB and TiDB do not
inherit PostgreSQL or MySQL backup support.

PostgreSQL restores use portable ownership/privilege options and report that
choice in the plan. Roles and other cluster-global objects are outside this
database-scoped workflow. MySQL/MariaDB consistency depends on storage engines
and concurrent DDL; inspect the plan's warnings. SQLite snapshots use
`VACUUM INTO`, which can change implicit ROWIDs for tables without an explicit
`INTEGER PRIMARY KEY`.

MySQL/MariaDB restore validates native dump headers, completion markers, and
database-routing restrictions. Dumps containing references to other databases,
dynamic SQL, administrative/file commands, or unsupported SQL modes require
manual migration. This validation does not make untrusted SQL safe to execute.

Managed SSH forwarding is reused by native clients where its TLS semantics can
be preserved. PostgreSQL keeps the logical server name separately from the
forwarded address. Native MySQL/MariaDB certificate-verifying modes, and MariaDB
require-TLS mode, are currently rejected because their client trust settings
cannot be reproduced from the saved profile. Preflight explains the unsupported
combination instead of weakening the profile's TLS policy.

## Choose a backup scope

A full backup requires visibility of the entire database. A PostgreSQL
profile restricted to specific schemas can back up those schemas or individual
tables in them. Use one or more **exact** names. Empty lists, duplicates,
missing objects, mixed scopes and objects outside the profile's catalog scope
are rejected. Names such as `orders*` never expand to multiple tables.
Review the selection before execution. Changes to the resolved object list
or detected dependencies require a new plan.

- **PostgreSQL** requires schema-qualified table names. A schema selection
  includes supported objects in the named schemas. Each schema must have
  catalog entries such as tables, views, routines, sequences or types.
  Partial backups exclude large objects. Partitioned, inherited and foreign
  tables and extension members require a full backup. The final inventory
  check and `pg_dump` share a PostgreSQL snapshot.
- **MySQL and MariaDB** accept base table names in the selected database.
  Table dumps request their triggers and exclude database-wide routines
  and events. Avoid concurrent DDL while backing up.
- **SQLite** supports only a full snapshot of the main database.

A partial backup can depend on objects outside its scope. For example,
`orders` may have a foreign key to `customers`, or a PostgreSQL table may
need a non-default schema. LazyDB reports detected dependencies and leaves
the selection unchanged. A backup with known external dependencies can be
saved, but LazyDB blocks automatic restore into an empty database. Include
the missing objects in a fresh backup, select the containing schemas or use
the native client with a prepared target. Catalog checks can miss references
in trigger bodies, functions and dynamic SQL. Test the restore before relying
on a backup.

## TUI

Use `F2` to find:

- **Backup Database**
- **Restore Database**
- **Copy Database**
- **Data Tasks**

Select the intended connection/database before opening the form. Source and
destination bindings are captured explicitly; changing the active SQL console
does not redirect a running operation.

For **Backup Database**, leave **Backup scope** set to `database` for a
full backup. Press `Ctrl+U` in that field to replace it with
`tables: public.users, public.orders`, `schemas: sales, billing` or, for
MySQL/MariaDB, `tables: users, orders`. Rerun preserves this selection.

Enter the archive path and, for restore/copy, the new destination database or
SQLite file. Review the resolved plan, native tools, steps, and warnings before
execution. Existing destination databases/files and existing backup output
files are never overwritten.

Tasks run while the LazyDB process is open. `Esc` hides the task window
and leaves active tasks running. Click **TASKS** in the footer or open
**Data Tasks** from `F2` to check progress. To stop a task started here,
select it and press `c` once. Wait for the final outcome after requesting
cancellation. Rerun opens a fresh draft. Choose a new
archive path or destination where the previous task already created one.
An ordinary quit request opens Data Tasks while work is active. Wait for it
to finish, or explicitly cancel the task and wait for cancellation before
quitting again. Shutdown cleanup requests cancellation; tasks do not detach
into a daemon. Abrupt process termination is recorded as interrupted when
history is next loaded.

## CLI

Data commands use saved connections, resolved by name or UUID with the same
project visibility rules as the other headless interfaces. `--profile` is also
accepted as the default connection for backup and restore.

Commands preview by default. Add `--execute` to perform the reviewed operation.

```sh
lazydb data backup \
  --connection development \
  --output ./application.dump

lazydb data backup \
  --connection development \
  --output ./application.dump \
  --execute

lazydb data restore \
  --connection development \
  --database application_restored \
  --input ./application.dump \
  --execute
```

Repeat `--table` or `--schema` to select multiple objects. These options
are mutually exclusive. Use double quotes around individual identifiers
containing dots, commas or spaces, e.g. `--table 'public."Order.Items"'`.

```sh
lazydb data backup --connection postgres-dev \
  --table public.users --table public.orders --output ./orders.dump

lazydb data backup --connection postgres-dev \
  --schema sales --schema billing --output ./sales.dump

lazydb data backup --connection mysql-dev \
  --table users --table orders --output ./orders.sql
```

For SQLite, `--database` on restore is the new file path.

A complete copy keeps its intermediate native archive:

```sh
lazydb data copy \
  --source staging \
  --source-database application \
  --destination development \
  --destination-database application_copy \
  --output ./application-copy.dump \
  --execute
```

To review and execute exactly the same saved plan:

```sh
lazydb data backup \
  --connection development \
  --output ./application.dump \
  --save-plan ./backup-plan.json

lazydb data run ./backup-plan.json --execute
```

Plans bind the operation, connection configuration, resolved paths, native
tools, and input archive checksum where applicable. Execution rechecks those
bindings. Changed connections, archives, or tool versions require a fresh
plan. Regenerate restore plans saved by versions that predate scope
review. An executed plan ID cannot be reused.

Use `--dump-tool /path/to/pg_dump` and
`--restore-tool /path/to/pg_restore` to select native clients explicitly.
For MySQL/MariaDB the restore tool is their SQL client.

History and rerun:

```sh
lazydb data jobs --limit 20
lazydb data show TASK_UUID
lazydb data rerun TASK_UUID --output ./another-backup.dump --execute
lazydb data rerun RESTORE_TASK_UUID \
  --destination-database another_restored_database \
  --execute
```

`--json` returns a versioned envelope with `ok`, `command`, `data`, and `error`.
Progress stays out of JSON stdout. Execution exits with `0` on success,
`1` on failure, and `130` for a cancelled task.

Destination writes default to `--write-policy non-production`. Production
targets require `--write-policy all`. A read-only profile or global
`--read-only` always blocks destination writes. Backup and copy can read a
read-only source; copy requires a writable destination profile.

## Artifacts and Verification

The archive retains its database-native format and can be used without
LazyDB. Completed backups also have a `<archive>.lazydb.json` sidecar with
engine/tool information, scope, size, SHA-256, warnings, and verification
results. Credentials are not stored in task records, plans, or sidecars.

Keep the sidecar with the archive. Version 1 sidecars describe full backups,
including older backups with no explicit scope field. Version 2 sidecars
record the partial `scope`, resolved `selection.tables`, other catalog objects
and `selection.external_dependencies`. Older LazyDB versions reject version 2.
The checksum covers the archive. Treat the sidecar as trusted input too.
Archives without a sidecar have unknown scope. Their native format and
routing checks still apply, but the dependency information is unavailable.

Native output is staged and published without replacing an existing file.
Cancellation or failure never promotes an incomplete archive to a successful
backup. The sidecar and task's verified backup outcome are persisted before
copy begins restoring. If the restore fails, the completed archive, checksum,
and backup verification remain available in task history. Sidecar publication
failure stops the operation before destination writes and reports the retained
archive for inspection.

Verification results name what actually ran. Archive readability, checksum
verification, successful restore execution, and SQLite integrity checks are
distinct from source/target data-parity verification. LazyDB does not claim a
full recovery rehearsal or exact data parity merely because a dump command
completed.

Restores validate available sidecar checksums before creating the destination.
A native archive without a LazyDB sidecar can still be used when its format
passes the provider's checks.

Restore pins the validated input in a private temporary copy before creating
the target. Allow temporary disk space for another copy of the archive as well
as the new database.

Restoring a native archive executes its database definitions and statements.
Only restore archives whose source you trust, using the intended destination
connection and database permissions.

## Task Lifecycle

Tasks record preflight, execution, verification, success, warnings, failure,
cancellation, or interruption. Progress shows actual stages and observed
amounts; an unknown total is not presented as a percentage.

Task records live in `data-jobs` beside the connection configuration. Each
process holds a task lock while running, so another process listing history
does not incorrectly mark a live task interrupted. Destination and artifact
locks prevent conflicting LazyDB tasks within that store.

Plan and task-record JSON files are limited to 4 MiB; backup sidecars are
limited to 1 MiB. Metadata readers require regular files and enforce the
limit on actual bytes read.

On failure or cancellation, the new destination may be partially populated.
The task reports this uncertainty and retains the target for inspection.
LazyDB does not automatically delete it or promise rollback across a complete
restore. Retry uses a new reviewed plan and a new target when necessary;
generic resume from an arbitrary committed batch is not supported.

## MCP

By default, the MCP server can review a plan with `plan_data_operation` and
inspect task history with `list_data_tasks` and `get_data_task`. Enable each
execution tool separately in the server's launch arguments. `get_context`
reports the absolute paths of the enabled directories in `data_operation_dirs`.

| Server option | Execution tool | Files in the configured directory |
| --- | --- | --- |
| `--backup-dir DIR` | `execute_backup` | New backup archive and its sidecar |
| `--restore-dir DIR` | `execute_restore` | Archive to restore into a new database or SQLite file |
| `--copy-dir DIR` | `execute_copy` | New intermediate archive and its sidecar for a same-engine copy |

Each directory must already exist inside the project. Relative paths resolve
from the project root, including the `artifact` path supplied during planning.
Choose archive directories whose contents and permissions you control. Restore
only trusted archives, since native restore executes their database definitions.
This example allows backups in an existing `backups` directory while keeping
database writes disabled.

```sh
lazydb mcp serve --project . --backup-dir backups --write-policy deny
```

Use `list_connections` to find the source connection's UUID. To back up
`orders`, call `plan_data_operation` with that UUID and an unused archive path.

```json
{
  "operation": "backup",
  "source": {"profile_id": "<source UUID>", "database": "orders"},
  "artifact": "backups/orders.dump"
}
```

For a partial backup, check `get_context.backup_capabilities.scopes` on
the selected connection. `execution_enabled` indicates whether the server
enabled backup execution for this engine. The reviewed plan determines
whether the chosen archive path is authorized.

For example, to back up two PostgreSQL tables, call `plan_data_operation`
with the following arguments.

```json
{
  "operation": "backup",
  "source": {"profile_id": "<source UUID>", "database": "orders"},
  "scope": {
    "kind": "tables",
    "tables": [
      {"schema": "public", "name": "customers"},
      {"schema": "public", "name": "orders"}
    ]
  },
  "artifact": "backups/order-tables.dump"
}
```

For PostgreSQL schemas, use `"scope": {"kind":"schemas","schemas":["sales","billing"]}`.
For MySQL/MariaDB, use `"scope": {"kind":"tables","tables":[{"name":"orders"}]}`.
Use plain identifier strings in JSON. Omit `scope` for a full database.
Copy and restore do not accept partial scope requests. Restore reports the
input scope in `plan.native.archive_scope` when metadata is available.

Review the resolved source, archive, `plan.native.selection` and warnings.
When the response has `execution_available: true`, pass `plan.id` to
`execute_backup` as `{"plan_id": "..."}` in the same MCP session.

For a development or staging destination, this example enables restore from
an existing `incoming` directory and copy through an existing `copies`
directory.

```sh
lazydb mcp serve --project . --write-policy non-production \
  --restore-dir incoming --copy-dir copies
```

Plan a restore with an archive such as `incoming/orders.dump`, or a copy
with a source database and an unused path such as `copies/orders.dump`.
Review the new destination in each case. Pass both `plan.id` and the exact
`plan.spec.destination` object to `execute_restore` or `execute_copy`.

```json
{
  "plan_id": "<plan.id>",
  "destination": {"profile_id": "<destination UUID>", "database": "orders_restored"}
}
```

For SQLite, use the absolute destination file path returned in the plan.
SQLite source and destination files must stay within the project. Restore
and copy also require a writable destination profile and a `--write-policy`
that permits writes to its environment. Backup can use a read-only source.
All operations use connections visible to the project and server-selected
native tools. Starting the server with the global `--read-only` flag forces
its database write policy to `deny`. Planning, execution, and task history
use the current saved connection profiles. If a profile changes after review,
create a fresh plan before executing.

Each execution tool returns a `task_id` after the initial task record is
saved. Pass it to `get_data_task` as `{"id": "<task_id>"}` and check the final
status and verification results. If the client loses the startup response,
use the reviewed plan ID to look up the task. A completed backup's
`outcome` includes the archive path, byte count, and SHA-256.
If a restore fails, check the task to see whether the operation left a
partial destination before retrying with a fresh plan. Keep the MCP server
running until the task finishes. Each session retains its latest 32 pending
executable plans. Review a fresh plan if the server restarts or the plan has
been evicted. For client configuration, see
[coding agent database access](coding-agent-access.md#native-data-operations).
