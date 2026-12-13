//! A bounded prefix of a single running statement. Rows are parked here until
//! completion. Only a foreground reader that outlasts a UI tick copies them.
use std::sync::{Arc, Mutex};

use super::{CellValue, ColumnMeta, QueryBudget, ResultSet};

const MAX_ROWS: usize = 128;
const MAX_BYTES: usize = 256 * 1024;

pub(crate) struct QueryOptions {
    pub(crate) budget: QueryBudget,
    pub(crate) stream: Option<QueryStream>,
}

impl From<QueryBudget> for QueryOptions {
    fn from(budget: QueryBudget) -> Self {
        Self {
            budget,
            stream: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct QueryStream {
    prefix: Arc<Mutex<Prefix>>,
    max_rows: usize,
}

#[derive(Default)]
struct Prefix {
    result: ResultSet,
    structural_bytes: usize,
}

impl QueryStream {
    pub(crate) fn new(visible: usize) -> Self {
        Self {
            prefix: Arc::default(),
            max_rows: visible.min(MAX_ROWS),
        }
    }

    /// Keep the original columns and rows in exactly one place. Count both
    /// serialized bytes and the cell array so wide sparse rows are bounded too.
    pub(super) fn publish(
        &self,
        columns: &mut Vec<ColumnMeta>,
        row: Vec<CellValue>,
        rows: usize,
        bytes: usize,
    ) -> Option<Vec<CellValue>> {
        if rows > self.max_rows || bytes > MAX_BYTES {
            return Some(row);
        }
        let mut prefix = self.prefix.lock().expect("query stream");
        if prefix.result.rows.len() + 1 != rows {
            return Some(row);
        }
        let mut overhead = prefix
            .structural_bytes
            .saturating_add(size_of::<Vec<CellValue>>())
            .saturating_add(size_of_val(row.as_slice()));
        if rows == 1 {
            overhead = overhead
                .saturating_add(size_of_val(columns.as_slice()))
                .saturating_add(
                    columns
                        .iter()
                        .map(|column| column.name.len() + column.type_name.len())
                        .sum(),
                );
        }
        if bytes.saturating_add(overhead) > MAX_BYTES {
            return Some(row);
        }
        if rows == 1 {
            prefix.result.columns = std::mem::take(columns);
        }
        prefix.structural_bytes = overhead;
        prefix.result.rows.push(row);
        None
    }

    /// The terminal never waits for SQL, and the driver never holds this
    /// lock across an await. Append only the rows missing from this view.
    pub(crate) fn read_into(&self, view: &mut ResultSet) -> bool {
        let Ok(prefix) = self.prefix.try_lock() else {
            return false;
        };
        let result = &prefix.result;
        let seen = view.rows.len();
        if result.rows.len() <= seen {
            return false;
        }
        if seen == 0 {
            view.columns.clone_from(&result.columns);
        }
        view.rows.extend_from_slice(&result.rows[seen..]);
        true
    }

    pub(super) fn reclaim(self, current: &mut ResultSet) {
        let mut result = std::mem::take(&mut self.prefix.lock().expect("query stream").result);
        if !result.rows.is_empty() {
            current.columns = result.columns;
            result.rows.append(&mut current.rows);
            current.rows = result.rows;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::query::{ColumnMeta, QueryOutcomeAccumulator};
    use crate::model::pagination::{PageRequest, PageSize, ResultPagination};

    fn collector(rows: usize, budget: QueryBudget) -> (QueryStream, QueryOutcomeAccumulator) {
        let stream = QueryStream::new(rows);
        let mut result = QueryOutcomeAccumulator::with_budget(QueryOptions {
            budget,
            stream: Some(stream.clone()),
        });
        result.prepared_metadata(vec![ColumnMeta {
            name: "id".into(),
            type_name: "integer".into(),
        }]);
        (stream, result)
    }

    #[test]
    fn streamed_rows_are_incremental_and_exclude_lookahead() {
        let page = PageRequest::first(PageSize::Ten);
        let (stream, mut result) = collector(page.size.get(), QueryBudget::INTERACTIVE);
        let mut view = ResultSet::default();
        assert!(!stream.read_into(&mut view));
        for index in 0..11 {
            result.row(vec![], vec![CellValue::Integer(index)]);
            assert_eq!(stream.read_into(&mut view), index < 10);
            assert!(!stream.read_into(&mut view));
        }
        assert_eq!(view.rows.len(), 10);
        result.done(0);
        let mut outcome = result.finish();
        assert!(!stream.read_into(&mut ResultSet::default()));
        assert_eq!(outcome.stats.fetched_row_count, 11);
        let pagination = ResultPagination::from_query(page, &mut outcome, None);
        assert_eq!(outcome.result_sets, vec![view]);
        assert_eq!(pagination.next_request().unwrap().offset, 10);
    }

    #[test]
    fn streamed_prefix_is_bounded_and_preserves_original_buffers_and_statement_counts() {
        let (stream, mut result) = collector(
            1000,
            QueryBudget {
                max_rows: 200,
                ..QueryBudget::INTERACTIVE
            },
        );
        let bytes = vec![7; 1024];
        let original = bytes.as_ptr();
        result.row(vec![], vec![CellValue::Bytes(bytes)]);
        for index in 1..300 {
            result.row(vec![], vec![CellValue::Integer(index)]);
        }
        let mut view = ResultSet::default();
        assert!(stream.read_into(&mut view));
        assert_eq!(view.rows.len(), MAX_ROWS);
        result.done(5);
        result.done(9);
        let outcome = result.finish();
        assert_eq!(outcome.stats.row_count, 200);
        assert_eq!(outcome.stats.fetched_row_count, 300);
        assert!(outcome.stats.truncated);
        assert_eq!(outcome.result_sets[0].affected_rows, 5);
        assert_eq!(outcome.result_sets[1].affected_rows, 9);
        assert_eq!(outcome.result_sets[0].rows[199][0], CellValue::Integer(199));
        let CellValue::Bytes(retained) = &outcome.result_sets[0].rows[0][0] else {
            unreachable!()
        };
        assert_eq!(retained.as_ptr(), original);
    }

    #[test]
    fn oversized_rows_stop_the_preview_without_skipping_or_truncating_final_data() {
        for before in [0, 1] {
            let (stream, mut result) = collector(100, QueryBudget::INTERACTIVE);
            if before > 0 {
                result.row(vec![], vec![CellValue::Integer(1)]);
            }
            result.row(vec![], vec![CellValue::Text("x".repeat(MAX_BYTES))]);
            result.row(vec![], vec![CellValue::Integer(3)]);
            let mut view = ResultSet::default();
            assert_eq!(stream.read_into(&mut view), before > 0);
            assert_eq!(view.rows.len(), before);
            let outcome = result.finish();
            assert_eq!(outcome.stats.row_count, before + 2);
            assert!(!outcome.stats.truncated);
            assert_eq!(
                outcome.result_sets[0].rows[before + 1][0],
                CellValue::Integer(3)
            );
        }
    }
}
