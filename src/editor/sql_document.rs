use std::sync::{Arc, OnceLock};

use crate::{
    model::editor::EditorPosition,
    sql::{self, SqlDialect, TextRange},
};

/// Immutable analysis shared by views of one document revision and dialect.
/// Per-character display projections stay limited to the visible lines.
pub(super) struct SqlDocument {
    pub(super) text: Arc<String>,
    starts: Vec<usize>,
    max_line_width: OnceLock<usize>,
    highlights: OnceLock<Vec<sql::HighlightSpan>>,
    dialect: SqlDialect,
    statements: OnceLock<sql::StatementIndex>,
}

impl SqlDocument {
    pub(super) fn new(text: String, dialect: SqlDialect, ranges: Option<&[TextRange]>) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(offset, _)| offset + 1));
        let document = Self {
            text: Arc::new(text),
            starts,
            max_line_width: OnceLock::new(),
            highlights: OnceLock::new(),
            dialect,
            statements: OnceLock::new(),
        };
        // Ranged highlights belong to output logs. For console SQL, completing
        // a word before the first paint must not trigger a full highlight pass.
        if let Some(ranges) = ranges {
            document
                .highlights
                .get_or_init(|| document.highlight(Some(ranges)));
        }
        document
    }

    fn highlight(&self, ranges: Option<&[TextRange]>) -> Vec<sql::HighlightSpan> {
        if self
            .text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return Vec::new();
        }
        match ranges {
            Some(ranges) => sql::highlight_sql_ranges(&self.text, ranges, self.dialect),
            None => sql::highlight_sql(&self.text, self.dialect),
        }
    }

    pub(super) fn max_line_width(&self) -> usize {
        *self
            .max_line_width
            .get_or_init(|| super::full_line_width(&self.text))
    }

    pub(super) fn line(&self, index: usize) -> (usize, &str) {
        let start = self.starts.get(index).copied().unwrap_or(self.text.len());
        let end = self
            .starts
            .get(index + 1)
            .map_or(self.text.len(), |offset| offset - 1);
        (start, &self.text[start..end])
    }

    pub(super) fn highlights(&self, start: usize, end: usize) -> &[sql::HighlightSpan] {
        // Both the tokenizer and the output log's disjoint SQL ranges are in source order.
        let highlights = self.highlights.get_or_init(|| self.highlight(None));
        let first = highlights.partition_point(|span| span.range.end <= start);
        let remaining = &highlights[first..];
        &remaining[..remaining.partition_point(|span| span.range.start < end)]
    }

    pub(super) fn statements(&self) -> &sql::StatementIndex {
        self.statements
            .get_or_init(|| sql::StatementIndex::new(&self.text, self.dialect))
    }

    pub(super) fn cursor_offset(&self, position: EditorPosition) -> usize {
        let (start, source) = self.line(position.line);
        let column = source
            .char_indices()
            .nth(position.column)
            .map_or(source.len(), |(i, _)| i);
        start + column
    }
}
