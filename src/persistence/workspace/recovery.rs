use super::*;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkspaceStatus {
    pub sql_issue: Option<String>,
    pub mongo_issue: Option<String>,
    pub recovery: Option<(usize, usize)>,
}

impl WorkspaceStatus {
    pub(crate) fn warning(&self) -> Option<String> {
        let mut issues = Vec::new();
        if let Some(issue) = &self.sql_issue {
            issues.push(format!("SQL drafts in memory only. {issue}"));
        }
        if let Some(issue) = &self.mongo_issue {
            issues.push(format!("MongoDB drafts in memory only. {issue}"));
        }
        (!issues.is_empty()).then(|| {
            format!(
                "{} F2 Workspace Recovery to retry or export.",
                issues.join(" ")
            )
        })
    }
}

use crate::persistence::mongodb_workspace::PersistedMongoWorkspace;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Finish {
    Merge,
    Original,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    Inspect,
    Retry { mongo_profiles: Vec<Uuid> },
    Preview(Finish),
    Confirm(Finish, [u8; 32]),
    Export(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub status: WorkspaceStatus,
    pub report: Report,
    pub sql: Option<WorkspaceSnapshot>,
    pub mongo: Option<PersistedMongoWorkspace>,
    pub export: Option<PathBuf>,
    pub completed: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub rows: Vec<Row>,
    pub manifest: PathBuf,
    pub original: PathBuf,
    pub preview: Option<(Finish, [u8; 32])>,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub id: Uuid,
    pub name: String,
    pub profile: Option<Uuid>,
    pub source: &'static str,
    pub change: String,
    pub path: PathBuf,
    pub text: Option<String>,
    pub mongo: bool,
}

struct Review {
    report: Report,
    original: WorkspaceSnapshot,
    recovered: WorkspaceSnapshot,
    original_text: String,
    recovery_text: String,
}

fn drafts(snapshot: &WorkspaceSnapshot) -> BTreeMap<Uuid, (&PersistedConsole, &String)> {
    let sql = snapshot
        .sql
        .iter()
        .map(|(id, text)| (*id, text))
        .collect::<BTreeMap<_, _>>();
    snapshot
        .consoles
        .iter()
        .chain(snapshot.profiles.iter().flat_map(|p| &p.consoles))
        .filter_map(|console| Some((console.id, (console, *sql.get(&console.id)?))))
        .collect()
}

fn diff(old: &PersistedConsole, new: &PersistedConsole) -> String {
    let mut changes = vec![];
    if old.name != new.name {
        changes.push(format!("renamed {} → {}", old.name, new.name));
    }
    if old.open != new.open {
        changes.push(if new.open { "reopened" } else { "closed" }.to_owned());
    }
    if old.target != new.target {
        let target = |c: &PersistedConsole| {
            c.target.as_ref().map_or_else(
                || "unbound".to_owned(),
                |t| {
                    format!(
                        "{} / {} / {}",
                        t.profile_id,
                        t.database,
                        t.schema.as_deref().unwrap_or_default()
                    )
                },
            )
        };
        changes.push(format!("target {} → {}", target(old), target(new)));
    }
    if old.transaction_mode != new.transaction_mode {
        changes.push("transaction mode changed".to_owned());
    }
    if changes.is_empty() {
        "unchanged".to_owned()
    } else {
        changes.join(", ")
    }
}

impl WorkspaceStore {
    fn row(
        &self,
        console: &PersistedConsole,
        text: Option<String>,
        source: &'static str,
        change: String,
    ) -> Row {
        Row {
            id: console.id,
            name: console.name.clone(),
            profile: console.target.as_ref().map(|t| t.profile_id),
            source,
            change,
            path: self.sql_dir.join(&console.sql_file),
            text,
            mongo: false,
        }
    }

    fn conflicts(&self, rows: &mut Vec<Row>) -> Result<(), WorkspaceError> {
        let directory = self
            .manifest
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("conflicts");
        check_path(&directory, true)?;
        if !directory.try_exists()? {
            return Ok(());
        }
        let mut paths = fs::read_dir(directory)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<Vec<_>, _>>()?;
        paths.sort();
        for path in paths {
            let Some((id, hash)) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|s| s.strip_suffix(".sql"))
                .and_then(|s| s.rsplit_once('-'))
            else {
                continue;
            };
            let Ok(id) = Uuid::parse_str(id) else {
                continue;
            };
            if check_path(&path, false).is_err() {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if format!("{:x}", Sha256::digest(text.as_bytes())) != hash {
                continue;
            }
            let matching = rows.iter().find(|r| r.id == id && !r.mongo);
            if matching.is_some_and(|r| r.text.as_ref() == Some(&text)) {
                continue;
            }
            let keep_both = matching.is_some_and(|r| r.source == "recovery" && r.text.is_some());
            rows.push(Row {
                id,
                name: matching.map_or_else(|| id.to_string(), |r| r.name.clone()),
                profile: matching.and_then(|r| r.profile),
                source: "conflict",
                change: if keep_both {
                    "keep both • new unbound copy"
                } else {
                    "available for manual copy"
                }
                .into(),
                path,
                text: Some(text),
                mongo: false,
            });
        }
        Ok(())
    }

    // Called under the same workspace lock for both preview and commit.
    fn review(&self, choice: Option<Finish>) -> Result<Review, WorkspaceError> {
        let Some(active) = &self.recovery else {
            return Err(WorkspaceError::Invalid(
                "No active SQL recovery. Retry after repairing the workspace.".into(),
            ));
        };
        let original_text = self
            .checked_original()?
            .ok_or_else(|| WorkspaceError::Invalid("Original manifest disappeared".into()))?;
        let recovery_text = read_manifest(&active.path)?
            .ok_or_else(|| WorkspaceError::Invalid("Recovery manifest disappeared".into()))?;
        let (original, skipped) = self.parse_workspace(&original_text, true)?;
        let recovered = self
            .load()?
            .ok_or_else(|| WorkspaceError::Invalid("Missing recovery".into()))?;
        let old = drafts(&original);
        let current = drafts(&recovered);
        let mut rows = Vec::new();
        for (id, (console, text)) in &current {
            let change = match old.get(id) {
                Some((previous, _)) => diff(previous, console),
                None => "added".into(),
            };
            let mut row = self.row(console, Some((*text).clone()), "recovery", change);
            if let Some((previous, _)) = old.get(id) {
                row.profile = previous.target.as_ref().map(|t| t.profile_id);
            }
            rows.push(row);
        }
        for (id, (console, text)) in &old {
            if !current.contains_key(id) && !active.skipped.iter().any(|d| d.console.id == *id) {
                rows.push(self.row(
                    console,
                    Some((*text).clone()),
                    "original",
                    "deleted during recovery".into(),
                ));
            }
        }
        for draft in active.skipped.iter().chain(&skipped) {
            if !rows.iter().any(|row| row.id == draft.console.id) {
                rows.push(self.row(
                    &draft.console,
                    None,
                    "skipped",
                    "missing / invalid UTF-8 • repair file then retry".into(),
                ));
            }
        }
        self.conflicts(&mut rows)?;
        let missing = rows.iter().any(|row| row.text.is_none());
        let mut hasher = Sha256::new();
        hasher.update([u8::from(choice == Some(Finish::Merge))]);
        for contents in [&original_text, &recovery_text] {
            hasher.update(Sha256::digest(contents.as_bytes()));
        }
        for row in &rows {
            hasher.update(row.id.as_bytes());
            if let Some(text) = &row.text {
                hasher.update(Sha256::digest(text.as_bytes()));
            }
        }
        let preview = choice
            .filter(|_| !missing)
            .map(|choice| (choice, hasher.finalize().into()));
        let message = if missing {
            "Missing drafts. Repair files and retry before finishing. Export keeps readable drafts."
        } else {
            "Shared sql/ files. Returning restores metadata only. Both manifests will be backed up."
        };
        Ok(Review {
            report: Report {
                rows,
                manifest: active.path.clone(),
                original: self.manifest.clone(),
                preview,
                message: message.into(),
            },
            original,
            recovered,
            original_text,
            recovery_text,
        })
    }

    fn finish(
        &mut self,
        choice: Finish,
        version: [u8; 32],
    ) -> Result<WorkspaceSnapshot, WorkspaceError> {
        let review = self.review(Some(choice))?;
        if review.report.preview != Some((choice, version)) {
            return Err(WorkspaceError::Invalid(
                "Workspace changed. Preview the differences again.".into(),
            ));
        }
        self.backup_manifest(review.original_text)?;
        self.backup_manifest(review.recovery_text)?;
        let mut result = match choice {
            Finish::Original => review.original,
            Finish::Merge => review.recovered,
        };
        if choice == Finish::Merge {
            // Never overwrite a shared body when resolving a conflict. Any
            // interruption before the manifest commit leaves only new files.
            for row in review
                .report
                .rows
                .iter()
                .filter(|row| row.source == "conflict")
            {
                let Some(text) = &row.text else { continue };
                if !result.sql.iter().any(|(id, _)| *id == row.id) {
                    continue;
                }
                let id = Uuid::new_v4();
                let sql_file: PathBuf = format!("{id}.sql").into();
                atomic_write(&self.sql_dir.join(&sql_file), text.as_bytes(), true)?;
                result.sql.push((id, text.clone()));
                result.consoles.push(PersistedConsole {
                    id,
                    name: format!("{} (conflict)", row.name),
                    sql_file,
                    target: None,
                    transaction_mode: TransactionMode::Auto,
                    open: true,
                });
                result.tabs.push(PersistedTab::Console { console_id: id });
            }
        }
        validate_snapshot(&result)?;
        let mut next = self.clone();
        next.epoch = OnceLock::from(Some(Uuid::new_v4()));
        next.recovery = None;
        next.status.recovery = None;
        next.save_manifest(&result, &self.manifest, &[])?;
        *self = next;
        Ok(result)
    }

    // If either manifest fails, the other can still supply read-only copies
    // under the lock. Never guess which recovery file belongs to this window.
    fn preview_materials(&self, rows: &mut Vec<Row>) {
        let mut append = |source: &'static str,
                          snapshot: WorkspaceSnapshot,
                          skipped: Vec<SkippedConsole>| {
            for (id, (console, text)) in drafts(&snapshot) {
                if !rows.iter().any(|r| r.id == id) {
                    rows.push(self.row(console, Some(text.clone()), source, "preview only".into()));
                }
            }
            for draft in skipped {
                if !rows.iter().any(|r| r.id == draft.console.id) {
                    rows.push(self.row(
                        &draft.console,
                        None,
                        "skipped",
                        "repair then retry".into(),
                    ));
                }
            }
        };
        if let Some(active) = &self.recovery
            && let Ok(Some(contents)) = read_manifest(&active.path)
            && let Ok(mut file) = RecoveryFile::parse(&contents)
        {
            file.restore_skipped();
            if let Ok((snapshot, skipped)) = self.load_drafts(file.workspace, true) {
                append("recovery", snapshot, skipped);
            }
        }
        if let Ok(Some(contents)) = self.original()
            && let Ok((snapshot, skipped)) = self.parse_workspace(&contents, true)
        {
            append("original", snapshot, skipped);
        }
    }

    fn inspect(&self, local: &WorkspaceSnapshot, mongo: &PersistedMongoWorkspace) -> Report {
        let mut report = Report {
            manifest: self.active_manifest().to_owned(),
            original: self.manifest.clone(),
            message: self.status.warning().unwrap_or_else(|| {
                "Readable drafts. Preview a draft before opening an unbound copy.".into()
            }),
            ..Default::default()
        };
        match self.lock() {
            Ok(_guard) => {
                if self.recovery.is_some() && self.status.sql_issue.is_none() {
                    match self.review(None) {
                        Ok(review) => report = review.report,
                        Err(error) => {
                            report.message = error.to_string();
                            self.preview_materials(&mut report.rows);
                        }
                    }
                } else {
                    if self.status.sql_issue.is_some() {
                        self.preview_materials(&mut report.rows);
                    }
                    if let Err(error) = self.conflicts(&mut report.rows) {
                        report.message.push_str(&format!(" {error}"));
                    }
                }
            }
            Err(error) => report.message = format!("{error}. Showing memory drafts only."),
        }
        for (id, (console, text)) in drafts(local) {
            if !report
                .rows
                .iter()
                .any(|r| r.id == id && r.text.as_ref() == Some(text))
            {
                report.rows.push(self.row(
                    console,
                    Some(text.clone()),
                    "editor",
                    "current text".into(),
                ));
            }
        }
        for console in &mongo.consoles {
            report.rows.push(Row {
                id: console.id,
                name: console.database.clone(),
                profile: Some(console.profile_id),
                source: "MongoDB",
                change: "export only".into(),
                path: self
                    .sql_dir
                    .parent()
                    .unwrap_or(&self.sql_dir)
                    .join("mongodb")
                    .join(&console.command_file),
                text: mongo
                    .commands
                    .iter()
                    .find(|(id, _)| *id == console.id)
                    .map(|(_, text)| text.clone()),
                mongo: true,
            });
        }
        report
    }

    fn export(
        &self,
        directory: &Path,
        local: &WorkspaceSnapshot,
        mongo: &PersistedMongoWorkspace,
    ) -> Result<PathBuf, WorkspaceError> {
        // Export must work without the workspace lock. In that case inspect()
        // returns only editor buffers. Never reuse a caller-provided filename.
        check_path(directory, true)?;
        let report = self.inspect(local, mongo);
        let dir = tempfile::Builder::new()
            .prefix("lazydb-drafts-")
            .tempdir_in(directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        }
        let mut index = BTreeMap::new();
        for row in report.rows {
            let Some(text) = row.text else { continue };
            let ext = if row.mongo { "mongodb.json" } else { "sql" };
            let filename = format!("{}.{ext}", Uuid::new_v4());
            atomic_write(&dir.path().join(&filename), text.as_bytes(), true)?;
            index.insert(
                filename,
                format!("{} • {} • {}", row.name, row.id, row.source),
            );
        }
        if index.is_empty() {
            return Err(WorkspaceError::Invalid(
                "No readable drafts to export".into(),
            ));
        }
        atomic_write(
            &dir.path().join("index.toml"),
            toml::to_string_pretty(&index)?.as_bytes(),
            true,
        )?;
        files::sync_dir(directory)?;
        Ok(dir.keep())
    }
}

impl WorkspaceSession {
    pub(crate) fn recover(
        &mut self,
        store: &mut WorkspaceStore,
        request: Request,
        local: WorkspaceSnapshot,
        mongo: PersistedMongoWorkspace,
    ) -> Result<Response, WorkspaceError> {
        let mut response = Response {
            status: store.status.clone(),
            report: Report::default(),
            sql: None,
            mongo: None,
            export: None,
            completed: false,
        };
        match request {
            Request::Inspect => response.report = store.inspect(&local, &mongo),
            Request::Retry { mongo_profiles } => {
                let mut loaded = store.load_session()?;
                response.report = store.inspect(&local, &mongo);
                // A profile unavailable to the app must remain foreign to
                // the save baseline. Absence from the UI is not a deletion.
                if let Some(drafts) = &mut loaded.mongo {
                    drafts
                        .consoles
                        .retain(|c| mongo_profiles.contains(&c.profile_id));
                    drafts
                        .commands
                        .retain(|(id, _)| drafts.consoles.iter().any(|c| c.id == *id));
                }
                self.record_retry(loaded.sql.as_ref(), loaded.mongo.as_ref());
                response.sql = loaded.sql;
                response.mongo = loaded.mongo;
            }
            Request::Preview(choice) => {
                let _lock = store.wait_for_lock()?;
                if store.recovery.is_some() && local != self.sql {
                    self.save_sql(store, local)?;
                }
                response.report = store.review(Some(choice))?.report;
            }
            Request::Confirm(choice, version) => {
                let _lock = store.wait_for_lock()?;
                if local != self.sql {
                    return Err(WorkspaceError::Invalid(
                        "Editors changed. Preview again.".into(),
                    ));
                }
                let result = store.finish(choice, version)?;
                self.sql = result.clone();
                response.sql = Some(result);
                response.completed = true;
            }
            Request::Export(directory) => {
                response.export = Some(store.export(&directory, &local, &mongo)?)
            }
        }
        response.status = store.status.clone();
        Ok(response)
    }
}

#[cfg(test)]
mod tests;
