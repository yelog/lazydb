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
cargo test --test relation_tabs byte_limited_read_only_preview
cargo test --test lsp_service --test redis_browser_tabs
cargo test --lib -- single_cell_history sql_snapshot_reuses base_index_is_reused
```

Use the ignored workload to time the render loop in release mode.

```bash
cargo test --release --test performance_regression performance_baseline -- --ignored --nocapture --test-threads=1
```

Record the commit, toolchain, OS, CPU, and build profile beside any result.
Normal CI checks page boundaries, snapshot equality, cache reuse, invalidation
and edit history. Compare elapsed time separately under controlled conditions.

## Memory and rendering

- A cell edit moves the previous value into its undo entry. Row insertions and
  deletions retain the affected rows or state changes. Local undo retains all
  edits until the existing history reset points. Large edited values and
  transaction snapshots still have their own memory cost.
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
