use super::*;
use crate::db::{
    export::{CANCELLED, CHANGED, ExportPlan, READ_FAILED},
    query::ExportOrigin,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileIdentity {
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(not(unix))]
    created: std::time::SystemTime,
}

impl FileIdentity {
    pub(super) fn of(path: &std::path::Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            #[cfg(unix)]
            inode: (meta.dev(), meta.ino()),
            #[cfg(not(unix))]
            created: meta.created().ok()?,
        })
    }
}

impl SqliteAdapter {
    // Cheap evidence captured on the actual session, before reading a page.
    // Do not create or probe the temp schema itself: doing so changes the
    // result of database_list. Missing evidence only disables replay.
    pub(super) async fn export_origin(&self, db: &mut SqliteConnection) -> Option<ExportOrigin> {
        self.export_file?;
        let schema_version = sqlx::query_scalar("PRAGMA main.schema_version")
            .fetch_one(&mut *db)
            .await
            .ok()?;
        let aliases = sqlx::query("PRAGMA database_list")
            .fetch_all(&mut *db)
            .await
            .ok()?;
        Some(ExportOrigin::Sqlite {
            schema_version,
            main_only: aliases.len() == 1,
        })
    }

    pub(in crate::db) async fn export(
        &self,
        plan: &ExportPlan,
        cancel: &CancellationToken,
        mut write: impl FnMut(&[CellValue]) -> Result<(), String> + Send,
    ) -> Result<(), String> {
        let ExportOrigin::Sqlite { schema_version, .. } = plan.origin else {
            return Err(CHANGED.into());
        };
        let original = self.export_file.ok_or(CHANGED)?;
        let options = (*self.pool.connect_options())
            .clone()
            .read_only(true)
            .create_if_missing(false)
            .row_buffer_size(1)
            .pragma("query_only", "ON")
            .pragma("trusted_schema", "OFF");
        if self.pool.is_closed()
            || plan.target.profile_id != self.connection_id
            || plan.target.database != self.database
            || plan.read.schema != "main"
            || !self.catalog_scope.allows_schema(&self.database, "main")
            || FileIdentity::of(options.get_filename()) != Some(original)
        {
            return Err(CHANGED.into());
        }
        let run = async {
            let mut db = SqliteConnection::connect_with(&options)
                .await
                .map_err(|_| READ_FAILED)?;
            if FileIdentity::of(options.get_filename()) != Some(original) {
                return Err(CHANGED.into());
            }
            let flag = cancel.clone();
            db.lock_handle()
                .await
                .map_err(|_| READ_FAILED)?
                .set_progress_handler(1_000, move || !flag.is_cancelled());
            let mut tx = db.begin().await.map_err(|_| READ_FAILED)?;
            let current: i64 = sqlx::query_scalar("PRAGMA main.schema_version")
                .fetch_one(&mut *tx)
                .await
                .map_err(|_| CHANGED)?;
            if current != schema_version {
                return Err(CHANGED.into());
            }
            // sqlite_schema.type alone reports virtual tables as "table".
            let pragma = format!(
                "PRAGMA main.table_list({})",
                self.quote_identifier(&plan.read.table)
            );
            let row = sqlx::query(AssertSqlSafe(pragma))
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| CHANGED)?
                .ok_or(CHANGED)?;
            if row.try_get::<&str, _>("type").map_err(|_| CHANGED)? != "table" {
                return Err("Only ordinary SQLite main tables can be exported in full".into());
            }
            let stmt = tx
                .prepare(AssertSqlSafe(plan.read.sql.clone()).into_sql_str())
                .await
                .map_err(|_| CHANGED)?;
            let columns: Vec<_> = stmt
                .columns()
                .iter()
                .map(|c| ColumnMeta {
                    name: c.name().to_owned(),
                    type_name: c.type_info().name().to_owned(),
                })
                .collect();
            plan.check_columns(&columns)?;
            let mut rows = stmt.query().fetch(&mut *tx);
            while let Some(row) = rows.try_next().await.map_err(|_| READ_FAILED)? {
                write(&decode_row(&row))?;
            }
            drop(rows);
            tx.rollback().await.map_err(|_| READ_FAILED)?;
            Ok(())
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(CANCELLED.into()),
            result = run => result,
        }
    }
}
