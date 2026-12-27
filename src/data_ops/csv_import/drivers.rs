use super::{CHANGED, Column, Schema, Stop, Target};
use crate::db::{
    DatabaseConnection, pgwire,
    postgres::{self, quote_identifier},
    sqlite,
    value::CellValue,
};
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, SqliteConnection};

const CONNECT: &str = "Cannot open the reviewed database. Check the connection and permissions";
const LOCKED: &str =
    "Cannot lock the table. Check permissions or wait for other transactions and review again";
const METADATA: &str = "Select a writable ordinary table with supported metadata";

pub(super) enum Session {
    Sqlite(SqliteConnection),
    Postgres(PgConnection),
}

impl Session {
    pub async fn open(
        database: &DatabaseConnection,
        target: &Target,
        write: bool,
        stop: &Stop,
    ) -> Result<Self, String> {
        let name = &target.table.native_path;
        let db = &name[0];
        let schema = &name[1];
        match database {
            DatabaseConnection::Sqlite(adapter) => {
                let opts = adapter.csv_options(db, write).ok_or(CONNECT)?;
                let mut conn = SqliteConnection::connect_with(&opts)
                    .await
                    .map_err(|_| CONNECT)?;
                adapter.csv_options(db, write).ok_or(CONNECT)?;
                let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|_| CONNECT)?;
                if foreign_keys != 1 {
                    return Err("SQLite foreign keys must be enabled".into());
                }
                let flag = stop.clone();
                conn.lock_handle()
                    .await
                    .map_err(|_| CONNECT)?
                    .set_progress_handler(1000, move || flag.check().is_ok());
                conn.execute(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })
                    .await
                    .map_err(|_| LOCKED)?;
                Ok(Self::Sqlite(conn))
            }
            DatabaseConnection::Postgres(adapter) => {
                let (mut conn, active) = adapter.csv_connection(db, schema).await.ok_or(CONNECT)?;
                conn.execute(if write { "BEGIN" } else { "BEGIN READ ONLY" })
                    .await
                    .map_err(|_| CONNECT)?;
                conn.execute("SET LOCAL lock_timeout = '2s'")
                    .await
                    .map_err(|_| CONNECT)?;
                conn.execute("SET LOCAL statement_timeout = '10s'")
                    .await
                    .map_err(|_| CONNECT)?;
                // Inspect after BEGIN so a transaction pooler cannot change
                // roles or search paths between this check and the write.
                let (database, _, signature) = pgwire::inspect_session(&mut conn)
                    .await
                    .map_err(|_| CONNECT)?;
                if database != *db || signature != active {
                    return Err("PostgreSQL database, role or session settings changed".into());
                }
                if write {
                    sqlx::query(AssertSqlSafe(format!(
                        "LOCK TABLE ONLY {} IN ROW EXCLUSIVE MODE",
                        target.quoted_table()
                    )))
                    .execute(&mut conn)
                    .await
                    .map_err(|_| LOCKED)?;
                }
                Ok(Self::Postgres(conn))
            }
            _ => Err(CONNECT.into()),
        }
    }

    pub async fn schema(&mut self, target: &Target) -> Result<Schema, String> {
        let path = &target.table.native_path;
        let table = &path[2];
        match self {
            Self::Sqlite(conn) => {
                let (version, sql, without_rowid): (i64,String,i64) = sqlx::query_as(
                    "SELECT schema_version, s.sql, t.wr FROM pragma_schema_version, main.sqlite_schema s
                    JOIN pragma_table_list t ON t.schema='main' AND t.name=s.name
                    WHERE t.type='table' AND s.type='table' AND s.name=? AND s.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'")
                    .bind(table).fetch_one(&mut *conn).await.map_err(|_| METADATA)?;
                let rows:Vec<(String,String,i64,Option<String>,i64,i64)> = sqlx::query_as(
                    "SELECT name,type,\"notnull\",dflt_value,pk,hidden FROM pragma_table_xinfo(?, 'main') ORDER BY cid")
                    .bind(table).fetch_all(&mut *conn).await.map_err(|_| METADATA)?;
                let single_pk = rows.iter().filter(|r| r.4 != 0).count() == 1;
                let has_pk_index: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pragma_index_list(?, 'main') WHERE origin='pk'",
                )
                .bind(table)
                .fetch_one(&mut *conn)
                .await
                .map_err(|_| METADATA)?;
                let columns = rows
                    .into_iter()
                    .map(|(name, ty, required, default, pk, hidden)| Column {
                        name,
                        nullable: required == 0 && pk == 0,
                        default,
                        identity: without_rowid == 0
                            && single_pk
                            && has_pk_index == 0
                            && pk != 0
                            && ty.eq_ignore_ascii_case("INTEGER"),
                        generated: hidden != 0,
                        ty,
                        postgres: false,
                        writable: true,
                    })
                    .collect();
                Ok(Schema {
                    signature: format!("{version}:{sql}"),
                    columns,
                })
            }
            Self::Postgres(conn) => {
                let (_, _, session) = pgwire::inspect_session(conn).await.map_err(|_| METADATA)?;
                let (oid, revision, primary_key): (i64, String, Option<String>) = sqlx::query_as(
                    "SELECT c.oid::bigint, c.xmin::text,
                        (SELECT k.conkey::text FROM pg_catalog.pg_constraint k
                         WHERE k.conrelid=c.oid AND k.contype='p')
                    FROM pg_catalog.pg_class c
                    JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
                    WHERE pg_catalog.current_database()=$1 AND n.nspname=$2 AND c.relname=$3
                    AND c.relkind='r' AND c.relpersistence<>'t' AND NOT c.relispartition
                    AND NOT c.relhasrules AND NOT c.relrowsecurity
                    AND pg_catalog.has_schema_privilege(n.oid, 'USAGE')
                    AND pg_catalog.has_table_privilege(c.oid, 'INSERT')
                    AND NOT EXISTS (SELECT FROM pg_catalog.pg_inherits i WHERE i.inhrelid=c.oid OR i.inhparent=c.oid)")
                    .bind(&path[0]).bind(&path[1]).bind(table)
                    .fetch_one(&mut *conn).await.map_err(|_| METADATA)?;
                if path[3] != oid.to_string() {
                    return Err(CHANGED.into());
                }
                type PgColumn = (String, String, bool, Option<String>, bool, bool, bool);
                let rows: Vec<PgColumn> = sqlx::query_as(
                    "SELECT a.attname::text, pg_catalog.format_type(a.atttypid,a.atttypmod),
                    NOT a.attnotnull, pg_catalog.pg_get_expr(d.adbin, d.adrelid),
                    a.attidentity <> '', a.attgenerated <> '',
                    a.attidentity <> 'a' AND a.atttypid IN (16,20,21,23,25,1043)
                    FROM pg_catalog.pg_attribute a
                    LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum
                    WHERE a.attrelid::bigint=$1 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum")
                    .bind(oid).fetch_all(&mut *conn).await.map_err(|_| METADATA)?;
                let columns = rows
                    .into_iter()
                    .map(
                        |(name, ty, nullable, default, identity, generated, writable)| Column {
                            name,
                            ty,
                            nullable,
                            default,
                            identity,
                            generated,
                            postgres: true,
                            writable,
                        },
                    )
                    .collect();
                Ok(Schema {
                    signature: format!("{oid}:{revision}:{primary_key:?}:{session:?}"),
                    columns,
                })
            }
        }
    }

    pub async fn insert(
        &mut self,
        sql: &str,
        columns: &[&Column],
        row: &[CellValue],
    ) -> Result<(), &'static str> {
        let affected = match self {
            Self::Sqlite(db) => {
                let mut q = sqlx::query(AssertSqlSafe(sql.to_owned()));
                for cell in row {
                    q = sqlite::bind_cell(q, cell).map_err(|_| "unsupported binding")?;
                }
                q.execute(db).await.map(|r| r.rows_affected())
            }
            Self::Postgres(db) => {
                let mut q = sqlx::query(AssertSqlSafe(sql.to_owned()));
                for (column, cell) in columns.iter().zip(row) {
                    // SQLx caches the parameter types of the first row. Match
                    // the binary widths used by bind_cell for typed NULLs.
                    q = match (column.ty.as_str(), cell) {
                        ("smallint", CellValue::Integer(n)) => {
                            q.bind(i16::try_from(*n).map_err(|_| "integer overflow")?)
                        }
                        ("integer", CellValue::Integer(n)) => {
                            q.bind(i32::try_from(*n).map_err(|_| "integer overflow")?)
                        }
                        _ => postgres::bind_cell(q, cell, &column.ty)
                            .map_err(|_| "unsupported binding")?,
                    };
                }
                q.execute(db).await.map(|r| r.rows_affected())
            }
        }
        .map_err(|error| {
            if let sqlx::Error::Database(e) = error {
                if e.is_unique_violation() {
                    return "duplicate key";
                }
                if e.is_foreign_key_violation() {
                    return "foreign key violation";
                }
                if e.is_check_violation() {
                    return "check constraint violation";
                }
                if e.kind() == sqlx::error::ErrorKind::NotNullViolation {
                    return "NOT NULL violation";
                }
            }
            "insert rejected or timed out"
        })?;
        if affected == 1 {
            Ok(())
        } else {
            Err("insert did not affect exactly one row")
        }
    }

    pub async fn finish(&mut self, commit: bool) -> Result<(), sqlx::Error> {
        let sql = if commit { "COMMIT" } else { "ROLLBACK" };
        match self {
            Self::Sqlite(conn) => {
                // Once COMMIT starts, cancellation cannot interrupt the receipt.
                // A cancelled statement must not prevent the rollback either.
                conn.lock_handle().await?.remove_progress_handler();
                conn.execute(sql).await.map(|_| ())
            }
            Self::Postgres(conn) => conn.execute(sql).await.map(|_| ()),
        }
    }
}

impl Target {
    fn quoted_table(&self) -> String {
        let path = &self.table.native_path;
        format!(
            "{}.{}",
            quote_identifier(&path[1]),
            quote_identifier(&path[2])
        )
    }
    pub(super) fn insert_sql(&self, columns: &[&Column]) -> String {
        let names = columns
            .iter()
            .map(|c| quote_identifier(&c.name))
            .collect::<Vec<_>>()
            .join(",");
        let params = columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if c.postgres {
                    format!("${}", i + 1)
                } else {
                    "?".into()
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        let verb = if columns[0].postgres {
            "INSERT"
        } else {
            "INSERT OR ABORT"
        };
        format!(
            "{verb} INTO {} ({names}) VALUES ({params})",
            self.quoted_table()
        )
    }
}
