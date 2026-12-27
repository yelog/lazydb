use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    PersistedConsole, PersistedProfileWorkspace, PersistedTab, WorkspaceError, WorkspaceSnapshot,
    WorkspaceStore, tab_id, validate_snapshot,
};
use crate::persistence::mongodb_workspace::{PersistedMongoConsole, PersistedMongoWorkspace};

// This is the last snapshot acknowledged to this editor, not the last merged
// disk image. A later autosave must not interpret another editor's additions
// (which this editor has never displayed) as local deletions.
#[derive(Default)]
pub(crate) struct WorkspaceSession {
    pub(super) sql: WorkspaceSnapshot,
    mongo: PersistedMongoWorkspace,
    notices: Vec<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct SaveFailure {
    pub error: WorkspaceError,
    pub sql_saved: bool,
}

impl From<WorkspaceError> for SaveFailure {
    fn from(error: WorkspaceError) -> Self {
        Self {
            error,
            sql_saved: false,
        }
    }
}

impl WorkspaceSession {
    pub(crate) fn new(sql: WorkspaceSnapshot, mongo: PersistedMongoWorkspace) -> Self {
        Self {
            sql,
            mongo,
            notices: Vec::new(),
        }
    }

    // Retry appends newly readable documents to the current surface. Add
    // those same IDs to the baseline so a subsequent deletion is intentional.
    // Never acknowledge in-memory edits by replacing the baseline wholesale.
    pub(super) fn record_retry(
        &mut self,
        sql: Option<&WorkspaceSnapshot>,
        mongo: Option<&PersistedMongoWorkspace>,
    ) {
        if let Some(sql) = sql {
            self.sql = merge_workspace(
                &WorkspaceSnapshot::default(),
                &self.sql,
                sql,
                &mut Vec::new(),
            );
        }
        if let Some(mongo) = mongo {
            self.mongo = merge_mongo(
                &PersistedMongoWorkspace::default(),
                &self.mongo,
                mongo,
                &mut Vec::new(),
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn save(
        &mut self,
        store: &WorkspaceStore,
        local: WorkspaceSnapshot,
        mongo: PersistedMongoWorkspace,
    ) -> Result<Vec<PathBuf>, WorkspaceError> {
        self.save_active(&mut store.clone(), local, mongo)
            .map_err(|failure| failure.error)
    }

    pub(crate) fn save_active(
        &mut self,
        store: &mut WorkspaceStore,
        local: WorkspaceSnapshot,
        mongo: PersistedMongoWorkspace,
    ) -> Result<Vec<PathBuf>, SaveFailure> {
        if store.status.sql_issue.is_some() && store.status.mongo_issue.is_some() {
            return Ok(Vec::new());
        }
        let _lock = store.wait_for_lock()?;
        // Keep the two durability domains independent even if damage occurs
        // after startup. Advance only the baseline that was actually written.
        let save_sql = store.status.sql_issue.is_none();
        let sql_result = if save_sql {
            self.save_sql(store, local)
        } else {
            Ok(())
        };
        let mongo_result = if store.status.mongo_issue.is_none() {
            self.save_mongo(store, mongo)
        } else {
            Ok(())
        };
        if let Err(error) = &sql_result
            && !error.is_retryable()
        {
            store.status.sql_issue = Some(error.to_string());
        }
        if let Err(error) = &mongo_result
            && !error.is_retryable()
        {
            store.status.mongo_issue = Some(error.to_string());
        }
        sql_result?;
        // Skipping a damaged SQL workspace is never proof that a copy was saved.
        mongo_result.map_err(|error| SaveFailure {
            error,
            sql_saved: save_sql,
        })?;
        Ok(std::mem::take(&mut self.notices))
    }

    pub(super) fn save_sql(
        &mut self,
        store: &WorkspaceStore,
        local: WorkspaceSnapshot,
    ) -> Result<(), WorkspaceError> {
        validate_snapshot(&local)?;
        validate_snapshot(&self.sql)?;
        let disk = store.load()?.unwrap_or_default();
        let mut backups = Vec::new();
        let merged = if disk == self.sql {
            Cow::Borrowed(&local)
        } else if local == self.sql {
            Cow::Borrowed(&disk)
        } else {
            Cow::Owned(merge_workspace(&self.sql, &local, &disk, &mut backups))
        };
        validate_snapshot(&merged)?;
        self.archive(store, backups)?;
        store.save_locked(&merged)?;
        let kept = merged
            .sql
            .iter()
            .chain(&local.sql)
            .map(|(id, _)| *id)
            .collect::<HashSet<_>>();
        for (id, _) in &self.sql.sql {
            if !kept.contains(id) {
                store.delete_locked(*id)?;
            }
        }
        self.sql = local;
        Ok(())
    }

    fn save_mongo(
        &mut self,
        store: &WorkspaceStore,
        mongo: PersistedMongoWorkspace,
    ) -> Result<(), WorkspaceError> {
        if mongo == self.mongo {
            return Ok(());
        }
        mongo.validate()?;
        self.mongo.validate()?;
        let mongo_store = store.mongodb_store();
        let _mongo_lock = mongo_store.lock()?;
        let disk = store.read_mongo()?.unwrap_or_default();
        let mut backups = Vec::new();
        let merged = merge_mongo(&self.mongo, &mongo, &disk, &mut backups);
        self.archive(store, backups)?;
        mongo_store.save_changes(&merged, Some(&disk))?;
        store.mongo_seen.store(true, Ordering::Relaxed);
        self.mongo = mongo;
        Ok(())
    }

    fn archive(
        &mut self,
        store: &WorkspaceStore,
        backups: Vec<Backup>,
    ) -> Result<(), WorkspaceError> {
        for backup in backups {
            let path = backup.persist(store)?;
            if !self.notices.contains(&path) {
                self.notices.push(path);
            }
        }
        Ok(())
    }
}

struct Backup {
    stem: String,
    extension: &'static str,
    text: String,
}

impl WorkspaceStore {
    pub(super) fn backup_manifest(&self, text: String) -> Result<PathBuf, WorkspaceError> {
        Backup {
            stem: "workspace".into(),
            extension: "toml",
            text,
        }
        .persist(self)
    }
}

impl Backup {
    fn persist(&self, store: &WorkspaceStore) -> Result<PathBuf, WorkspaceError> {
        let directory = store
            .manifest
            .parent()
            .unwrap_or(Path::new("."))
            .join("conflicts");
        super::files::check_path(&directory, true)?;
        fs::create_dir_all(&directory)?;
        let digest = Sha256::digest(self.text.as_bytes());
        let path = directory.join(format!("{}-{digest:x}.{}", self.stem, self.extension));
        super::files::check_path(&path, false)?;
        if fs::read(&path).ok().as_deref() == Some(self.text.as_bytes()) {
            return Ok(path);
        }
        super::files::atomic_write(&path, self.text.as_bytes(), true)?;
        Ok(path)
    }
}

fn choose<T: Clone + PartialEq>(base: &T, local: &T, disk: &T) -> T {
    if base == local {
        disk.clone()
    } else {
        local.clone()
    }
}

// Keep local ordering when it changed, appending records added only by the
// other editor. Otherwise retain the latest disk ordering.
fn merge_rows<T>(
    base: &[T],
    local: &[T],
    disk: &[T],
    key: impl Fn(&T) -> Uuid,
    mut merge: impl FnMut(Uuid, Option<&T>, Option<&T>, Option<&T>) -> Option<T>,
) -> Vec<T> {
    let index = |rows: &[T]| {
        rows.iter()
            .enumerate()
            .map(|(i, row)| (key(row), i))
            .collect::<HashMap<_, _>>()
    };
    let old = index(base);
    let own = index(local);
    let latest = index(disk);
    let (first, second) = if base.iter().map(&key).eq(local.iter().map(&key)) {
        (disk, local)
    } else {
        (local, disk)
    };
    let mut seen = HashSet::new();
    first
        .iter()
        .chain(second)
        .filter_map(|row| {
            let id = key(row);
            if !seen.insert(id) {
                return None;
            }
            merge(
                id,
                old.get(&id).map(|i| &base[*i]),
                own.get(&id).map(|i| &local[*i]),
                latest.get(&id).map(|i| &disk[*i]),
            )
        })
        .collect()
}

#[derive(Clone, PartialEq)]
struct Draft<T> {
    id: Uuid,
    metadata: T,
    text: String,
}

fn merge_drafts<T: Clone + PartialEq>(
    base: &[Draft<T>],
    local: &[Draft<T>],
    disk: &[Draft<T>],
    extension: &'static str,
    backups: &mut Vec<Backup>,
) -> Vec<Draft<T>> {
    merge_rows(
        base,
        local,
        disk,
        |row| row.id,
        |id, base, local, disk| {
            if local == base {
                return disk.cloned();
            }
            if disk == base || disk == local {
                return local.cloned();
            }
            let old_text = base.map(|row| &row.text);
            let local_text = local.map(|row| &row.text);
            if let Some(external) = disk
                && Some(&external.text) != old_text
                && local_text != old_text
                && local_text != Some(&external.text)
            {
                backups.push(Backup {
                    stem: id.to_string(),
                    extension,
                    text: external.text.clone(),
                });
            }
            match (base, local, disk) {
                (Some(base), Some(local), Some(disk)) => Some(Draft {
                    id,
                    text: choose(&base.text, &local.text, &disk.text),
                    metadata: choose(&base.metadata, &local.metadata, &disk.metadata),
                }),
                // A deletion in the other editor still applies if only presentation
                // metadata changed here. Locally edited text remains recoverable.
                (Some(base), Some(local), None) if base.text == local.text => None,
                _ => local.cloned(),
            }
        },
    )
}

type ScopedConsole = (Option<Uuid>, PersistedConsole);

fn sql_drafts(snapshot: &WorkspaceSnapshot) -> Vec<Draft<ScopedConsole>> {
    let text = snapshot
        .sql
        .iter()
        .map(|(id, text)| (*id, text))
        .collect::<HashMap<_, _>>();
    snapshot
        .consoles
        .iter()
        .map(|console| (None, console))
        .chain(snapshot.profiles.iter().flat_map(|profile| {
            profile
                .consoles
                .iter()
                .map(|console| (Some(profile.profile_id), console))
        }))
        .map(|(scope, console)| Draft {
            id: console.id,
            metadata: (scope, console.clone()),
            text: text[&console.id].clone(),
        })
        .collect()
}

fn mongo_drafts(snapshot: &PersistedMongoWorkspace) -> Vec<Draft<PersistedMongoConsole>> {
    let text = snapshot
        .commands
        .iter()
        .map(|(id, text)| (*id, text))
        .collect::<HashMap<_, _>>();
    snapshot
        .consoles
        .iter()
        .map(|console| Draft {
            id: console.id,
            metadata: console.clone(),
            text: text[&console.id].clone(),
        })
        .collect()
}

fn merge_mongo(
    base: &PersistedMongoWorkspace,
    local: &PersistedMongoWorkspace,
    disk: &PersistedMongoWorkspace,
    backups: &mut Vec<Backup>,
) -> PersistedMongoWorkspace {
    let drafts = merge_drafts(
        &mongo_drafts(base),
        &mongo_drafts(local),
        &mongo_drafts(disk),
        "mongodb.json",
        backups,
    );
    let (consoles, commands) = drafts
        .into_iter()
        .map(|draft| (draft.metadata, (draft.id, draft.text)))
        .unzip();
    PersistedMongoWorkspace { consoles, commands }
}

fn merge_tabs(
    base: &[PersistedTab],
    local: &[PersistedTab],
    disk: &[PersistedTab],
) -> Vec<PersistedTab> {
    merge_rows(base, local, disk, tab_id, |_, base, local, disk| {
        choose(&base, &local, &disk).cloned()
    })
}

fn retain_console_tabs(tabs: &mut Vec<PersistedTab>, consoles: &[PersistedConsole]) {
    let ids = consoles
        .iter()
        .map(|console| console.id)
        .collect::<HashSet<_>>();
    tabs.retain(
        |tab| !matches!(tab, PersistedTab::Console { console_id } if !ids.contains(console_id)),
    );
}

fn merge_workspace(
    base: &WorkspaceSnapshot,
    local: &WorkspaceSnapshot,
    disk: &WorkspaceSnapshot,
    backups: &mut Vec<Backup>,
) -> WorkspaceSnapshot {
    let drafts = merge_drafts(
        &sql_drafts(base),
        &sql_drafts(local),
        &sql_drafts(disk),
        "sql",
        backups,
    );
    let mut scopes = HashMap::<Option<Uuid>, Vec<PersistedConsole>>::new();
    let mut sql = Vec::new();
    for draft in drafts {
        scopes
            .entry(draft.metadata.0)
            .or_default()
            .push(draft.metadata.1);
        sql.push((draft.id, draft.text));
    }
    let consoles = scopes.remove(&None).unwrap_or_default();
    let mut tabs = merge_tabs(&base.tabs, &local.tabs, &disk.tabs);
    let mut active = Some(choose(
        &base.active_console,
        &local.active_console,
        &disk.active_console,
    ))
    .filter(|id| !id.is_nil());
    // Focus may belong to a profile-scoped tab; resolve it after merging all
    // scopes. Global console tabs still need their orphan references removed.
    retain_console_tabs(&mut tabs, &consoles);
    let profiles = merge_rows(
        &base.profiles,
        &local.profiles,
        &disk.profiles,
        |p| p.profile_id,
        |profile_id, base, local, disk| {
            let consoles = scopes.remove(&Some(profile_id)).unwrap_or_default();
            if consoles.is_empty() && choose(&base, &local, &disk).is_none() {
                return None;
            }
            let mut tabs = merge_tabs(
                base.map_or(&[], |p| &p.tabs[..]),
                local.map_or(&[], |p| &p.tabs[..]),
                disk.map_or(&[], |p| &p.tabs[..]),
            );
            let mut active_tab = choose(
                &base.and_then(|p| p.active_tab),
                &local.and_then(|p| p.active_tab),
                &disk.and_then(|p| p.active_tab),
            );
            retain_console_tabs(&mut tabs, &consoles);
            if active_tab.is_some_and(|id| !tabs.iter().any(|tab| tab_id(tab) == id)) {
                active_tab = tabs.first().map(tab_id);
            }
            Some(PersistedProfileWorkspace {
                profile_id,
                active_tab,
                consoles,
                tabs,
            })
        },
    );
    if active.is_some_and(|id| {
        !tabs
            .iter()
            .chain(profiles.iter().flat_map(|p| p.tabs.iter()))
            .any(|tab| tab_id(tab) == id)
    }) {
        active = tabs.first().map(tab_id);
    }
    let active_profile = choose(
        &base.active_profile,
        &local.active_profile,
        &disk.active_profile,
    )
    .filter(|id| profiles.iter().any(|p| p.profile_id == *id));
    WorkspaceSnapshot {
        active_profile,
        profiles,
        sql,
        consoles,
        tabs,
        active_console: active.unwrap_or_default(),
        recent_targets: choose(
            &base.recent_targets,
            &local.recent_targets,
            &disk.recent_targets,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::transaction::TransactionMode;
    use tempfile::TempDir;

    fn store(root: &Path) -> WorkspaceStore {
        WorkspaceStore::new(root.join("workspace.toml"), root.join("sql"))
    }

    fn sql_doc(id: Uuid, text: &str) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            consoles: vec![PersistedConsole {
                id,
                name: "editor".into(),
                sql_file: format!("{id}.sql").into(),
                target: None,
                transaction_mode: TransactionMode::Auto,
                open: true,
            }],
            sql: vec![(id, text.to_owned())],
            tabs: vec![PersistedTab::Console { console_id: id }],
            active_console: id,
            ..Default::default()
        }
    }

    fn mongo_doc(id: Uuid, text: &str) -> PersistedMongoWorkspace {
        PersistedMongoWorkspace {
            consoles: vec![PersistedMongoConsole {
                id,
                profile_id: Uuid::nil(),
                database: "db".into(),
                command_file: format!("{id}.mongodb.json").into(),
                open: true,
            }],
            commands: vec![(id, text.into())],
        }
    }

    #[test]
    fn startup_skips_damaged_sql_preserves_manifest_and_can_save_again() {
        let temp = TempDir::new().unwrap();
        let mut store = store(temp.path());
        let healthy = Uuid::new_v4();
        let missing = Uuid::new_v4();
        let invalid = Uuid::new_v4();
        let mut snapshot = sql_doc(healthy, "SELECT 1");
        let lost = sql_doc(missing, "missing");
        snapshot.consoles.extend(lost.consoles);
        snapshot.tabs.extend(lost.tabs);
        snapshot.sql.extend(lost.sql);
        snapshot.active_console = missing;
        let damaged = sql_doc(invalid, "invalid");
        let profile = Uuid::new_v4();
        snapshot.profiles.push(PersistedProfileWorkspace {
            profile_id: profile,
            active_tab: Some(invalid),
            consoles: damaged.consoles,
            tabs: damaged.tabs,
        });
        snapshot.sql.extend(damaged.sql);
        store.save(&snapshot).unwrap();
        let mut original = fs::read_to_string(&store.manifest).unwrap();
        original.push_str("# keep the original bytes\n");
        fs::write(&store.manifest, &original).unwrap();
        let missing_file = store.sql_dir.join(format!("{missing}.sql"));
        let invalid_file = store.sql_dir.join(format!("{invalid}.sql"));
        fs::remove_file(&missing_file).unwrap();
        fs::write(&invalid_file, [255]).unwrap();

        let old_window = store.clone();
        let loaded = store.load_session().unwrap();
        let warning = loaded.warning.unwrap();
        assert!(warning.contains(&missing.to_string()));
        assert!(warning.contains(&invalid.to_string()));
        let recovery = store.active_manifest().to_path_buf();
        assert!(warning.contains(recovery.to_str().unwrap()));
        assert_eq!(fs::read_to_string(&store.manifest).unwrap(), original);
        let recovered = loaded.sql.unwrap();
        assert_eq!(recovered.active_console, healthy);
        assert_eq!(recovered.profiles[0].active_tab, None);
        assert!(recovered.profiles[0].tabs.is_empty());
        assert!(recovered.profiles[0].consoles.is_empty());
        assert_eq!(recovered.sql, [(healthy, "SELECT 1".into())]);
        assert_eq!(store.load().unwrap().unwrap(), recovered);

        // An older window may still have the invalidated draft in memory.
        let mut stale = WorkspaceSession::new(snapshot.clone(), Default::default());
        assert!(
            stale
                .save(&old_window, snapshot, Default::default())
                .is_err()
        );
        assert_eq!(fs::read(&invalid_file).unwrap(), [255]);

        let mut app = crate::app::App::new(Vec::new());
        app.restore_workspace(recovered, None);
        assert_eq!(app.editor_text(healthy).unwrap(), "SELECT 1");
        let mut session = WorkspaceSession::new(app.workspace_snapshot(), Default::default());
        app.update(crate::action::Action::ReplaceEditor("SELECT 2".into()));
        app.update(crate::action::Action::NewUnboundConsoleNamed(
            "extra".into(),
        ));
        app.update(crate::action::Action::ReplaceEditor("SELECT 3".into()));
        let extra = app.active_console().id;
        session
            .save(&store, app.workspace_snapshot(), Default::default())
            .unwrap();
        let mut restart = old_window.clone();
        let next = restart.load_session().unwrap();
        assert!(next.warning.unwrap().contains(recovery.to_str().unwrap()));
        let baseline = next.sql.unwrap();
        let sql = &baseline.sql;
        assert!(sql.contains(&(healthy, "SELECT 2".into())));
        assert!(sql.contains(&(extra, "SELECT 3".into())));
        assert_eq!(fs::read_to_string(&store.manifest).unwrap(), original);
        assert!(!missing_file.exists());
        assert_eq!(fs::read(&invalid_file).unwrap(), [255]);

        // Removing a console in recovery must not break the original. A
        // second window retaining that console must not resurrect it either.
        let mut other = WorkspaceSession::new(baseline.clone(), Default::default());
        let remaining = sql_doc(extra, "SELECT 3");
        other.save(&restart, remaining, Default::default()).unwrap();
        session
            .save(&store, app.workspace_snapshot(), Default::default())
            .unwrap();
        assert_eq!(
            store.load().unwrap().unwrap().sql,
            [(extra, "SELECT 3".into())]
        );
        store.delete_sql_file(healthy).unwrap();
        assert_eq!(fs::read_to_string(&store.manifest).unwrap(), original);

        // Partial repair restores the excluded profile draft, but not the
        // healthy draft explicitly deleted in the recovery workspace.
        fs::write(invalid_file, "fixed").unwrap();
        let mut partial = old_window.clone();
        let loaded = partial.load_session().unwrap();
        let warning = loaded.warning.unwrap();
        assert!(warning.contains(&missing.to_string()));
        assert!(!warning.contains(&invalid.to_string()));
        let snapshot = loaded.sql.unwrap();
        assert_eq!(snapshot.profiles[0].profile_id, profile);
        assert_eq!(
            snapshot.profiles[0].tabs,
            [PersistedTab::Console {
                console_id: invalid
            }]
        );
        assert_eq!(
            snapshot.sql,
            [(invalid, "fixed".into()), (extra, "SELECT 3".into())]
        );
        assert_eq!(partial.load().unwrap(), Some(snapshot));
        assert_eq!(fs::read_to_string(&store.manifest).unwrap(), original);

        // Full repair still opens recovery until the user reviews the diff.
        fs::write(missing_file, "restored").unwrap();
        let mut repaired = old_window;
        let loaded = repaired.load_session().unwrap();
        assert!(repaired.recovery.is_some());
        assert!(loaded.warning.unwrap().contains(recovery.to_str().unwrap()));
        let sql = loaded.sql.unwrap().sql;
        assert!(sql.contains(&(missing, "restored".into())));
        assert!(sql.contains(&(invalid, "fixed".into())));
        assert!(!sql.iter().any(|(id, _)| *id == healthy));
        assert!(sql.contains(&(extra, "SELECT 3".into())));
        assert!(recovery.exists());
        assert_eq!(
            fs::read_to_string(store.sql_dir.join(format!("{extra}.sql"))).unwrap(),
            "SELECT 3"
        );
    }

    #[test]
    fn recovery_retries_new_drafts_after_damage_without_losing_other_edits() {
        let temp = TempDir::new().unwrap();
        let mut first = store(temp.path());
        let lost = Uuid::new_v4();
        first.save(&sql_doc(lost, "lost")).unwrap();
        fs::remove_file(first.sql_dir.join(format!("{lost}.sql"))).unwrap();
        let original = fs::read(&first.manifest).unwrap();
        first.load_session().unwrap();
        let extra = Uuid::new_v4();
        let mut draft = sql_doc(extra, "new draft");
        draft.consoles[0].name = "created during recovery".into();
        first.save(&draft).unwrap();
        let mut stale = WorkspaceSession::new(draft.clone(), Default::default());
        let path = first.sql_dir.join(format!("{extra}.sql"));
        fs::write(&path, [255]).unwrap();

        let mut second = store(temp.path());
        let loaded = second.load_session().unwrap();
        assert!(loaded.warning.unwrap().contains(&extra.to_string()));
        let baseline = loaded.sql.unwrap();
        assert!(baseline.sql.is_empty());
        // A stale window must not silently drop a newly unreadable draft.
        assert!(
            stale
                .save(&first, draft.clone(), Default::default())
                .is_err()
        );
        let other = Uuid::new_v4();
        let mut session = WorkspaceSession::new(baseline, Default::default());
        session
            .save(&second, sql_doc(other, "other edit"), Default::default())
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), [255]);

        fs::write(path, "repaired").unwrap();
        let mut restart = store(temp.path());
        let loaded = restart.load_session().unwrap();
        assert!(!loaded.warning.unwrap().contains(&extra.to_string()));
        let recovered = loaded.sql.unwrap();
        assert_eq!(recovered.consoles[1], draft.consoles[0]);
        assert_eq!(recovered.tabs[1], draft.tabs[0]);
        assert_eq!(
            recovered.sql,
            [(other, "other edit".into()), (extra, "repaired".into())]
        );
        assert_eq!(restart.load().unwrap(), Some(recovered));
        assert_eq!(fs::read(&first.manifest).unwrap(), original);
    }

    #[test]
    fn moving_the_active_recovery_manifest_does_not_turn_the_next_save_into_a_deletion() {
        let temp = TempDir::new().unwrap();
        let mut st = store(temp.path());
        let lost = Uuid::new_v4();
        st.save(&sql_doc(lost, "missing")).unwrap();
        fs::remove_file(st.sql_dir.join(format!("{lost}.sql"))).unwrap();
        let original = fs::read(&st.manifest).unwrap();
        let loaded = st.load_session().unwrap().sql.unwrap();
        let mut session = WorkspaceSession::new(loaded.clone(), Default::default());
        let moved = temp.path().join("moved.toml");
        fs::rename(st.active_manifest(), &moved).unwrap();
        assert!(
            session
                .save(&st, loaded.clone(), Default::default())
                .is_err()
        );
        assert!(!st.active_manifest().exists());
        assert_eq!(fs::read(&st.manifest).unwrap(), original);
        fs::rename(moved, st.active_manifest()).unwrap();
        session.save(&st, loaded, Default::default()).unwrap();
    }

    #[test]
    fn changed_original_manifest_never_reuses_an_unrelated_recovery() {
        let temp = TempDir::new().unwrap();
        let mut st = store(temp.path());
        let lost = Uuid::new_v4();
        st.save(&sql_doc(lost, "missing")).unwrap();
        fs::remove_file(st.sql_dir.join(format!("{lost}.sql"))).unwrap();
        let empty = st.load_session().unwrap();
        assert!(empty.sql.unwrap().consoles.is_empty());
        let first = st.active_manifest().to_path_buf();
        let extra = Uuid::new_v4();
        st.save(&sql_doc(extra, "recovery-only")).unwrap();
        let previous = fs::read(&first).unwrap();

        let edited = format!("{}\n# changed\n", fs::read_to_string(&st.manifest).unwrap());
        fs::write(&st.manifest, &edited).unwrap();
        let mut second = store(temp.path());
        assert!(
            second
                .load_session()
                .unwrap()
                .sql
                .unwrap()
                .consoles
                .is_empty()
        );
        assert_ne!(second.active_manifest(), first);
        assert_eq!(fs::read(first).unwrap(), previous);
        assert_eq!(fs::read_to_string(&st.manifest).unwrap(), edited);
    }

    #[test]
    fn two_processes_merge_new_consoles_from_the_same_empty_baseline() {
        const CHILD: &str = "LAZYDB_WORKSPACE_MERGE_TEST_DIR";
        if let Some(dir) = std::env::var_os(CHILD) {
            let st = store(Path::new(&dir));
            let id = Uuid::new_v4();
            WorkspaceSession::default()
                .save(&st, sql_doc(id, "sql"), mongo_doc(id, "mongo"))
                .unwrap();
            return;
        }
        let temp = TempDir::new().unwrap();
        let mut children = (0..2).map(|_| std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","persistence::workspace::merge::tests::two_processes_merge_new_consoles_from_the_same_empty_baseline"])
            .env(CHILD, temp.path()).spawn().unwrap()).collect::<Vec<_>>();
        for child in &mut children {
            assert!(child.wait().unwrap().success());
        }
        let st = store(temp.path());
        let sql = st.load().unwrap().unwrap();
        let mongo = st.mongodb_store().load().unwrap().unwrap();
        assert_eq!(sql.sql.len(), 2);
        assert_eq!(sql.tabs.len(), 2);
        assert_eq!(mongo.commands.len(), 2);
    }

    #[test]
    fn concurrent_same_draft_edits_survive_retries_and_stale_autosaves() {
        let temp = TempDir::new().unwrap();
        let st = store(temp.path());
        let id = Uuid::new_v4();
        let original = sql_doc(id, "original");
        let mongo = mongo_doc(id, "original mongo");
        let mut a = WorkspaceSession::default();
        a.save(&st, original.clone(), mongo.clone()).unwrap();
        let mut b = WorkspaceSession::new(original, mongo);
        let a_sql = sql_doc(id, "first editor");
        let a_mongo = mongo_doc(id, "first mongo");
        a.save(&st, a_sql.clone(), a_mongo.clone()).unwrap();

        // Fail after the SQL portion and conflict recovery copies have landed.
        super::super::files::INTERRUPT
            .set(Some((temp.path().join("mongodb/workspace.toml"), false)));
        let b_sql = sql_doc(id, "second editor");
        let mut b_mongo = mongo_doc(id, "second mongo");
        b_mongo.consoles[0].open = false;
        let error = b.save(&st, b_sql.clone(), b_mongo.clone()).unwrap_err();
        assert!(error.is_retryable());

        let saved = b.save(&st, b_sql, b_mongo).unwrap();
        assert_eq!(saved.len(), 2);
        assert!(
            saved
                .iter()
                .any(|p| fs::read_to_string(p).unwrap() == "first editor")
        );
        assert!(
            saved
                .iter()
                .any(|p| fs::read_to_string(p).unwrap() == "first mongo")
        );
        assert!(a.save(&st, a_sql, a_mongo).unwrap().is_empty());
        assert_eq!(st.load().unwrap().unwrap().sql[0].1, "second editor");
        assert_eq!(
            st.mongodb_store().load().unwrap().unwrap().commands[0].1,
            "second mongo"
        );
        assert_eq!(
            fs::read_dir(temp.path().join("conflicts")).unwrap().count(),
            2
        );
    }

    #[test]
    fn sql_edits_and_unchanged_mongo_documents_keep_their_file_timestamps() {
        let temp = TempDir::new().unwrap();
        let st = store(temp.path());
        let mut session = WorkspaceSession::default();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut mongo = mongo_doc(a, "first");
        let other = mongo_doc(b, "second");
        mongo.consoles.extend(other.consoles);
        mongo.commands.extend(other.commands);
        session
            .save(&st, Default::default(), mongo.clone())
            .unwrap();
        let dir = temp.path().join("mongodb");
        let paths = [
            dir.join("workspace.toml"),
            dir.join(format!("{a}.mongodb.json")),
            dir.join(format!("{b}.mongodb.json")),
        ];
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60);
        for path in &paths {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let sql = sql_doc(Uuid::new_v4(), "sql");
        session.save(&st, sql.clone(), mongo.clone()).unwrap();
        for path in &paths {
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), old);
        }
        mongo.commands[0].1 = "edited first".into();
        session.save(&st, sql, mongo).unwrap();
        assert_eq!(fs::metadata(&paths[0]).unwrap().modified().unwrap(), old);
        assert_eq!(fs::read_to_string(&paths[1]).unwrap(), "edited first");
        assert_eq!(fs::metadata(&paths[2]).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn delete_archives_concurrent_edits_and_stale_save_does_not_resurrect() {
        let temp = TempDir::new().unwrap();
        let st = store(temp.path());
        let id = Uuid::new_v4();
        let first = sql_doc(id, "original");
        let mut a = WorkspaceSession::default();
        a.save(&st, first.clone(), Default::default()).unwrap();
        let mut b = WorkspaceSession::new(first, Default::default());
        let edited = sql_doc(id, "edited");
        a.save(&st, edited.clone(), Default::default()).unwrap();
        let saved = b.save(&st, Default::default(), Default::default()).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(fs::read_to_string(&saved[0]).unwrap(), "edited");
        assert!(!temp.path().join("sql").join(format!("{id}.sql")).exists());
        a.save(&st, edited, Default::default()).unwrap();
        assert!(st.load().unwrap().unwrap().sql.is_empty());
    }
}
