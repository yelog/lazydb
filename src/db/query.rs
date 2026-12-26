use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

mod stream;
pub(crate) use stream::{QueryOptions, QueryStream};

use super::{
    RelationPreview,
    catalog::CatalogId,
    mutation::{MetadataFingerprint, RowVersion},
    value::CellValue,
};
use crate::model::pagination::{PageRequest, ResultPagination};

pub const RELATION_PREVIEW_LIMIT: usize = 500;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColumnMeta {
    pub name: String,
    pub type_name: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ResultSet {
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<CellValue>>,
    pub affected_rows: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BigQueryJobStats {
    pub job_id: String,
    pub project: String,
    pub location: Option<String>,
    pub total_bytes_processed: Option<u64>,
    pub total_bytes_billed: Option<u64>,
    pub slot_millis: Option<u64>,
    pub cache_hit: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QueryStats {
    pub execution: Duration,
    pub fetch: Duration,
    pub row_count: usize,
    pub fetched_row_count: usize,
    pub truncated: bool,
    /// The server completed the request but reported failures within its response.
    pub response_error: Option<String>,
    pub bigquery: Option<Box<BigQueryJobStats>>,
    /// Only present on a completed, updatable interactive result. Kept out of
    /// the serializable ResultSet and never published in streaming previews.
    pub edit: Option<Box<QueryEditMetadata>>,
    /// Driver evidence from this successful read. Never included in row data or history.
    pub export_origin: Option<Box<ExportOrigin>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportOrigin {
    Postgres {
        oid: u32,
        session: [u8; 32],
    },
    Sqlite {
        schema_version: i64,
        main_only: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryEditMetadata {
    pub tables: Vec<QueryEditTable>,
    /// In result order. An expression or an unidentifiable row has no binding.
    pub columns: Vec<Option<QueryEditColumn>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryEditTable {
    pub relation: CatalogId,
    pub metadata: MetadataFingerprint,
    /// Result column positions in primary key order, independent of aliases.
    pub key_columns: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueryEditColumn {
    pub table: usize,
    /// Position in the complete table metadata, not the displayed result.
    pub column: usize,
    pub editable: bool,
}

impl QueryStats {
    pub fn new(execution: Duration, fetch: Duration, row_count: usize) -> Self {
        Self {
            execution,
            fetch,
            row_count,
            fetched_row_count: row_count,
            truncated: false,
            response_error: None,
            bigquery: None,
            edit: None,
            export_origin: None,
        }
    }

    pub fn total(&self) -> Duration {
        self.execution + self.fetch
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueryBudget {
    pub max_rows: usize,
    pub max_bytes: usize,
}

impl QueryBudget {
    /// Maximum result data retained by an interactive SQL console.
    pub const INTERACTIVE: Self = Self {
        max_rows: 10_000,
        max_bytes: 16 * 1024 * 1024,
    };

    pub const UNBOUNDED: Self = Self {
        max_rows: usize::MAX,
        max_bytes: usize::MAX,
    };
}

#[derive(Clone, Debug, PartialEq)]
pub struct QueryOutcome {
    pub result_sets: Vec<ResultSet>,
    pub stats: QueryStats,
}

impl QueryOutcome {
    pub(crate) fn from_result_set(
        result_set: ResultSet,
        execution: Duration,
        fetch: Duration,
    ) -> Self {
        let row_count = result_set.rows.len();
        Self {
            result_sets: vec![result_set],
            stats: QueryStats::new(execution, fetch, row_count),
        }
    }
}

/// Count the same serialized cell bytes used by the result budget without
/// allocating another copy of a potentially large text or binary value.
pub(crate) fn retained_row_bytes(row: &[CellValue], limit: usize) -> Option<usize> {
    struct Remaining(usize);
    impl std::io::Write for Remaining {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(std::io::ErrorKind::WriteZero)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut remaining = Remaining(limit);
    for cell in row {
        serde_json::to_writer(&mut remaining, cell).ok()?;
    }
    Some(limit - remaining.0)
}

/// Collects SQLx stream events without knowing which database produced them.
pub(crate) struct QueryOutcomeAccumulator {
    started: Instant,
    first_event: Option<Duration>,
    result_sets: Vec<ResultSet>,
    current: Option<ResultSet>,
    budget: QueryBudget,
    stream: Option<QueryStream>,
    retained_rows: usize,
    retained_bytes: usize,
    fetched_rows: usize,
    truncated: bool,
}

impl QueryOutcomeAccumulator {
    pub(crate) fn for_preview(page: PageRequest) -> Self {
        Self::with_budget(QueryBudget {
            max_rows: page.size.get(),
            ..QueryBudget::INTERACTIVE
        })
    }

    pub(crate) fn with_budget(options: impl Into<QueryOptions>) -> Self {
        let QueryOptions { budget, stream } = options.into();
        Self {
            started: Instant::now(),
            first_event: None,
            result_sets: Vec::new(),
            current: None,
            budget,
            stream,
            retained_rows: 0,
            retained_bytes: 0,
            fetched_rows: 0,
            truncated: false,
        }
    }

    pub(crate) fn row(&mut self, columns: Vec<ColumnMeta>, row: Vec<CellValue>) {
        self.row_with(|| columns, || row);
    }

    pub(crate) fn row_with(
        &mut self,
        columns: impl FnOnce() -> Vec<ColumnMeta>,
        decode: impl FnOnce() -> Vec<CellValue>,
    ) {
        self.mark_event();
        self.fetched_rows = self.fetched_rows.saturating_add(1);
        let result = self.current.get_or_insert_with(|| ResultSet {
            columns: columns(),
            ..ResultSet::default()
        });
        if self.truncated || self.retained_rows >= self.budget.max_rows {
            self.truncated = true;
            return;
        }
        let row = decode();
        if self.budget.max_bytes != usize::MAX {
            let remaining = self.budget.max_bytes.saturating_sub(self.retained_bytes);
            let Some(size) = retained_row_bytes(&row, remaining) else {
                self.truncated = true;
                return;
            };
            self.retained_bytes += size;
        }
        self.retained_rows += 1;
        let row = match &self.stream {
            Some(stream) => stream.publish(
                &mut result.columns,
                row,
                self.retained_rows,
                self.retained_bytes,
            ),
            None => Some(row),
        };
        if let Some(row) = row {
            result.rows.push(row);
        }
    }

    pub(crate) fn metadata(&mut self, columns: Vec<ColumnMeta>) {
        self.mark_event();
        self.prepared_metadata(columns);
    }

    pub(crate) fn prepared_metadata(&mut self, columns: Vec<ColumnMeta>) {
        self.current.get_or_insert_with(|| ResultSet {
            columns,
            rows: Vec::new(),
            affected_rows: 0,
        });
    }

    pub(crate) fn budget_exhausted(&self) -> bool {
        self.truncated
    }

    /// Return whether to keep reading this prepared preview. A full page
    /// still needs its lookahead and completion. If the very first row is
    /// oversized, probe once more so Next never points past the final row.
    pub(crate) fn push_preview_row(&mut self, decode: impl FnOnce() -> Vec<CellValue>) -> bool {
        self.row_with(Vec::new, decode);
        !self.truncated || self.retained_rows == self.budget.max_rows || self.fetched_rows == 1
    }

    pub(crate) fn finish_preview(
        self,
        sql: String,
        page: PageRequest,
        total: Option<u64>,
        row_versions: Option<Vec<RowVersion>>,
    ) -> RelationPreview {
        let total = total.or_else(|| {
            (self.truncated && self.fetched_rows == 1).then(|| page.offset.saturating_add(1))
        });
        let mut result = self.finish();
        let pagination = ResultPagination::from_query(page, &mut result, total);
        RelationPreview {
            sql,
            result,
            pagination,
            row_versions,
        }
    }

    pub(crate) fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    pub(crate) fn finish_truncated(self) -> QueryOutcome {
        self.finish()
    }

    fn take_result(&mut self) -> Option<ResultSet> {
        let mut result = self.current.take();
        if let Some(stream) = self.stream.take()
            && let Some(result) = &mut result
        {
            stream.reclaim(result);
        }
        result
    }

    pub(crate) fn done(&mut self, affected_rows: u64) {
        self.mark_event();
        let mut result = self.take_result().unwrap_or_default();
        result.affected_rows = affected_rows;
        self.result_sets.push(result);
    }

    pub(crate) fn start_result(&mut self, columns: Vec<ColumnMeta>) {
        self.mark_event();
        self.current = Some(ResultSet {
            columns,
            rows: Vec::new(),
            affected_rows: 0,
        });
    }

    pub(crate) fn budget_remaining(&self) -> (usize, usize) {
        if self.truncated {
            (0, 0)
        } else {
            (
                self.budget.max_rows.saturating_sub(self.retained_rows),
                self.budget.max_bytes.saturating_sub(self.retained_bytes),
            )
        }
    }

    pub(crate) fn finish(mut self) -> QueryOutcome {
        if let Some(result) = self.take_result() {
            self.result_sets.push(result);
        }
        let total = self.started.elapsed();
        let execution = self.first_event.unwrap_or(total);
        let row_count = self
            .result_sets
            .iter()
            .map(|result| result.rows.len())
            .sum();
        QueryOutcome {
            result_sets: self.result_sets,
            stats: QueryStats {
                execution,
                fetch: total.saturating_sub(execution),
                row_count,
                fetched_row_count: self.fetched_rows,
                truncated: self.truncated,
                response_error: None,
                bigquery: None,
                edit: None,
                export_origin: None,
            },
        }
    }

    fn mark_event(&mut self) {
        self.first_event
            .get_or_insert_with(|| self.started.elapsed());
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{QueryBudget, QueryOutcomeAccumulator, QueryStats};
    use crate::model::pagination::{PageRequest, PageSize, TotalRows};

    #[test]
    fn preview_counts_lookahead_without_decoding_or_marking_the_page_truncated() {
        let page = PageRequest::first(PageSize::Ten);
        let mut preview = QueryOutcomeAccumulator::for_preview(page);
        for _ in 0..page.size.get() {
            assert!(preview.push_preview_row(|| vec![super::CellValue::Null]));
        }
        assert!(preview.push_preview_row(|| panic!("lookahead must not be decoded")));
        let preview = preview.finish_preview(String::new(), page, None, None);
        assert_eq!(preview.result.stats.fetched_row_count, 11);
        assert_eq!(preview.result.stats.row_count, 10);
        assert!(!preview.result.stats.truncated);
        assert_eq!(preview.pagination.next_request().unwrap().offset, 10);
    }

    #[test]
    fn oversized_preview_row_preserves_columns_and_only_skips_to_a_real_successor() {
        let page = PageRequest::at(PageSize::Ten, 12);
        for has_next in [true, false] {
            let mut preview = QueryOutcomeAccumulator::for_preview(page);
            preview.budget.max_bytes = 16;
            preview.prepared_metadata(vec![super::ColumnMeta {
                name: "body".into(),
                type_name: "TEXT".into(),
            }]);
            assert!(preview.push_preview_row(|| vec![super::CellValue::Text("x".repeat(20))]));
            if has_next {
                assert!(!preview.push_preview_row(|| panic!("only probing for a successor")));
            }
            let preview = preview.finish_preview(String::new(), page, None, None);
            assert!(preview.result.stats.truncated);
            assert!(preview.result.result_sets[0].rows.is_empty());
            assert_eq!(preview.result.result_sets[0].columns[0].name, "body");
            assert_eq!(preview.pagination.has_next, has_next);
            if has_next {
                assert_eq!(preview.pagination.next_request().unwrap().offset, 13);
            } else {
                assert_eq!(preview.pagination.total, TotalRows::Exact(13));
            }
        }
    }

    #[test]
    fn tracks_execution_and_fetch_separately() {
        let stats = QueryStats::new(Duration::from_millis(24), Duration::from_millis(352), 1);

        assert_eq!(stats.execution, Duration::from_millis(24));
        assert_eq!(stats.fetch, Duration::from_millis(352));
        assert_eq!(stats.total(), Duration::from_millis(376));
        assert_eq!(stats.row_count, 1);
        assert_eq!(stats.fetched_row_count, 1);
        assert!(!stats.truncated);
    }

    #[test]
    fn prepared_metadata_does_not_record_an_execution_response() {
        let mut accumulator = QueryOutcomeAccumulator::with_budget(QueryBudget::UNBOUNDED);
        let columns = vec![super::ColumnMeta {
            name: "value".into(),
            type_name: "INT".into(),
        }];
        accumulator.prepared_metadata(columns.clone());
        assert!(accumulator.first_event.is_none());
        accumulator.done(0);
        assert!(accumulator.first_event.is_some());
        let outcome = accumulator.finish();
        assert_eq!(outcome.result_sets[0].columns, columns);
        assert!(outcome.result_sets[0].rows.is_empty());
    }

    #[test]
    fn accumulator_retains_a_shared_row_budget_but_consumes_all_events() {
        let mut accumulator = QueryOutcomeAccumulator::with_budget(QueryBudget {
            max_rows: 2,
            max_bytes: usize::MAX,
        });
        let columns = vec![super::ColumnMeta {
            name: "value".into(),
            type_name: "TEXT".into(),
        }];
        for value in ["one", "two", "three"] {
            accumulator.row(columns.clone(), vec![super::CellValue::Text(value.into())]);
        }
        accumulator.done(0);
        let outcome = accumulator.finish();

        assert_eq!(outcome.result_sets[0].rows.len(), 2);
        assert_eq!(outcome.stats.row_count, 2);
        assert_eq!(outcome.stats.fetched_row_count, 3);
        assert!(outcome.stats.truncated);
    }

    #[test]
    fn accumulator_applies_byte_budget_to_a_contiguous_prefix() {
        let mut accumulator = QueryOutcomeAccumulator::with_budget(QueryBudget {
            max_rows: usize::MAX,
            max_bytes: 25,
        });
        let columns = vec![super::ColumnMeta {
            name: "value".into(),
            type_name: "TEXT".into(),
        }];
        accumulator.row(
            columns.clone(),
            vec![super::CellValue::Text("12345".into())],
        );
        accumulator.row(columns, vec![super::CellValue::Text("67890".into())]);
        let outcome = accumulator.finish();

        assert_eq!(outcome.result_sets[0].rows.len(), 1);
        assert_eq!(outcome.stats.fetched_row_count, 2);
        assert!(outcome.stats.truncated);
    }

    #[test]
    fn byte_budget_exhaustion_does_not_resume_in_later_results() {
        let mut accumulator = QueryOutcomeAccumulator::with_budget(QueryBudget {
            max_rows: 10,
            max_bytes: 25,
        });
        let columns = vec![super::ColumnMeta {
            name: "value".into(),
            type_name: "TEXT".into(),
        }];
        accumulator.row(
            columns.clone(),
            vec![super::CellValue::Text("x".repeat(100))],
        );
        accumulator.done(7);
        accumulator.row(columns.clone(), vec![super::CellValue::Null]);
        accumulator.done(3);
        let outcome = accumulator.finish();
        assert_eq!(outcome.result_sets.len(), 2);
        assert_eq!(outcome.result_sets[0].columns, columns);
        assert!(
            outcome
                .result_sets
                .iter()
                .all(|result| result.rows.is_empty())
        );
        assert_eq!(outcome.result_sets[0].affected_rows, 7);
        assert_eq!(outcome.result_sets[1].affected_rows, 3);
        assert_eq!(outcome.stats.fetched_row_count, 2);
        assert!(outcome.stats.truncated);
    }
}
