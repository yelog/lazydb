//! TUI-only append workflow. Preview and validation never start a write transaction.
mod drivers;
mod journal;
mod reader;
#[cfg(test)]
mod tests;

use super::{DataJobStore, service::destination_resource};
use crate::{
    agent::policy::{WriteCapability, WritePolicy, write_capability},
    db::{
        DatabaseConnection,
        catalog::{CatalogId, CatalogKind},
        value::CellValue,
    },
    identity::ConnectionIdentity,
    profile::{ConnectionProfile, DatabaseKind},
};
use drivers::Session;
use reader::{Reader, Source};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) const CHANGED: &str =
    "Target, permissions or table definition changed. Review a new preview";
const JOURNAL_ERROR: &str = "Cannot save the CSV task summary. No COMMIT was sent";
const JOURNAL_READ_ERROR: &str = "Cannot verify the previous CSV task summaries";
const DEADLINE: Duration = Duration::from_secs(300);
const MAX_ERRORS: usize = 10;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    pub profile: ConnectionProfile,
    pub table: CatalogId,
    pub connection: ConnectionIdentity,
}
impl Target {
    pub(crate) fn check(&self, policy: WritePolicy) -> Result<(), &'static str> {
        if self.profile.id != self.connection.profile_id
            || self.profile.id != self.table.profile_id()
            || self.table.kind != CatalogKind::Table
        {
            return Err(CHANGED);
        }
        if write_capability(&self.profile, policy) != WriteCapability::Allowed {
            return Err("CSV append is disabled by the write policy or read-only profile");
        }
        let path = &self.table.native_path;
        match (self.profile.kind, path.as_slice()) {
            (DatabaseKind::Sqlite, [db, schema, _])
                if schema == "main"
                    && self.profile.sqlite_path.is_some()
                    && db != ":memory:"
                    && self.profile.database.as_ref() == Some(db) => {}
            (DatabaseKind::Postgres, [_, _, _, oid]) if oid.parse::<u32>().is_ok() => {}
            _ => return Err("Use a file SQLite main table or PostgreSQL ordinary table"),
        }
        if !self.profile.catalog_scope.allows_schema(&path[0], &path[1]) {
            return Err("Table outside the visible catalog scope");
        }
        Ok(())
    }
    fn resource(&self) -> Result<String, String> {
        let db = if self.profile.kind == DatabaseKind::Sqlite {
            self.profile
                .sqlite_path
                .as_ref()
                .ok_or(CHANGED)?
                .canonicalize()
                .map_err(|_| CHANGED)?
                .to_string_lossy()
                .into_owned()
        } else {
            self.table.native_path[0].clone()
        };
        destination_resource(&self.profile, &db).map_err(|_| CHANGED.to_owned())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Nulls {
    #[default]
    Plain,
    BackslashN,
    Empty,
}
impl Nulls {
    fn is_null(self, text: &str) -> bool {
        match self {
            Self::Plain => false,
            Self::BackslashN => text == r"\N",
            Self::Empty => text.is_empty(),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain CSV (empty = text, no NULL)",
            Self::BackslashN => r"LazyDB (bare \N = NULL)",
            Self::Empty => "LazyDB (bare empty = NULL)",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Options {
    pub header: bool,
    pub nulls: Nulls,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Input {
    pub path: PathBuf,
    pub options: Options,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Column {
    pub name: String,
    pub ty: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub generated: bool,
    pub identity: bool,
    postgres: bool,
    writable: bool,
}

impl Column {
    pub fn supported(&self) -> bool {
        !self.generated
            && self.writable
            && (self.postgres
                || matches!(
                    self.ty.trim().to_ascii_lowercase().as_str(),
                    "text"
                        | "varchar"
                        | "integer"
                        | "int"
                        | "bigint"
                        | "smallint"
                        | "int2"
                        | "int4"
                        | "int8"
                ))
    }
    fn convert(&self, input: Option<&str>) -> Result<CellValue, &'static str> {
        let Some(value) = input else {
            return self
                .nullable
                .then_some(CellValue::Null)
                .ok_or("NULL in required column");
        };
        let ty = self.ty.trim().to_ascii_lowercase();
        match ty.as_str() {
            "integer" | "int" | "bigint" | "smallint" | "int2" | "int4" | "int8" => {
                let n = value
                    .parse::<i64>()
                    .map_err(|_| "invalid integer or overflow")?;
                if self.postgres
                    && ((ty == "smallint" && i16::try_from(n).is_err())
                        || (ty == "integer" && i32::try_from(n).is_err()))
                {
                    return Err("integer overflow");
                }
                Ok(CellValue::Integer(n))
            }
            "boolean" => value
                .parse::<bool>()
                .map(CellValue::Boolean)
                .map_err(|_| "expected true or false"),
            _ if self.supported() => {
                if let Some(max) = ty
                    .strip_prefix("character varying(")
                    .and_then(|s| s.strip_suffix(')'))
                    .and_then(|s| s.parse::<usize>().ok())
                    && value.chars().count() > max
                {
                    return Err("text exceeds column width");
                }
                Ok(CellValue::Text(value.to_owned()))
            }
            _ => Err("unsupported type"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Schema {
    signature: String,
    columns: Vec<Column>,
}
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Mapping {
    pub input: Input,
    source: Source,
    schema: Schema,
    pub names: Vec<String>,
    pub samples: Vec<String>,
    pub destinations: Vec<Option<usize>>,
    pub unresolved: usize,
    unresolved_tasks: Vec<Uuid>,
}
impl std::fmt::Debug for Mapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CSV mapping (redacted)")
    }
}
impl Mapping {
    pub fn columns(&self) -> &[Column] {
        &self.schema.columns
    }
    pub fn encoding(&self) -> &'static str {
        if self.source.bom {
            "UTF-8 BOM"
        } else {
            "UTF-8"
        }
    }
    pub fn size(&self) -> u64 {
        self.source.stamp.size
    }
    fn selected(&self) -> Result<Vec<&Column>, String> {
        let mut selected = Vec::new();
        if self.destinations.len() != self.names.len() {
            return Err(CHANGED.into());
        }
        for index in self.destinations.iter().flatten() {
            let c = self.columns().get(*index).ok_or(CHANGED)?;
            if !c.supported() {
                return Err("Generated or unsupported target column".into());
            }
            if selected.contains(&c) {
                return Err("Duplicate target column".into());
            }
            selected.push(c);
        }
        if selected.is_empty() {
            return Err("Map at least one source column".into());
        }
        for (i, c) in self.columns().iter().enumerate() {
            if !c.generated
                && !c.identity
                && !c.nullable
                && c.default.is_none()
                && !selected.contains(&c)
            {
                return Err(format!("Required target column #{} is missing", i + 1));
            }
        }
        Ok(selected)
    }
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Report {
    pub read: usize,
    pub processed: usize,
    pub errors: usize,
    pub examples: Vec<String>,
}
impl Report {
    fn error(&mut self, row: &reader::Record, msg: &str) {
        self.errors += 1;
        if self.examples.len() < MAX_ERRORS {
            self.examples.push(format!(
                "Record {}, lines {}–{}: {msg}",
                self.read, row.start, row.end
            ));
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Plan {
    id: Uuid,
    target: Box<Target>,
    pub mapping: Mapping,
    pub rows: usize,
    #[cfg(test)]
    lose_commit_receipt: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Task {
    Preview(Input),
    Validate(Mapping),
    Append(Plan),
}
#[derive(Clone)]
pub struct Request {
    pub(crate) id: Uuid,
    pub(crate) target: Target,
    pub(crate) policy: WritePolicy,
    pub(crate) task: Task,
}
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CSV request").field(&self.id).finish()
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ResultPage {
    Mapping(Mapping),
    Invalid(Report),
    Confirm(Plan),
    Finished {
        report: Report,
        committed: Option<usize>,
        message: String,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub enum CsvAction {
    Key(crossterm::event::KeyEvent),
    Paste(String),
    Progress(Uuid, usize, usize),
    Done(Uuid, Box<Completion>),
}
#[derive(Clone, Eq, PartialEq)]
pub struct Completion(pub(crate) Result<ResultPage, String>);

impl std::fmt::Debug for Completion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CSV completion")
            .field("ok", &self.0.is_ok())
            .finish()
    }
}

#[derive(Clone)]
struct Stop {
    token: CancellationToken,
    start: Instant,
}
impl Stop {
    fn check(&self) -> Result<(), String> {
        if self.token.is_cancelled() {
            Err("Cancelled".into())
        } else if self.start.elapsed() >= DEADLINE {
            Err("CSV task exceeded 5 minutes".into())
        } else {
            Ok(())
        }
    }
}

fn preview(input: Input, schema: Schema, stop: &Stop) -> Result<Mapping, String> {
    let mut reader = Reader::open(&input.path, None)?;
    let mut names = Vec::new();
    let mut samples = Vec::new();
    let mut rows = 0;
    while let Some(record) = reader.next(input.options, stop)? {
        if names.is_empty() {
            if input.options.header {
                names = record
                    .values
                    .into_iter()
                    .map(Option::unwrap_or_default)
                    .collect();
                continue;
            }
            names = (1..=record.values.len())
                .map(|i| format!("Column {i}"))
                .collect();
        }
        rows += 1;
        if rows > reader::MAX_ROWS {
            return Err("CSV exceeds 100,000 records".into());
        }
        if rows <= 20 {
            let sample = record
                .values
                .into_iter()
                .map(|s| {
                    s.map_or("NULL".into(), |s| {
                        let mut chars = s.chars();
                        let prefix: String = chars.by_ref().take(100).collect();
                        if chars.next().is_some() {
                            format!("{prefix:?}…")
                        } else {
                            format!("{prefix:?}")
                        }
                    })
                })
                .collect::<Vec<_>>()
                .join(" | ");
            samples.push(format!("{rows} · {sample}"));
        }
    }
    if rows == 0 {
        return Err("No data records".into());
    }
    let source = reader.finish(&input.path)?;
    let destinations = names
        .iter()
        .map(|n| {
            if !input.options.header
                || n.is_empty()
                || names.iter().filter(|m| m == &n).count() != 1
            {
                return None;
            }
            schema
                .columns
                .iter()
                .position(|c| c.name == *n && c.supported() && !c.identity)
        })
        .collect();
    Ok(Mapping {
        input,
        source,
        schema,
        names,
        samples,
        destinations,
        unresolved: 0,
        unresolved_tasks: vec![],
    })
}

type Progress = dyn Fn(usize, usize) + Send + Sync;
type Row = (usize, Vec<CellValue>);

fn scan(
    mapping: &Mapping,
    stop: &Stop,
    sink: Option<tokio::sync::mpsc::Sender<Row>>,
    progress: &Progress,
) -> Result<Report, String> {
    mapping.selected()?;
    let mut report = Report::default();
    let mut reader = Reader::open(&mapping.input.path, Some(&mapping.source))?;
    let opts = mapping.input.options;
    if opts.header {
        reader.next(opts, stop)?.ok_or(reader::CHANGED)?;
    }
    while let Some(row) = reader.next(opts, stop)? {
        report.read += 1;
        if report.read > reader::MAX_ROWS {
            return Err("CSV exceeds 100,000 records".into());
        }
        if report.read.is_multiple_of(256) && sink.is_none() {
            progress(report.read, 0);
        }
        if row.values.len() != mapping.names.len() {
            report.error(&row, "column count does not match");
        } else {
            let mut values = Vec::new();
            for (i, target) in mapping.destinations.iter().enumerate() {
                if let Some(index) = target {
                    match mapping.columns()[*index].convert(row.values[i].as_deref()) {
                        Ok(v) => values.push(v),
                        Err(e) => report.error(&row, &format!("column {}: {e}", i + 1)),
                    }
                }
            }
            if let Some(tx) = &sink {
                if report.errors != 0 {
                    return Err(reader::CHANGED.into());
                }
                tx.blocking_send((report.read, values))
                    .map_err(|_| "Write stopped")?;
            }
        }
    }
    if reader.finish(&mapping.input.path)? != mapping.source {
        return Err(reader::CHANGED.into());
    }
    Ok(report)
}

pub(crate) async fn run<F: Future<Output = bool> + Send>(
    request: Request,
    db: DatabaseConnection,
    store: DataJobStore,
    cancel: CancellationToken,
    progress: std::sync::Arc<Progress>,
    still_current: impl Fn() -> F + Send + Sync,
) -> Result<ResultPage, String> {
    let stop = Stop {
        token: cancel,
        start: Instant::now(),
    };
    let target = request.target;
    target.check(request.policy)?;
    stop.check()?;
    if let Task::Append(plan) = request.task {
        if target != *plan.target || plan.rows == 0 {
            return Err(CHANGED.into());
        }
        let _lock = store
            .lock_resource(&target.resource()?)
            .map_err(|_| "Another data task is using this target or task storage is unavailable")?;
        // Another importer may have lost a commit receipt after our preview.
        // Equal row counts can belong to different tasks.
        let (rows, tasks) = journal::unresolved(&store, &target).map_err(|_| JOURNAL_READ_ERROR)?;
        if tasks != plan.mapping.unresolved_tasks || rows != plan.mapping.unresolved {
            return Err("Previous CSV task outcomes changed. Review a new preview".into());
        }
        let _job = store.lock_job(plan.id).map_err(|_| JOURNAL_ERROR)?;
        let mut journal = journal::Journal::start(&store, &plan).map_err(|_| JOURNAL_ERROR)?;
        let mut report = Report::default();
        let mut session = connect(&db, &target, true, &stop).await?;
        let work = async {
            if session.schema(&target).await? != plan.mapping.schema || !still_current().await {
                return Err(CHANGED.to_owned());
            }
            let columns = plan.mapping.selected()?;
            let sql = target.insert_sql(&columns);
            // Bounded backpressure, one prepared INSERT reused by sqlx. Only the
            // transaction owner can commit, after the decoder proves EOF.
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let mapping = plan.mapping.clone();
            let flag = stop.clone();
            let decoder =
                tokio::task::spawn_blocking(move || scan(&mapping, &flag, Some(tx), &|_, _| {}));
            while let Some((record, row)) = rx.recv().await {
                report.read = record;
                stop.check()?;
                session
                    .insert(&sql, &columns, &row)
                    .await
                    .map_err(|e| format!("Record {record}: {e}"))?;
                report.processed += 1;
                if report.processed.is_multiple_of(128) {
                    progress(report.read, report.processed);
                }
            }
            let check = decoder.await.map_err(|_| "CSV reader failed")??;
            if check.errors != 0 || check.read != plan.rows || report.processed != plan.rows {
                return Err(reader::CHANGED.into());
            }
            if !still_current().await {
                return Err(CHANGED.into());
            }
            if let DatabaseConnection::Sqlite(adapter) = &db {
                adapter
                    .csv_options(&target.table.native_path[0], true)
                    .ok_or(CHANGED)?;
            }
            if reader::Stamp::at(&plan.mapping.input.path)? != plan.mapping.source.stamp {
                return Err(reader::CHANGED.into());
            }
            stop.check()?;
            journal
                .save(journal::Status::Committing)
                .map_err(|_| JOURNAL_ERROR)?;
            stop.check()
        };
        let mut outcome = tokio::time::timeout(DEADLINE.saturating_sub(stop.start.elapsed()), work)
            .await
            .unwrap_or_else(|_| Err("CSV task exceeded 5 minutes".into()));
        if outcome.is_ok() {
            let receipt = tokio::time::timeout(Duration::from_secs(15), session.finish(true)).await;
            #[cfg(test)]
            let receipt = if plan.lose_commit_receipt && matches!(receipt, Ok(Ok(()))) {
                Ok(Err(sqlx::Error::Protocol("Lost commit receipt".into())))
            } else {
                receipt
            };
            match receipt {
                Ok(Ok(())) => {
                    let message = if journal.save(journal::Status::Committed).is_ok() {
                        "Append committed. Refresh table data"
                    } else {
                        "Committed, but the task log still needs verification"
                    };
                    return Ok(ResultPage::Finished {
                        report,
                        committed: Some(plan.rows),
                        message: message.into(),
                    });
                }
                Ok(Err(sqlx::Error::Database(error)))
                    if error.is_foreign_key_violation()
                        || error.is_unique_violation()
                        || error.is_check_violation() =>
                {
                    outcome = Err("Commit rejected by a deferred constraint".into());
                }
                // SQLite BUSY and LOCKED (including extended codes) reject
                // COMMIT. Require a successful ROLLBACK before reporting zero.
                Ok(Err(sqlx::Error::Database(error)))
                    if matches!(&session, Session::Sqlite(_))
                        && error
                            .code()
                            .and_then(|code| code.parse::<u32>().ok())
                            .is_some_and(|code| matches!(code & 0xff, 5 | 6)) =>
                {
                    outcome = Err("SQLite rejected COMMIT because the database is busy".into());
                }
                _ => {
                    return Ok(ResultPage::Finished {
                        report,
                        committed: None,
                        message: format!(
                            "Commit outcome unknown. Verify {} rows before starting another task",
                            plan.rows
                        ),
                    });
                }
            }
        }
        let confirmed = matches!(
            tokio::time::timeout(Duration::from_secs(12), session.finish(false)).await,
            Ok(Ok(()))
        );
        let message = outcome.unwrap_err();
        if confirmed {
            let _ = journal.save(journal::Status::RolledBack);
        }
        return Ok(ResultPage::Finished {
            report,
            committed: confirmed.then_some(0),
            message: if confirmed {
                format!("{message}. Rolled back")
            } else {
                format!("{message}. Rollback unconfirmed. Verify the target")
            },
        });
    }
    let mut session = connect(&db, &target, false, &stop).await?;
    let schema = tokio::select! {
        () = stop.token.cancelled() => return Err("Cancelled".into()),
        result = tokio::time::timeout(Duration::from_secs(20), async {
            let schema = session.schema(&target).await?;
            session.finish(false).await.map_err(|_| CHANGED)?;
            Ok::<_,String>(schema)
        }) => result.map_err(|_|"Metadata read timed out")??,
    };
    drop(session);
    match request.task {
        Task::Preview(input) => {
            let mut mapping = tokio::task::spawn_blocking(move || preview(input, schema, &stop))
                .await
                .map_err(|_| "CSV reader failed")??;
            (mapping.unresolved, mapping.unresolved_tasks) =
                journal::unresolved(&store, &target).map_err(|_| JOURNAL_READ_ERROR)?;
            Ok(ResultPage::Mapping(mapping))
        }
        Task::Validate(mapping) => {
            if mapping.schema != schema {
                return Err(CHANGED.into());
            }
            let copy = mapping.clone();
            let report =
                tokio::task::spawn_blocking(move || scan(&copy, &stop, None, progress.as_ref()))
                    .await
                    .map_err(|_| "CSV reader failed")??;
            if report.errors != 0 {
                Ok(ResultPage::Invalid(report))
            } else {
                Ok(ResultPage::Confirm(Plan {
                    id: Uuid::new_v4(),
                    mapping,
                    rows: report.read,
                    #[cfg(test)]
                    lose_commit_receipt: false,
                    target: Box::new(target),
                }))
            }
        }
        Task::Append(_) => unreachable!(),
    }
}
async fn connect(
    db: &DatabaseConnection,
    target: &Target,
    write: bool,
    stop: &Stop,
) -> Result<Session, String> {
    tokio::select! {
        ()=stop.token.cancelled()=>Err("Cancelled".into()),
        result=tokio::time::timeout(Duration::from_secs(15),Session::open(db,target,write,stop))=>result.map_err(|_|"Connection timed out")?,
    }
}
