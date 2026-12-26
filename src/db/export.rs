//! Independent, read-only export. The plan is built from the completed result,
//! never from a pending request or a mutable editor. Planning does no I/O.
use tokio_util::sync::CancellationToken;

use super::{
    DatabaseConnection,
    catalog::{CatalogId, CatalogKind},
    query::{ColumnMeta, ExportOrigin, QueryStats, retained_row_bytes},
    value::CellValue,
};
use crate::{
    model::{data_query::DataQueryOptions, execution_target::ExecutionTarget},
    profile::{ConnectionProfile, DatabaseKind},
    sql::{SqlDialect, export::ReadQuery},
};

pub(crate) const CANCELLED: &str = "Export cancelled. Database cancellation is not confirmed";
pub(crate) const CHANGED: &str =
    "Export source changed or is unavailable. Refresh the result first";
pub(crate) const READ_FAILED: &str = "Could not complete the read-only export query";
const UNAVAILABLE: &str = "All rows requires a file-backed SQLite main or PostgreSQL table";
const UNVERIFIED: &str = "Cannot verify the original table. Export loaded rows instead";

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ExportSource {
    Relation(CatalogId),
    Sql(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExportPlan {
    pub(super) target: ExecutionTarget,
    pub(super) read: ReadQuery,
    pub(super) origin: ExportOrigin,
    columns: Vec<ColumnMeta>,
}

impl ExportPlan {
    pub(crate) fn new(
        profile: &ConnectionProfile,
        target: &ExecutionTarget,
        source: ExportSource,
        options: &DataQueryOptions,
        columns: &[ColumnMeta],
        stats: &QueryStats,
    ) -> Result<Self, String> {
        if !target.is_valid(profile) || columns.is_empty() || stats.response_error.is_some() {
            return Err(UNVERIFIED.into());
        }
        let dialect = match profile.kind {
            DatabaseKind::Sqlite
                if profile.sqlite_path.is_some()
                    && target.database != ":memory:"
                    && target.schema.as_deref() == Some("main") =>
            {
                SqlDialect::Sqlite
            }
            DatabaseKind::Postgres => SqlDialect::Postgres,
            _ => return Err(UNAVAILABLE.into()),
        };
        let origin = *stats.export_origin.as_deref().ok_or(UNVERIFIED)?;
        let read = match source {
            ExportSource::Relation(id) => {
                if id.kind != CatalogKind::Table || id.profile_id() != profile.id {
                    return Err(UNAVAILABLE.into());
                }
                let (schema, table) = match (origin, id.native_path.as_slice()) {
                    (ExportOrigin::Postgres { oid, .. }, [db, schema, table, id])
                        if *db == target.database && id.parse::<u32>().ok() == Some(oid) =>
                    {
                        (schema, table)
                    }
                    (ExportOrigin::Sqlite { .. }, [db, schema, table])
                        if *db == target.database =>
                    {
                        (schema, table)
                    }
                    _ => return Err(UNVERIFIED.into()),
                };
                ReadQuery::relation(schema, table, dialect, options)?
            }
            ExportSource::Sql(sql) => {
                let read = ReadQuery::select(&sql, target.schema.as_deref(), dialect, options)?;
                if matches!(
                    origin,
                    ExportOrigin::Sqlite {
                        main_only: false,
                        ..
                    }
                ) && !read.qualified
                {
                    return Err(UNVERIFIED.into());
                }
                read
            }
        };
        if !matches!(
            (dialect, origin),
            (SqlDialect::Sqlite, ExportOrigin::Sqlite { .. })
                | (SqlDialect::Postgres, ExportOrigin::Postgres { .. })
        ) || !profile
            .catalog_scope
            .allows_schema(&target.database, &read.schema)
        {
            return Err(UNVERIFIED.into());
        }
        Ok(Self {
            target: target.clone(),
            read,
            origin,
            columns: columns.to_vec(),
        })
    }

    pub(crate) fn summary(&self) -> String {
        self.read.summary.clone()
    }

    pub(super) fn check_columns(&self, columns: &[ColumnMeta]) -> Result<(), String> {
        if self.columns != columns {
            return Err(CHANGED.into());
        }
        Ok(())
    }
}

pub(crate) async fn stream(
    db: &DatabaseConnection,
    plan: &ExportPlan,
    cancel: &CancellationToken,
    mut emit: impl FnMut(&[CellValue]) -> Result<(), String> + Send,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    // Keep at most one decoded row in this layer. The synchronous consumer
    // applies backpressure, including while it waits for disk space.
    let mut index = 0u64;
    let write = |row: &[CellValue]| {
        index += 1;
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        if row.len() != plan.columns.len() {
            return Err(CHANGED.into());
        }
        if let Some(col) = row
            .iter()
            .position(|value| matches!(value, CellValue::Unsupported { .. }))
        {
            return Err(format!(
                "Cannot decode export row {index}, column {}",
                col + 1
            ));
        }
        let mut available = super::query::QueryBudget::INTERACTIVE.max_bytes;
        for (col, cell) in row.iter().enumerate() {
            let Some(size) = retained_row_bytes(std::slice::from_ref(cell), available) else {
                return Err(format!(
                    "Export row {index}, column {} exceeds the single-row byte limit",
                    col + 1
                ));
            };
            available -= size;
        }
        emit(row)
    };
    match db {
        DatabaseConnection::Sqlite(adapter) => adapter.export(plan, cancel, write).await,
        DatabaseConnection::Postgres(adapter) => adapter.export(plan, cancel, write).await,
        _ => Err(UNAVAILABLE.into()),
    }
}

#[cfg(test)]
mod tests;
