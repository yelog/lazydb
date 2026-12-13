# Performance Baseline

This document records repeatable local workloads for architecture and rendering
changes. It is not a benchmark threshold: elapsed time varies by operating
system, terminal backend, Rust version, and build profile.

## Fixed Workloads

- Editor document: over 100 KB of deterministic SQL spread over 4,000 lines.
- Result grid: 500 rows by 20 text columns.
- Terminal backend: Ratatui `TestBackend`, 160 columns by 48 rows, ASCII icons.
- Full render loop: 20 complete application renders in one process.

The fixture contains no real database data and does not require a database
server, credentials, filesystem state, or network access.

## Commands

Run the deterministic tests for rendering, persistence, paging and completion with the following commands.

```bash
cargo test --test performance_regression --test explorer_performance --test catalog_reducer
cargo test --test sqlite_adapter relation_preview_
cargo test --test relation_tabs -- byte_limited_read_only_preview editable_preview forward_preview
cargo test --test lsp_service --test redis_browser_tabs
cargo test --lib -- single_cell_history sql_snapshot_reuses base_index_is_reused review_snapshot_tracks record_snapshot_borrows
cargo test --lib -- runtime::tui ui::query_plan db::preview_seek query::stream:: streamed_
```

The database CI job also runs the following correctness checks against isolated
PostgreSQL and MySQL instances. Set `LAZYDB_TEST_POSTGRES_URL` and
`LAZYDB_TEST_MYSQL_URL` to disposable databases. The paging tests create and
drop tables. The PostgreSQL test needs a direct password-authenticated connection.

```bash
cargo test --locked --lib -- --ignored --test-threads=1 consecutive_integer_key_pages mcp_reuses_clean_postgres_sessions mysql_plan_matches_adapter_output
```

Use the ignored workloads to time the render loop or compare MCP service
latency with and without pooling. The second command needs the PostgreSQL
fixture described above.

```bash
cargo test --release --test performance_regression performance_baseline -- --ignored --nocapture --test-threads=1
cargo test --locked --lib mcp_postgres_query_latency -- --ignored --nocapture --test-threads=1
```

Record the commit, toolchain, OS, CPU, and build profile beside any result.
Normal CI checks page boundaries, snapshot equality, cache reuse, invalidation
and edit history. Compare elapsed time separately under controlled conditions.

## Memory and rendering

- The grid, editor and transaction snapshot share preview cells. Only edited
  cells need overrides. Undo swaps the prior override back into the row. A
  commit may change the baseline for dirty tracking while retaining the same
  immutable preview. Snapshots still allocate row bookkeeping, and copying a
  row for pasting or retaining many distinct edits can consume memory.
- Transaction confirmation checks row revisions, row state and session state.
  The review fingerprint stays fixed in size as text or binary cells grow.
- SQL and relation record views borrow the selected row. The grid stops
  measuring a column once its maximum automatic width is reached.
- The TUI processes at most 32 queued events per batch. It checks a 2 ms
  budget before fetching the next event. A single slow handler can exceed
  that time. Successful save acknowledgements alone need no redraw.
- Workspace persistence borrows tabs when projecting the saved state. Query
  results stay in the workspace. The save coordinator coalesces revisions,
  flushes before quit and serializes cross-process merges under the workspace lock.
- Unchanged SQL documents share text, line offsets, highlighting and statement
  boundaries by revision and dialect. The rendered viewport still allocates
  display cells and styles.
- Grid widths use tab identity, result and edit revisions, and grid dimensions.
  Redis and Valkey retain one table projection. A changed value or filter
  invalidates that projection and its widths, including same-size changes.

## Query and preview budgets

Interactive SQL queries retain up to 10,000 rows and 16 MiB of serialized cell
data, including manual transactions and paged or filtered results. Ordinary
SQLx execution continues consuming statement completions and affected-row
counts even after retention stops.

While a single read-only statement runs in an automatic SQL console, the active
Data view can show incoming rows on PostgreSQL, SQLite, MySQL, MariaDB and TiDB.
The TUI checks for new rows on its regular tick. It shows at most 128 rows or
the requested page size, whichever is smaller, within an estimated 256 KiB
for row data and metadata. The last-page count and the extra row used to check
whether another page exists are excluded. The final retention budget stays
the same. Cancellation or failure leaves the previous successful result and
its grid selection available.

PostgreSQL, MySQL, MariaDB, TiDB and SQLite relation previews apply the same
byte budget alongside the chosen page size. A short page resumes at the first
unshown row. If a single row exceeds the budget, the grid identifies its
position and Next advances past it. Previous follows the recorded boundaries.
When a remote preview stops reading early, the adapter retires that connection.
Driver buffers, decoding the incoming row, column metadata and edit state all
use memory outside the retention budget.

SQLite can continue a forward scan from its last displayed integer key. This
requires an explicit sort on a single rowid alias in an unfiltered main-schema
table, the same physical connection and unchanged data and schema versions.
The key is bound as a parameter. Other sorts, filters, jumps and last-page
counts retain LIMIT/OFFSET semantics. A connection holds one continuation.

PostgreSQL and MySQL can seek after the last visible key on Next. This
requires an unfiltered table, the full integer primary key ordered in index
column order, and an unchanged preview from the same session and scope.
All ordered columns must use the same direction. The adapter rechecks the
index, projection and source. PostgreSQL compares a bound key tuple. MySQL
uses typed parameters in range conditions that compare each successive key
part after matching the preceding parts. The MySQL index must also have a
uniform sort direction. Edits, jumps, previous-page requests and unsupported
sorts keep offset paging. Separate requests do not share a database snapshot,
so concurrent inserts, deletes and key changes can affect navigation.

For a repeatable comparison, populate a disposable table with 200,000
sequential primary keys. Compare the index scan rows for a 101-row query
ordered by the key with an offset of 180,000 and with a lower bound at the
last displayed key. Record server execution separately from metadata,
transport and UI time. In one isolated 200,000-row test with a three-column
integer key, PostgreSQL 16 and MySQL 8.4 each scanned 180,101 index rows with
the offset and 101 with the key boundary. These counts measure the page
statement only. Other data shapes and execution plans can differ.

## Metadata and completion

PostgreSQL and the MySQL family fetch the requested metadata kinds for the
visible search candidates in batches. Columns, indexes and constraints cost
at most one child metadata query each. Discovery, search and transaction
statements are additional. Verify column membership and object ownership
against isolated server fixtures with the adapter integration tests.

LSP completions share a two-second catalog I/O deadline and a four-load limit
per service. A timed-out request can return partial candidates. Local parsing
and scoring are outside that deadline. One reusable base index is keyed by
the immutable batches supplied by the target cache. Request-specific children
are removed before the index is returned to the cache.

## Interpreting measurements

The full UI fixture measures in-process rendering. Use separate isolated tests
for driver I/O, server latency and memory. Compare allocation counts for
identical operations and inputs. Retained cell bytes, cumulative allocations
and process RSS answer different questions.
