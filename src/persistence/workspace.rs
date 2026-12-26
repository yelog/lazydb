use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

pub(crate) mod files;
mod merge;
pub mod recovery;
use files::{atomic_write, check_path};
pub(crate) use merge::WorkspaceSession;
use recovery::WorkspaceStatus;

use crate::db::catalog::{CatalogId, CatalogKind, QualifiedName};
use crate::model::relation::RelationView;
use crate::model::{execution_target::ExecutionTarget, transaction::TransactionMode};

const WORKSPACE_VERSION: u16 = 5;

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("workspace I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("workspace file is invalid: {0}")]
    Decode(#[from] toml::de::Error),
    #[error("workspace serialization failed: {0}")]
    Encode(#[from] toml::ser::Error),
    #[error("workspace version {found} is not supported; expected {expected}")]
    UnsupportedVersion { found: u16, expected: u16 },
    #[error(transparent)]
    Mongo(#[from] super::mongodb_workspace::MongoWorkspaceError),
    #[error("workspace is already locked by another LazyDB process")]
    Locked,
    #[error("workspace is invalid: {0}")]
    Invalid(String),
}

impl WorkspaceError {
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Io(_)
                | Self::Encode(_)
                | Self::Locked
                | Self::Mongo(super::mongodb_workspace::MongoWorkspaceError::Io(_))
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkspaceFile {
    pub version: u16,
    #[serde(default)]
    pub active_profile: Option<Uuid>,
    #[serde(default)]
    pub profiles: Vec<PersistedProfileWorkspace>,
    #[serde(default)]
    pub active_tab: Option<Uuid>,
    #[serde(default)]
    pub consoles: Vec<PersistedConsole>,
    #[serde(default)]
    pub tabs: Vec<PersistedTab>,
    #[serde(default)]
    pub recent_targets: Vec<ExecutionTarget>,
}

#[derive(Clone, Debug, Deserialize)]
struct LegacyWorkspaceFile {
    #[serde(rename = "version")]
    _version: u16,
    active_console: Uuid,
    consoles: Vec<PersistedConsole>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PersistedConsole {
    pub id: Uuid,
    pub name: String,
    pub sql_file: PathBuf,
    pub target: Option<ExecutionTarget>,
    pub transaction_mode: TransactionMode,
    #[serde(default = "default_open")]
    pub open: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PersistedProfileWorkspace {
    pub profile_id: Uuid,
    pub active_tab: Option<Uuid>,
    pub consoles: Vec<PersistedConsole>,
    pub tabs: Vec<PersistedTab>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PersistedTab {
    Console {
        console_id: Uuid,
    },
    Relation(PersistedRelationTab),
    Dashboard {
        dashboard_id: Uuid,
        #[serde(default)]
        page: crate::model::dashboard::DashboardPage,
        #[serde(default = "default_dashboard_refresh")]
        refresh_enabled: bool,
        #[serde(default)]
        redis_database: Option<u32>,
    },
    RedisBrowser {
        tab_id: Uuid,
        profile_id: Uuid,
        database: u32,
        #[serde(default)]
        pattern: Vec<u8>,
    },
    PrincipalDdl(PersistedPrincipalTab),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PersistedPrincipalTab {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub scope: crate::db::principal::PrincipalScope,
    pub native_id: String,
    #[serde(rename = "principal_kind")]
    pub kind: crate::db::principal::PrincipalKind,
    pub display_name: String,
    pub native_kind: String,
    #[serde(default)]
    pub system: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PersistedRelationTab {
    pub id: Uuid,
    pub object_id: CatalogId,
    pub qualified_name: QualifiedName,
    pub catalog_kind: CatalogKind,
    pub title: String,
    pub view: RelationView,
}

fn default_open() -> bool {
    true
}

fn default_dashboard_refresh() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkspaceSnapshot {
    pub active_profile: Option<Uuid>,
    pub profiles: Vec<PersistedProfileWorkspace>,
    pub sql: Vec<(Uuid, String)>,
    // Kept only until the app snapshot code is migrated in a later task.
    pub active_console: Uuid,
    pub consoles: Vec<PersistedConsole>,
    pub tabs: Vec<PersistedTab>,
    pub recent_targets: Vec<ExecutionTarget>,
}

#[derive(Clone, Debug)]
pub struct WorkspaceStore {
    manifest: PathBuf,
    sql_dir: PathBuf,
    // A recovered session still shares the primary lock and SQL directory.
    recovery: Option<RecoveryManifest>,
    pub(crate) status: WorkspaceStatus,
    // Queue workers and deferred deletions use clones of the same store.
    sql_seen: Arc<AtomicBool>,
    mongo_seen: Arc<AtomicBool>,
    epoch: OnceLock<Option<Uuid>>,
}

#[derive(Clone, Debug)]
struct RecoveryManifest {
    path: PathBuf,
    original_digest: String,
    skipped: Vec<SkippedConsole>,
}

// Keep unreadable drafts separate from the active console list. An absent
// console without a skipped record is a deliberate deletion.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct SkippedConsole {
    profile_id: Option<Uuid>,
    tab_open: bool,
    console: PersistedConsole,
}

#[derive(Deserialize, Serialize)]
struct RecoveryFile {
    #[serde(flatten)]
    workspace: WorkspaceFile,
    #[serde(default)]
    skipped: Vec<SkippedConsole>,
}

impl RecoveryFile {
    fn parse(contents: &str) -> Result<Self, WorkspaceError> {
        let file: Self = toml::from_str(contents)?;
        if file.workspace.version != WORKSPACE_VERSION {
            return Err(WorkspaceError::UnsupportedVersion {
                found: file.workspace.version,
                expected: WORKSPACE_VERSION,
            });
        }
        Ok(file)
    }

    fn restore_skipped(&mut self) {
        for draft in &self.skipped {
            let (consoles, tabs) = if let Some(profile_id) = draft.profile_id {
                let profiles = &mut self.workspace.profiles;
                let index = profiles
                    .iter()
                    .position(|p| p.profile_id == profile_id)
                    .unwrap_or_else(|| {
                        profiles.push(PersistedProfileWorkspace {
                            profile_id,
                            active_tab: None,
                            consoles: Vec::new(),
                            tabs: Vec::new(),
                        });
                        profiles.len() - 1
                    });
                let profile = &mut profiles[index];
                (&mut profile.consoles, &mut profile.tabs)
            } else {
                (&mut self.workspace.consoles, &mut self.workspace.tabs)
            };
            consoles.push(draft.console.clone());
            if draft.tab_open {
                tabs.push(PersistedTab::Console {
                    console_id: draft.console.id,
                });
            }
        }
    }
}

pub(crate) struct LoadedWorkspace {
    pub sql: Option<WorkspaceSnapshot>,
    pub mongo: Option<super::mongodb_workspace::PersistedMongoWorkspace>,
    pub warning: Option<String>,
}

pub struct WorkspaceLock {
    _file: File,
}

fn workspace_lock_error(error: std::io::Error) -> WorkspaceError {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        WorkspaceError::Locked
    } else {
        WorkspaceError::Io(error)
    }
}

fn lock_file(path: &Path) -> std::io::Result<WorkspaceLock> {
    if let Some(parent) = path.parent() {
        check_path(parent, true)?;
        fs::create_dir_all(parent)?;
    }
    check_path(path, false)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().map_err(std::io::Error::from)?;
    Ok(WorkspaceLock { _file: file })
}

pub(super) fn wait_for_file_lock(path: &Path) -> std::io::Result<WorkspaceLock> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match lock_file(path) {
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

impl WorkspaceStore {
    pub fn new(manifest: PathBuf, sql_dir: PathBuf) -> Self {
        Self {
            manifest,
            sql_dir,
            recovery: None,
            status: WorkspaceStatus::default(),
            sql_seen: Arc::default(),
            mongo_seen: Arc::default(),
            epoch: OnceLock::new(),
        }
    }

    pub fn mongodb_store(&self) -> crate::persistence::mongodb_workspace::MongoWorkspaceStore {
        crate::persistence::mongodb_workspace::MongoWorkspaceStore::new(
            self.sql_dir
                .parent()
                .unwrap_or(&self.sql_dir)
                .join("mongodb"),
        )
    }

    pub fn lock(&self) -> Result<WorkspaceLock, WorkspaceError> {
        lock_file(&self.manifest.with_extension("lock")).map_err(workspace_lock_error)
    }

    pub(crate) fn wait_for_lock(&self) -> Result<WorkspaceLock, WorkspaceError> {
        wait_for_file_lock(&self.manifest.with_extension("lock")).map_err(workspace_lock_error)
    }

    fn active_manifest(&self) -> &Path {
        self.recovery
            .as_ref()
            .map_or(&self.manifest, |recovery| &recovery.path)
    }

    pub(crate) fn load_session(&mut self) -> Result<LoadedWorkspace, WorkspaceError> {
        // Retry uses the live store. Keep its recovery binding across lock,
        // primary and recovery read failures until an explicit finish.
        self.status = WorkspaceStatus::default();
        let mut loaded = LoadedWorkspace {
            sql: None,
            mongo: None,
            warning: None,
        };
        let _lock = match self.wait_for_lock() {
            Ok(lock) => lock,
            Err(error) => {
                self.status.sql_issue = Some(error.to_string());
                self.status.mongo_issue = Some(error.to_string());
                loaded.warning = self.status.warning();
                return Ok(loaded);
            }
        };
        match self.load_startup_sql() {
            Ok((sql, warning)) => {
                loaded.sql = sql;
                loaded.warning = warning;
            }
            Err(error) => self.status.sql_issue = Some(error.to_string()),
        }
        let mongo = self.mongodb_store();
        match mongo
            .lock()
            .map_err(WorkspaceError::from)
            .and_then(|_guard| self.read_mongo())
        {
            Ok(snapshot) => loaded.mongo = snapshot,
            Err(error) => self.status.mongo_issue = Some(error.to_string()),
        }
        if let Some(warning) = self.status.warning() {
            loaded.warning = Some(match loaded.warning {
                Some(other) => format!("{warning} {other}"),
                None => warning,
            });
        }
        Ok(loaded)
    }

    fn read_mongo(
        &self,
    ) -> Result<Option<super::mongodb_workspace::PersistedMongoWorkspace>, WorkspaceError> {
        let snapshot = self.mongodb_store().load()?;
        if snapshot.is_some() {
            self.mongo_seen.store(true, Ordering::Relaxed);
        } else if self.mongo_seen.load(Ordering::Relaxed) {
            return Err(WorkspaceError::Invalid(
                "MongoDB manifest disappeared. Restore it and retry.".into(),
            ));
        }
        Ok(snapshot)
    }

    fn original(&self) -> Result<Option<String>, WorkspaceError> {
        check_path(&self.sql_dir, true)?;
        let contents = read_manifest(&self.manifest).inspect_err(|_| {
            // A malformed or unreadable manifest still precludes first run.
            self.sql_seen.store(true, Ordering::Relaxed);
        })?;
        if contents.is_some() {
            self.sql_seen.store(true, Ordering::Relaxed);
        } else if self.sql_seen.load(Ordering::Relaxed)
            || self.sql_dir.try_exists()?
                && fs::read_dir(&self.sql_dir)?.next().transpose()?.is_some()
            || !self.recovery_paths()?.is_empty()
        {
            return Err(WorkspaceError::Invalid(
                "Original manifest missing. Restore it and retry.".into(),
            ));
        }
        Ok(contents)
    }

    fn recovery_paths(&self) -> Result<Vec<PathBuf>, WorkspaceError> {
        let parent = self.manifest.parent().unwrap_or(Path::new("."));
        let prefix = format!(
            "{}.recovery-",
            self.manifest
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
        );
        let mut paths = Vec::new();
        if parent.try_exists()? {
            for entry in fs::read_dir(parent)? {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".toml"))
                {
                    paths.push(entry.path());
                }
            }
        }
        Ok(paths)
    }

    fn recovery_path(&self, digest: &str) -> PathBuf {
        self.manifest
            .with_extension(format!("recovery-{digest}.toml"))
    }

    // Keep the generation across ordinary saves. In particular, returning to
    // identical metadata must not reactivate the retained recovery file.
    fn manifest_epoch(contents: &str) -> Option<Uuid> {
        contents
            .lines()
            .next()?
            .strip_prefix("# lazydb-recovery: ")?
            .parse()
            .ok()
    }

    fn checked_original(&self) -> Result<Option<String>, WorkspaceError> {
        if let Some(issue) = &self.status.sql_issue {
            return Err(WorkspaceError::Invalid(issue.clone()));
        }
        let original = self.original()?;
        if let Some(contents) = &original {
            let digest = format!("{:x}", Sha256::digest(contents.as_bytes()));
            let unchanged = match &self.recovery {
                Some(recovery) => recovery.original_digest == digest,
                None => {
                    *self.epoch.get_or_init(|| Self::manifest_epoch(contents))
                        == Self::manifest_epoch(contents)
                        && read_manifest(&self.recovery_path(&digest))?.is_none()
                }
            };
            if !unchanged {
                return Err(WorkspaceError::Invalid(
                    "Recovery changed in another window. Retry in F2 Workspace Recovery.".into(),
                ));
            }
        }
        Ok(original)
    }

    // Only startup and an explicit retry may change the skipped list.
    fn load_startup_sql(
        &mut self,
    ) -> Result<(Option<WorkspaceSnapshot>, Option<String>), WorkspaceError> {
        let Some(original) = self.original()? else {
            return Ok((None, None));
        };
        let digest = format!("{:x}", Sha256::digest(original.as_bytes()));
        if let Some(active) = &self.recovery
            && active.original_digest != digest
        {
            return Err(WorkspaceError::Invalid(
                "Original manifest changed during recovery. Export edits and reopen the workspace."
                    .into(),
            ));
        }
        let (mut snapshot, mut skipped) = self.parse_workspace(&original, true)?;
        self.epoch = OnceLock::from(Self::manifest_epoch(&original));
        let recovery = self.recovery_path(&digest);
        let display = crate::security::sanitize_terminal_text(&recovery.to_string_lossy());
        let saved = read_manifest(&recovery)?;
        if self.recovery.is_some() && saved.is_none() {
            return Err(WorkspaceError::Invalid(format!(
                "Active recovery manifest missing. Restore {display} and retry or export edits."
            )));
        }
        if skipped.is_empty() && saved.is_none() {
            return Ok((Some(snapshot), None));
        }

        let mut missing = skipped
            .iter()
            .map(|draft| draft.console.id)
            .collect::<BTreeSet<_>>();
        if let Some(saved) = saved {
            let mut file = RecoveryFile::parse(&saved)?;
            file.restore_skipped();
            (snapshot, skipped) = self.load_drafts(file.workspace, true)?;
            if skipped != file.skipped {
                self.backup_manifest(saved)?;
                self.save_manifest(&snapshot, &recovery, &skipped)?;
            }
            missing.extend(skipped.iter().map(|draft| draft.console.id));
        } else {
            self.save_manifest(&snapshot, &recovery, &skipped)?;
        }
        self.status.recovery = Some((snapshot.sql.len(), missing.len()));
        self.recovery = Some(RecoveryManifest {
            path: recovery,
            original_digest: digest,
            skipped,
        });
        let files = missing
            .iter()
            .map(|id| format!("{id}.sql"))
            .collect::<Vec<_>>();
        let drafts = if files.len() == 1 { "draft" } else { "drafts" };
        let warning = if files.is_empty() {
            format!(
                "All drafts are readable. Continuing recovery at {display}. Review differences in F2 Workspace Recovery."
            )
        } else {
            format!(
                "Skipped {} SQL {drafts} (missing or invalid UTF-8). Original manifest unchanged. Saving to {display}. Check {}.",
                files.len(),
                files.join(", ")
            )
        };
        Ok((Some(snapshot), Some(warning)))
    }

    pub fn load(&self) -> Result<Option<WorkspaceSnapshot>, WorkspaceError> {
        let original = self.checked_original()?;
        let contents = match &self.recovery {
            Some(recovery) => read_manifest(&recovery.path)?,
            None => original,
        };
        let Some(contents) = contents else {
            if self.recovery.is_some() {
                return Err(WorkspaceError::Invalid(
                    "The active recovery manifest is missing. Restore it before saving.".into(),
                ));
            }
            return Ok(None);
        };
        if let Some(recovery) = &self.recovery {
            let file = RecoveryFile::parse(&contents)?;
            // A different window may have recovered additional drafts or
            // discovered new damage. Do not overwrite its recovery records.
            if file.skipped != recovery.skipped {
                return Err(WorkspaceError::Invalid(
                    "SQL recovery changed in another window. Reopen the workspace.".into(),
                ));
            }
            return self
                .load_drafts(file.workspace, false)
                .map(|(sql, _)| Some(sql));
        }
        self.parse_workspace(&contents, false)
            .map(|(sql, _)| Some(sql))
    }

    fn parse_workspace(
        &self,
        contents: &str,
        recover: bool,
    ) -> Result<(WorkspaceSnapshot, Vec<SkippedConsole>), WorkspaceError> {
        let version = toml::from_str::<toml::Value>(contents)?
            .get("version")
            .and_then(toml::Value::as_integer)
            .and_then(|version| u16::try_from(version).ok())
            .ok_or_else(|| WorkspaceError::Invalid("workspace version is missing".into()))?;
        let file = if matches!(version, 1 | 2) {
            let mut file: LegacyWorkspaceFile = toml::from_str(contents)?;
            if version == 1 {
                for console in &mut file.consoles {
                    console.open = true;
                }
            }
            WorkspaceFile {
                version,
                active_profile: None,
                active_tab: Some(file.active_console),
                consoles: Vec::new(),
                tabs: Vec::new(),
                profiles: migrate_legacy(file),
                recent_targets: Vec::new(),
            }
        } else if matches!(version, 3 | 4 | WORKSPACE_VERSION) {
            toml::from_str(contents)?
        } else {
            return Err(WorkspaceError::UnsupportedVersion {
                found: version,
                expected: WORKSPACE_VERSION,
            });
        };
        self.load_drafts(file, recover)
    }

    fn load_drafts(
        &self,
        file: WorkspaceFile,
        recover: bool,
    ) -> Result<(WorkspaceSnapshot, Vec<SkippedConsole>), WorkspaceError> {
        check_path(&self.sql_dir, true)?;
        let version = file.version;
        let mut snapshot = WorkspaceSnapshot {
            active_profile: file.active_profile,
            profiles: file.profiles,
            sql: Vec::new(),
            active_console: file.active_tab.unwrap_or_default(),
            consoles: file.consoles,
            tabs: file.tabs,
            recent_targets: file.recent_targets,
        };
        // Never try to repair malformed metadata, including unsafe SQL paths.
        validate_metadata(&snapshot)?;
        let mut records = Vec::new();
        for (profile_id, tabs, console) in snapshot
            .profiles
            .iter()
            .flat_map(|profile| {
                profile
                    .consoles
                    .iter()
                    .map(move |console| (Some(profile.profile_id), &profile.tabs, console))
            })
            .chain(
                snapshot
                    .consoles
                    .iter()
                    .map(|console| (None, &snapshot.tabs, console)),
            )
        {
            let path = self.sql_dir.join(&console.sql_file);
            check_path(&path, false)?;
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error)
                    if version <= 2 && !recover && error.kind() == std::io::ErrorKind::NotFound =>
                {
                    String::new()
                }
                Err(error)
                    if recover
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                        ) =>
                {
                    records.push(SkippedConsole {
                        profile_id,
                        tab_open: tabs.contains(&PersistedTab::Console {
                            console_id: console.id,
                        }),
                        console: console.clone(),
                    });
                    continue;
                }
                Err(error) => {
                    return Err(WorkspaceError::Invalid(format!(
                        "failed to read SQL for console {} from {}: {}",
                        console.id,
                        path.display(),
                        error
                    )));
                }
            };
            snapshot.sql.push((console.id, text));
        }
        if records.is_empty() {
            return Ok((snapshot, records));
        }
        records.sort_by_key(|draft| draft.console.id);
        let skipped = records
            .iter()
            .map(|draft| draft.console.id)
            .collect::<BTreeSet<_>>();
        let keep_tab = |tab: &PersistedTab| !matches!(tab, PersistedTab::Console { console_id } if skipped.contains(console_id));
        snapshot.consoles.retain(|c| !skipped.contains(&c.id));
        snapshot.tabs.retain(keep_tab);
        for profile in &mut snapshot.profiles {
            profile.consoles.retain(|c| !skipped.contains(&c.id));
            profile.tabs.retain(keep_tab);
            if profile.active_tab.is_some_and(|id| skipped.contains(&id)) {
                profile.active_tab = profile.tabs.first().map(tab_id);
            }
        }
        if skipped.contains(&snapshot.active_console) {
            snapshot.active_console = snapshot.tabs.first().map(tab_id).unwrap_or_default();
        }
        validate_snapshot(&snapshot)?;
        Ok((snapshot, records))
    }

    pub fn save(&self, snapshot: &WorkspaceSnapshot) -> Result<(), WorkspaceError> {
        let _lock = self.wait_for_lock()?;
        self.load()?;
        self.save_locked(snapshot)
    }

    fn save_locked(&self, snapshot: &WorkspaceSnapshot) -> Result<(), WorkspaceError> {
        validate_snapshot(snapshot)?;
        if let Some(active) = &self.recovery
            && active
                .skipped
                .iter()
                .any(|draft| snapshot.sql.iter().any(|(id, _)| *id == draft.console.id))
        {
            return Err(WorkspaceError::Invalid(
                "An unreadable draft cannot be overwritten. Retry or export the editor copy."
                    .into(),
            ));
        }
        fs::create_dir_all(&self.sql_dir)?;
        if let Some(parent) = self.manifest.parent() {
            fs::create_dir_all(parent)?;
        }
        for (id, text) in &snapshot.sql {
            let path = self.sql_dir.join(format!("{id}.sql"));
            check_path(&path, false)?;
            match fs::read_to_string(&path) {
                Ok(previous) if previous == *text => continue,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            atomic_write(&path, text.as_bytes(), false)?;
        }
        let skipped = self
            .recovery
            .as_ref()
            .map_or(&[][..], |recovery| recovery.skipped.as_slice());
        self.save_manifest(snapshot, self.active_manifest(), skipped)?;
        self.sql_seen.store(true, Ordering::Relaxed);
        self.epoch.get_or_init(|| None);
        Ok(())
    }

    fn save_manifest(
        &self,
        snapshot: &WorkspaceSnapshot,
        manifest: &Path,
        skipped: &[SkippedConsole],
    ) -> Result<(), WorkspaceError> {
        let file = WorkspaceFile {
            version: WORKSPACE_VERSION,
            active_profile: snapshot.active_profile,
            profiles: snapshot.profiles.clone(),
            active_tab: (snapshot.active_console != Uuid::nil()).then_some(snapshot.active_console),
            consoles: snapshot.consoles.clone(),
            tabs: snapshot.tabs.clone(),
            recent_targets: snapshot.recent_targets.clone(),
        };
        let contents = if skipped.is_empty() {
            toml::to_string_pretty(&file)?
        } else {
            toml::to_string_pretty(&RecoveryFile {
                workspace: file,
                skipped: skipped.to_owned(),
            })?
        };
        let contents = if let Some(Some(epoch)) = self.epoch.get()
            && manifest == self.manifest
        {
            format!("# lazydb-recovery: {epoch}\n{contents}")
        } else {
            contents
        };
        atomic_write(manifest, contents.as_bytes(), false)?;
        Ok(())
    }

    pub fn delete_sql_file(&self, id: Uuid) -> Result<(), WorkspaceError> {
        let _lock = self.wait_for_lock()?;
        self.delete_locked(id)
    }

    fn delete_locked(&self, id: Uuid) -> Result<(), WorkspaceError> {
        if self.status.sql_issue.is_some() {
            return Ok(());
        }
        if self.sql_seen.load(Ordering::Relaxed) || self.manifest.try_exists()? {
            let current = self.load()?;
            if current
                .iter()
                .any(|snapshot| snapshot.sql.iter().any(|(found, _)| *found == id))
            {
                return Ok(());
            }
            if self.recovery.is_some()
                && let Some(original) = self.checked_original()?
            {
                let (snapshot, skipped) = self.parse_workspace(&original, true)?;
                if snapshot.sql.iter().any(|(found, _)| *found == id)
                    || skipped.iter().any(|row| row.console.id == id)
                {
                    return Ok(());
                }
            }
        }
        // A retained recovery can still be the only index of a draft after a
        // return to the original. If in doubt, leave the file in place.
        for path in self.recovery_paths()? {
            if let Some(contents) = read_manifest(&path)? {
                let mut file = RecoveryFile::parse(&contents)?;
                file.restore_skipped();
                if file
                    .workspace
                    .consoles
                    .iter()
                    .chain(
                        file.workspace
                            .profiles
                            .iter()
                            .flat_map(|profile| &profile.consoles),
                    )
                    .any(|row| row.id == id)
                {
                    return Ok(());
                }
            }
        }
        check_path(&self.sql_dir, true)?;
        let path = self.sql_dir.join(format!("{id}.sql"));
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn read_manifest(path: &Path) -> Result<Option<String>, WorkspaceError> {
    check_path(path, false)?;
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn migrate_legacy(file: LegacyWorkspaceFile) -> Vec<PersistedProfileWorkspace> {
    let mut profiles = Vec::<PersistedProfileWorkspace>::new();
    for console in file.consoles {
        let profile_id = console
            .target
            .as_ref()
            .map_or(Uuid::nil(), |target| target.profile_id);
        let profile_index = profiles
            .iter()
            .position(|profile| profile.profile_id == profile_id);
        let profile_index = profile_index.unwrap_or_else(|| {
            profiles.push(PersistedProfileWorkspace {
                profile_id,
                active_tab: None,
                consoles: Vec::new(),
                tabs: Vec::new(),
            });
            profiles.len() - 1
        });
        let profile = &mut profiles[profile_index];
        if console.id == file.active_console && console.open {
            profile.active_tab = Some(console.id);
        }
        if console.open {
            profile.tabs.push(PersistedTab::Console {
                console_id: console.id,
            });
        }
        profile.consoles.push(console);
    }
    profiles
}

fn validate_metadata(
    snapshot: &WorkspaceSnapshot,
) -> Result<std::collections::HashSet<Uuid>, WorkspaceError> {
    let mut profile_ids = std::collections::HashSet::new();
    let mut console_ids = std::collections::HashSet::new();
    let mut tab_ids = std::collections::HashSet::new();
    for profile in &snapshot.profiles {
        if !profile_ids.insert(profile.profile_id) {
            return Err(WorkspaceError::Invalid("duplicate profile ID".into()));
        }
        if profile
            .active_tab
            .is_some_and(|id| !profile.tabs.iter().any(|tab| tab_id(tab) == id))
        {
            return Err(WorkspaceError::Invalid("active tab is not open".into()));
        }
        let profile_console_ids = profile
            .consoles
            .iter()
            .map(|console| console.id)
            .collect::<std::collections::HashSet<_>>();
        for console in &profile.consoles {
            validate_sql_file_path(console)?;
            if !console_ids.insert(console.id) {
                return Err(WorkspaceError::Invalid(format!(
                    "duplicate console ID {} (profile {})",
                    console.id, profile.profile_id
                )));
            }
        }
        let mut open_console_ids = std::collections::HashSet::new();
        for tab in &profile.tabs {
            let id = tab_id(tab);
            match tab {
                PersistedTab::Console { console_id } => {
                    if !profile_console_ids.contains(console_id) {
                        return Err(WorkspaceError::Invalid(
                            "console tab references a missing console".into(),
                        ));
                    }
                    if !open_console_ids.insert(*console_id) {
                        return Err(WorkspaceError::Invalid("duplicate open tab ID".into()));
                    }
                }
                PersistedTab::Relation(relation) => {
                    if console_ids.contains(&relation.id) {
                        return Err(WorkspaceError::Invalid(format!(
                            "relation tab {} duplicates a console ID",
                            relation.id
                        )));
                    }
                    if relation.object_id.profile_id() != profile.profile_id {
                        return Err(WorkspaceError::Invalid(
                            "relation belongs to another profile".into(),
                        ));
                    }
                }
                PersistedTab::Dashboard { dashboard_id, .. } => {
                    if console_ids.contains(dashboard_id) {
                        return Err(WorkspaceError::Invalid(format!(
                            "dashboard tab {dashboard_id} duplicates a console ID"
                        )));
                    }
                }
                PersistedTab::RedisBrowser {
                    tab_id, profile_id, ..
                } => {
                    if *profile_id != profile.profile_id {
                        return Err(WorkspaceError::Invalid(
                            "Redis browser belongs to another profile".into(),
                        ));
                    }
                    if console_ids.contains(tab_id) {
                        return Err(WorkspaceError::Invalid(format!(
                            "Redis browser tab {tab_id} duplicates a console ID"
                        )));
                    }
                }
                PersistedTab::PrincipalDdl(tab) => {
                    if tab.profile_id != profile.profile_id {
                        return Err(WorkspaceError::Invalid(
                            "principal DDL tab belongs to another profile".into(),
                        ));
                    }
                    if console_ids.contains(&tab.id) {
                        return Err(WorkspaceError::Invalid(format!(
                            "principal DDL tab {} duplicates a console ID",
                            tab.id
                        )));
                    }
                }
            }
            if !tab_ids.insert(id) {
                return Err(WorkspaceError::Invalid(format!("duplicate tab ID {id}")));
            }
        }
    }
    for console in &snapshot.consoles {
        validate_sql_file_path(console)?;
        if !console_ids.insert(console.id) {
            return Err(WorkspaceError::Invalid(format!(
                "duplicate console ID {} (global workspace)",
                console.id
            )));
        }
    }
    let mut global_tab_ids = std::collections::HashSet::new();
    for tab in &snapshot.tabs {
        let id = tab_id(tab);
        if !global_tab_ids.insert(id) {
            return Err(WorkspaceError::Invalid("duplicate open tab ID".into()));
        }
        if let PersistedTab::Console { console_id } = tab
            && !snapshot
                .consoles
                .iter()
                .any(|console| console.id == *console_id)
        {
            return Err(WorkspaceError::Invalid(
                "console tab references a missing console".into(),
            ));
        }
    }
    if !snapshot.tabs.is_empty()
        && snapshot.active_console != Uuid::nil()
        && !global_tab_ids.contains(&snapshot.active_console)
        && !tab_ids.contains(&snapshot.active_console)
    {
        return Err(WorkspaceError::Invalid("active tab is not open".into()));
    }
    if snapshot
        .active_profile
        .is_some_and(|id| !profile_ids.contains(&id))
    {
        return Err(WorkspaceError::Invalid("active profile is missing".into()));
    }
    Ok(console_ids)
}

pub fn validate_snapshot(snapshot: &WorkspaceSnapshot) -> Result<(), WorkspaceError> {
    let console_ids = validate_metadata(snapshot)?;
    let mut sql_ids = std::collections::HashSet::new();
    for (id, _) in &snapshot.sql {
        if !sql_ids.insert(*id) {
            return Err(WorkspaceError::Invalid(format!(
                "duplicate SQL entry for console {id}"
            )));
        }
        if !console_ids.contains(id) {
            return Err(WorkspaceError::Invalid(format!(
                "SQL entry names unknown console {id}"
            )));
        }
    }
    if sql_ids.len() != console_ids.len() {
        return Err(WorkspaceError::Invalid(
            "every console must have exactly one SQL entry".into(),
        ));
    }
    Ok(())
}

fn validate_sql_file_path(console: &PersistedConsole) -> Result<(), WorkspaceError> {
    if console.sql_file.as_os_str() != format!("{}.sql", console.id).as_str() {
        return Err(WorkspaceError::Invalid(format!(
            "invalid SQL file for console {}",
            console.id
        )));
    }
    Ok(())
}

pub(crate) fn tab_id(tab: &PersistedTab) -> Uuid {
    match tab {
        PersistedTab::Console { console_id } => *console_id,
        PersistedTab::Relation(relation) => relation.id,
        PersistedTab::Dashboard { dashboard_id, .. } => *dashboard_id,
        PersistedTab::RedisBrowser { tab_id, .. } => *tab_id,
        PersistedTab::PrincipalDdl(tab) => tab.id,
    }
}
