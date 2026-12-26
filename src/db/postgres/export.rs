use super::*;
use crate::db::{
    export::{CANCELLED, CHANGED, ExportPlan, READ_FAILED},
    pgwire,
    query::ExportOrigin,
};
use tokio_util::sync::CancellationToken;

impl PostgresAdapter {
    pub(in crate::db) async fn export(
        &self,
        plan: &ExportPlan,
        cancel: &CancellationToken,
        write: impl FnMut(&[CellValue]) -> Result<(), String> + Send,
    ) -> Result<(), String> {
        let ExportOrigin::Postgres { oid, session } = plan.origin else {
            return Err(CHANGED.into());
        };
        if self.pool.is_closed()
            || self.connection_id != plan.target.profile_id
            || self.current_database != plan.target.database
            || !self
                .catalog_scope
                .allows_schema(&self.current_database, &plan.read.schema)
        {
            return Err(CHANGED.into());
        }
        let options = self.pool.connect_options();
        // The original tunnel and its verified transport settings remain in
        // effect for the new session and for the cancellation connection.
        self._route
            .guard(async {
                let connect = async {
                    let mut db = PgConnection::connect_with(&options)
                        .await
                        .map_err(|_| READ_FAILED)?;
                    // Pin the backend before reading its PID. A transaction
                    // pooler could otherwise return it to another session.
                    db.execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                        .await
                        .map_err(|_| READ_FAILED)?;
                    let (_, pid, settings) = pgwire::inspect_session(&mut db)
                        .await
                        .map_err(|_| READ_FAILED)?;
                    Ok::<_, String>((db, pid, settings))
                };
                let (mut db, pid, settings) = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Ok(Err(CANCELLED.into())),
                    result = tokio::time::timeout(Duration::from_secs(10),connect) => match result {
                        Ok(Ok(session)) => session,
                        _ => return Ok(Err(READ_FAILED.into())),
                    }
                };
                if settings != session {
                    return Ok(Err(CHANGED.into()));
                }
                let result = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(CANCELLED.into()),
                    result = read(&mut db, plan, oid, settings, write) => result,
                };
                if result.is_err() {
                    // Hold the socket open until the control request has been
                    // sent. It is never recycled into the interactive pool.
                    let sql = format!("SELECT pg_catalog.pg_cancel_backend({pid})");
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        pgwire::cancel_backend(options, &self._route, &sql),
                    )
                    .await;
                } else if !matches!(
                    tokio::time::timeout(Duration::from_secs(5), db.execute("ROLLBACK")).await,
                    Ok(Ok(_))
                ) {
                    return Ok(Err(READ_FAILED.into()));
                }
                // Failed reads end by disposing the dedicated socket. Never
                // cancel a PID after releasing its backend with ROLLBACK.
                drop(db);
                Ok(result)
            })
            .await
            .map_err(|_| READ_FAILED)?
    }
}

async fn read(
    db: &mut PgConnection,
    plan: &ExportPlan,
    oid: u32,
    settings: [u8; 32],
    mut write: impl FnMut(&[CellValue]) -> Result<(), String>,
) -> Result<(), String> {
    db.execute("SET LOCAL search_path = pg_catalog")
        .await
        .map_err(|_| READ_FAILED)?;
    let verified = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
           SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
           WHERE current_database()=$1 AND n.nspname=$2 AND c.relname=$3 AND c.oid=$4
             AND c.relkind='r' AND NOT c.relispartition AND c.relpersistence <> 't'
             AND NOT c.relrowsecurity AND NOT c.relhasrules
             AND NOT EXISTS (SELECT 1 FROM pg_inherits i
                             WHERE i.inhrelid=c.oid OR i.inhparent=c.oid)
         )",
    )
    .bind(&plan.target.database)
    .bind(&plan.read.schema)
    .bind(&plan.read.table)
    .bind(Oid(oid))
    .fetch_one(&mut *db)
    .await
    .map_err(|_| CHANGED)?;
    if !verified {
        return Err(CHANGED.into());
    }
    let stmt = db
        .prepare(AssertSqlSafe(plan.read.sql.clone()).into_sql_str())
        .await
        .map_err(|_| CHANGED)?;
    if pgwire::export_origin(stmt.columns(), settings) != Some(plan.origin) {
        return Err(CHANGED.into());
    }
    let columns: Vec<_> = stmt
        .columns()
        .iter()
        .map(|c| ColumnMeta {
            name: c.name().to_owned(),
            type_name: c.type_info().name().to_owned(),
        })
        .collect();
    plan.check_columns(&columns)?;
    // Preserve the original wire format. In particular, a console query
    // returns text for types such as int4[], whose binary representation
    // cannot be decoded by the fallback used for relation previews.
    let mut rows = if plan.read.console {
        sqlx::raw_sql(AssertSqlSafe(plan.read.sql.as_str())).fetch(db)
    } else {
        stmt.query().fetch(db)
    };
    while let Some(row) = rows.try_next().await.map_err(|_| READ_FAILED)? {
        write(&decode_row(&row))?;
    }

    Ok(())
}
