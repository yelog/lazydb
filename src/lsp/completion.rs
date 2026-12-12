use crate::sql::{
    CompletionContext, CompletionIndex, CompletionInsertionMode, CompletionKind, SqlDialect,
    complete_with_mode, completion_dependencies, qualifier_segments_at,
};
use tower_lsp_server::ls_types::{
    CompletionItem, CompletionItemKind as LspKind, CompletionList, CompletionResponse,
    CompletionTextEdit, Position, TextEdit,
};

use super::catalog::{CATALOG_IO_BUDGET, CatalogTargetService};
use super::{document::Document, position::PositionIndex};
use crate::sql::embedded::{EmbeddedSqlUnit, SourceSegmentKind, mybatis};

// Both in-memory and catalog completion operate on SQL byte offsets. Restrict
// the cursor to real source text, never the inside of a normalized parameter.
fn embedded_cursor(
    text: &str,
    cursor: usize,
) -> Result<(EmbeddedSqlUnit, usize), CompletionResponse> {
    let unit = mybatis::extract_units(text)
        .into_iter()
        .find(|unit| unit.source.start <= cursor && cursor <= unit.source.end)
        .ok_or_else(|| empty_completion(false))?;
    let offset = unit
        .segments
        .iter()
        .find_map(|segment| {
            if segment.kind == SourceSegmentKind::Original
                && segment.source.start <= cursor
                && cursor <= segment.source.end
            {
                Some(segment.generated.start + (cursor - segment.source.start))
            } else {
                None
            }
        })
        .ok_or_else(|| empty_completion(true))?;
    Ok((unit, offset))
}

fn empty_completion(is_incomplete: bool) -> CompletionResponse {
    CompletionResponse::List(CompletionList {
        is_incomplete,
        items: Vec::new(),
    })
}

pub fn complete_document_with_embedded_sql(
    document: &Document,
    position: Position,
    dialect: SqlDialect,
    index: &CompletionIndex,
    is_incomplete: bool,
    completion_context: CompletionContext<'_>,
) -> CompletionResponse {
    if document.language_id != "xml" {
        return complete_document_with_context(
            document,
            position,
            dialect,
            index,
            is_incomplete,
            completion_context,
        );
    }
    let positions = PositionIndex::new(document.text.clone());
    let (unit, cursor) = match embedded_cursor(&document.text, positions.offset(position)) {
        Ok(found) => found,
        Err(empty) => return empty,
    };
    CompletionResponse::List(CompletionList {
        is_incomplete,
        items: map_candidates(
            complete_with_mode(
                &unit.sql,
                cursor,
                dialect,
                index,
                completion_context,
                CompletionInsertionMode::CurrentSegment,
            ),
            &positions,
            Some(&unit),
        ),
    })
}

pub async fn complete_document_with_catalog(
    document: &Document,
    position: Position,
    dialect: SqlDialect,
    service: &std::sync::Arc<CatalogTargetService>,
    completion_context: CompletionContext<'_>,
) -> CompletionResponse {
    // All catalog I/O for a completion shares the same deadline, including
    // database discovery, schema/object requests, and on-demand columns.
    let deadline = tokio::time::Instant::now() + CATALOG_IO_BUDGET;
    let positions = PositionIndex::new(document.text.clone());
    let source_cursor = positions.offset(position);
    let (unit, cursor) = if document.language_id == "xml" {
        match embedded_cursor(&document.text, source_cursor) {
            Ok((unit, offset)) => (Some(unit), offset),
            Err(empty) => return empty,
        }
    } else {
        (None, source_cursor)
    };
    let text = unit
        .as_ref()
        .map_or(document.text.as_str(), |unit| unit.sql.as_str());
    let qualifiers = qualifier_segments_at(text, cursor, dialect);
    let (entries, mut incomplete) = service
        .warm_until(completion_context, &qualifiers, deadline)
        .await;
    let mut index = service.take_index(&entries);
    let base_len = index.entries().len();
    if !incomplete {
        let dependencies =
            completion_dependencies(text, cursor, dialect, &index, completion_context);
        let (children, children_incomplete) = service
            .load_children_until(&dependencies.relation_children, deadline)
            .await;
        if !children.is_empty() {
            index.append(&children);
        }
        incomplete = children_incomplete;
    }
    let result = CompletionResponse::List(CompletionList {
        is_incomplete: incomplete,
        items: map_candidates(
            complete_with_mode(
                text,
                cursor,
                dialect,
                &index,
                completion_context,
                CompletionInsertionMode::CurrentSegment,
            ),
            &positions,
            unit.as_ref(),
        ),
    });
    if !incomplete {
        service.return_index(entries, index, base_len);
    }
    result
}

pub fn complete_document(
    document: &Document,
    position: Position,
    dialect: SqlDialect,
    index: &CompletionIndex,
    is_incomplete: bool,
) -> CompletionResponse {
    complete_document_with_context(
        document,
        position,
        dialect,
        index,
        is_incomplete,
        CompletionContext::default(),
    )
}

pub fn complete_document_with_context(
    document: &Document,
    position: Position,
    dialect: SqlDialect,
    index: &CompletionIndex,
    is_incomplete: bool,
    completion_context: CompletionContext<'_>,
) -> CompletionResponse {
    let positions = PositionIndex::new(document.text.clone());
    let cursor = positions.offset(position);
    CompletionResponse::List(CompletionList {
        is_incomplete,
        items: map_candidates(
            complete_with_mode(
                &document.text,
                cursor,
                dialect,
                index,
                completion_context,
                CompletionInsertionMode::CurrentSegment,
            ),
            &positions,
            None,
        ),
    })
}

fn map_candidates(
    candidates: Vec<crate::sql::CompletionCandidate>,
    positions: &PositionIndex,
    unit: Option<&EmbeddedSqlUnit>,
) -> Vec<CompletionItem> {
    candidates
        .into_iter()
        .filter_map(|candidate| {
            // Map SQL byte offsets to source bytes before the sole UTF-16 conversion.
            let replace = match unit {
                Some(unit) => unit.source_edit(candidate.replace)?,
                None => candidate.replace,
            };
            let range = positions.range(replace.start, replace.end);
            Some(CompletionItem {
                label: candidate.label,
                kind: Some(lsp_kind(candidate.kind)),
                detail: candidate.detail,
                sort_text: Some(format!(
                    "{}{}{}",
                    9 - candidate.score.context,
                    9 - candidate.score.name_match,
                    9 - candidate.score.schema
                )),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    range,
                    candidate.insert_text,
                ))),
                ..Default::default()
            })
        })
        .collect()
}

fn lsp_kind(kind: CompletionKind) -> LspKind {
    match kind {
        CompletionKind::Keyword | CompletionKind::BuiltinExpression => LspKind::KEYWORD,
        CompletionKind::DataType | CompletionKind::Type => LspKind::TYPE_PARAMETER,
        CompletionKind::Database | CompletionKind::Schema => LspKind::MODULE,
        CompletionKind::Table | CompletionKind::View => LspKind::CLASS,
        CompletionKind::Column => LspKind::FIELD,
        CompletionKind::Function | CompletionKind::Procedure => LspKind::FUNCTION,
        CompletionKind::Index
        | CompletionKind::Constraint
        | CompletionKind::Trigger
        | CompletionKind::Sequence => LspKind::REFERENCE,
    }
}
