use super::*;
use crate::persistence::mongodb_workspace::PersistedMongoConsole;
use tempfile::TempDir;

fn store(tmp: &TempDir) -> WorkspaceStore {
    WorkspaceStore::new(tmp.path().join("workspace.toml"), tmp.path().join("sql"))
}

fn sql(drafts: &[(Uuid, &str)]) -> WorkspaceSnapshot {
    let mut result = WorkspaceSnapshot::default();
    for &(id, text) in drafts {
        result.consoles.push(PersistedConsole {
            id,
            name: "same name".into(),
            target: None,
            transaction_mode: TransactionMode::Auto,
            open: true,
            sql_file: format!("{id}.sql").into(),
        });
        result.sql.push((id, text.to_owned()));
        result.tabs.push(PersistedTab::Console { console_id: id });
    }
    result
}

fn mongo(id: Uuid, text: &str) -> PersistedMongoWorkspace {
    PersistedMongoWorkspace {
        consoles: vec![PersistedMongoConsole {
            id,
            profile_id: Uuid::new_v4(),
            database: "example".into(),
            open: true,
            command_file: format!("{id}.mongodb.json").into(),
        }],
        commands: vec![(id, text.to_owned())],
    }
}

fn command(
    st: &mut WorkspaceStore,
    snapshot: &WorkspaceSnapshot,
    request: Request,
) -> Result<Response, WorkspaceError> {
    WorkspaceSession::new(snapshot.clone(), Default::default()).recover(
        st,
        request,
        snapshot.clone(),
        Default::default(),
    )
}

fn damaged(tmp: &TempDir, remove: bool) -> (WorkspaceStore, [Uuid; 3]) {
    let mut st = store(tmp);
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    st.save(&sql(&[(a, "A"), (b, "B")])).unwrap();
    let missing = st.sql_dir.join(format!("{b}.sql"));
    fs::remove_file(&missing).unwrap();
    let initial = st.load_session().unwrap().sql.unwrap();
    let mut session = WorkspaceSession::new(initial, Default::default());
    let mut drafts = sql(&[(c, "C")]);
    if !remove {
        drafts = sql(&[(a, "A edited"), (c, "C")]);
    }
    session
        .save(&st, drafts.clone(), Default::default())
        .unwrap();
    let partial = command(&mut st, &drafts, Request::Preview(Finish::Merge)).unwrap();
    assert!(partial.report.preview.is_none());
    assert!(
        partial
            .report
            .rows
            .iter()
            .any(|r| r.id == b && r.text.is_none())
    );
    fs::write(&missing, "B restored").unwrap();
    (st, [a, b, c])
}

#[test]
fn retry_never_recreates_a_lost_recovery_or_forgets_its_drafts() {
    for repaired in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (mut st, [_, b, c]) = damaged(&tmp, false);
        if !repaired {
            fs::remove_file(st.sql_dir.join(format!("{b}.sql"))).unwrap();
        }
        let original = fs::read(&st.manifest).unwrap();
        let active = st.active_manifest().to_owned();
        let moved = tmp.path().join("moved.toml");
        let mut local = st.load().unwrap().unwrap();
        let mut session = WorkspaceSession::new(local.clone(), Default::default());
        local.sql.iter_mut().find(|(id, _)| *id == c).unwrap().1 = "C unsaved".into();
        let retry = Request::Retry {
            mongo_profiles: Vec::new(),
        };
        fs::rename(&active, &moved).unwrap();

        for _ in 0..2 {
            let response = session
                .recover(&mut st, retry.clone(), local.clone(), Default::default())
                .unwrap();
            assert!(response.sql.is_none() && response.status.sql_issue.is_some());
            assert_eq!(st.active_manifest(), active);
            assert!(
                response
                    .report
                    .rows
                    .iter()
                    .any(|row| row.id == c && row.text.as_deref() == Some("C unsaved"))
            );
            session
                .save_active(&mut st, local.clone(), Default::default())
                .unwrap();
            assert!(!active.exists());
            assert_eq!(fs::read(&st.manifest).unwrap(), original);
            assert_eq!(
                fs::read_to_string(st.sql_dir.join(format!("{c}.sql"))).unwrap(),
                "C"
            );
        }

        fs::rename(moved, &active).unwrap();
        let response = session
            .recover(&mut st, retry, local, Default::default())
            .unwrap();
        let mut restored = response.sql.unwrap();
        assert!(restored.sql.contains(&(c, "C".to_owned())));
        assert_eq!(restored.sql.iter().any(|(id, _)| *id == b), repaired);
        restored.sql.iter_mut().find(|(id, _)| *id == c).unwrap().1 = "C unsaved".into();
        session
            .save_active(&mut st, restored.clone(), Default::default())
            .unwrap();
        assert_eq!(store(&tmp).load_session().unwrap().sql, Some(restored));
    }
}

#[test]
fn retry_and_export_keep_disk_and_editor_copies_when_the_primary_disappears() {
    let tmp = TempDir::new().unwrap();
    let (mut st, [_, _, c]) = damaged(&tmp, false);
    let active = st.active_manifest().to_owned();
    let recovery = fs::read(&active).unwrap();
    let original = tmp.path().join("primary.toml");
    let mut local = st.load().unwrap().unwrap();
    let mut session = WorkspaceSession::new(local.clone(), Default::default());
    local.sql.iter_mut().find(|(id, _)| *id == c).unwrap().1 = "C unsaved".into();
    fs::rename(&st.manifest, &original).unwrap();
    let response = session
        .recover(
            &mut st,
            Request::Retry {
                mongo_profiles: Vec::new(),
            },
            local.clone(),
            Default::default(),
        )
        .unwrap();
    assert!(response.status.sql_issue.is_some() && response.sql.is_none());
    let exported = session
        .recover(
            &mut st,
            Request::Export(tmp.path().to_owned()),
            local.clone(),
            Default::default(),
        )
        .unwrap()
        .export
        .unwrap();
    let copies = fs::read_dir(exported)
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<Vec<_>>();
    assert!(copies.iter().any(|text| text == "C"));
    assert!(copies.iter().any(|text| text == "C unsaved"));
    assert!(!st.manifest.exists());
    assert_eq!(fs::read(&active).unwrap(), recovery);

    // A second failure must not reset the remembered recovery binding.
    fs::rename(original, &st.manifest).unwrap();
    fs::rename(&active, tmp.path().join("moved.toml")).unwrap();
    assert!(
        command(
            &mut st,
            &local,
            Request::Retry {
                mongo_profiles: Vec::new()
            }
        )
        .unwrap()
        .status
        .sql_issue
        .is_some()
    );
    assert!(!active.exists());
}

#[test]
fn recovery_remains_active_after_full_repair_and_requires_a_preview() {
    for remove in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (_, [a, b, c]) = damaged(&tmp, remove);
        let mut st = store(&tmp);
        let original = fs::read(&st.manifest).unwrap();
        let recovered = st.load_session().unwrap().sql.unwrap();
        assert!(st.status.recovery.is_some());
        assert_eq!(recovered.sql.len(), if remove { 2 } else { 3 });
        let preview = command(&mut st, &recovered, Request::Preview(Finish::Merge))
            .unwrap()
            .report;
        assert!(
            preview
                .rows
                .iter()
                .any(|r| r.id == c && r.change == "added")
        );
        assert_eq!(
            preview
                .rows
                .iter()
                .any(|r| r.id == a && r.change.contains("deleted")),
            remove
        );
        assert_eq!(fs::read(&st.manifest).unwrap(), original);
        let (choice, version) = preview.preview.unwrap();
        let stale = st.clone();
        let merged = command(&mut st, &recovered, Request::Confirm(choice, version))
            .unwrap()
            .sql
            .unwrap();
        assert!(merged.sql.contains(&(b, "B restored".to_owned())));
        assert!(merged.sql.contains(&(c, "C".to_owned())));
        assert_eq!(merged.sql.iter().any(|(id, _)| *id == a), !remove);
        assert!(stale.delete_sql_file(c).is_err());
        assert!(stale.save(&WorkspaceSnapshot::default()).is_err());
        assert!(stale.active_manifest().exists());
        assert_eq!(
            fs::read_to_string(st.sql_dir.join(format!("{c}.sql"))).unwrap(),
            "C"
        );
        let mut restart = store(&tmp);
        assert_eq!(restart.load_session().unwrap().sql.unwrap(), merged);
        assert!(restart.status.recovery.is_none());
    }
}

#[test]
fn returning_preserves_shared_bodies_and_does_not_reactivate_the_matching_recovery() {
    let tmp = TempDir::new().unwrap();
    let (_, [a, _, c]) = damaged(&tmp, false);
    let mut st = store(&tmp);
    let recovered = st.load_session().unwrap().sql.unwrap();
    let preview = command(&mut st, &recovered, Request::Preview(Finish::Original))
        .unwrap()
        .report;
    let (choice, version) = preview.preview.unwrap();
    let result = command(&mut st, &recovered, Request::Confirm(choice, version))
        .unwrap()
        .sql
        .unwrap();
    assert!(result.sql.contains(&(a, "A edited".into())));
    assert!(!result.sql.iter().any(|(id, _)| *id == c));
    st.save(&result).unwrap();
    st.delete_sql_file(c).unwrap();
    assert!(st.sql_dir.join(format!("{c}.sql")).exists());
    let mut restart = store(&tmp);
    assert_eq!(restart.load_session().unwrap().sql.unwrap(), result);
    assert!(restart.recovery.is_none());
}

#[test]
fn changed_preview_and_failed_backup_never_publish_the_primary() {
    let tmp = TempDir::new().unwrap();
    let (_, [a, _, _]) = damaged(&tmp, false);
    let mut st = store(&tmp);
    let recovered = st.load_session().unwrap().sql.unwrap();
    let primary = fs::read(&st.manifest).unwrap();
    let (choice, version) = command(&mut st, &recovered, Request::Preview(Finish::Merge))
        .unwrap()
        .report
        .preview
        .unwrap();
    fs::write(st.sql_dir.join(format!("{a}.sql")), "concurrent edit").unwrap();
    assert!(command(&mut st, &recovered, Request::Confirm(choice, version)).is_err());
    let (choice, version) = command(&mut st, &recovered, Request::Preview(Finish::Merge))
        .unwrap()
        .report
        .preview
        .unwrap();
    let backup = tmp
        .path()
        .join("conflicts")
        .join(format!("workspace-{:x}.toml", Sha256::digest(&primary)));
    files::INTERRUPT.set(Some((backup, false)));
    assert!(command(&mut st, &recovered, Request::Confirm(choice, version)).is_err());
    assert_eq!(fs::read(&st.manifest).unwrap(), primary);
    assert!(command(&mut st, &recovered, Request::Confirm(choice, version)).is_ok());
}

#[test]
fn interruption_before_or_after_commit_keeps_a_readable_workspace_and_conflict_copy() {
    for after in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (_, [a, _, _]) = damaged(&tmp, false);
        let mut st = store(&tmp);
        let recovered = st.load_session().unwrap().sql.unwrap();
        let text = "concurrent original";
        let conflict = tmp
            .path()
            .join("conflicts")
            .join(format!("{a}-{:x}.sql", Sha256::digest(text.as_bytes())));
        fs::write(&conflict, text).unwrap();
        let (choice, version) = command(&mut st, &recovered, Request::Preview(Finish::Merge))
            .unwrap()
            .report
            .preview
            .unwrap();
        files::INTERRUPT.set(Some((st.manifest.clone(), after)));
        assert!(command(&mut st, &recovered, Request::Confirm(choice, version)).is_err());
        let mut restart = store(&tmp);
        let mut result = restart.load_session().unwrap().sql.unwrap();
        assert_eq!(restart.recovery.is_none(), after);
        if !after {
            result = command(&mut restart, &result, Request::Confirm(choice, version))
                .unwrap()
                .sql
                .unwrap();
        }
        assert_eq!(result.sql.len(), 4);
        let (id, _) = result.sql.iter().find(|(_, sql)| sql == text).unwrap();
        assert_ne!(*id, a);
        assert!(result.consoles.iter().any(|c| c.id == *id
            && c.target.is_none()
            && c.transaction_mode == TransactionMode::Auto));
        assert_eq!(fs::read_to_string(&conflict).unwrap(), text);
    }
}

#[test]
fn missing_primary_never_becomes_a_new_workspace_even_when_it_was_empty() {
    let tmp = TempDir::new().unwrap();
    let mut st = store(&tmp);
    st.save(&WorkspaceSnapshot::default()).unwrap();
    st.load_session().unwrap();
    fs::remove_file(&st.manifest).unwrap();
    let id = Uuid::new_v4();
    let current = sql(&[(id, "unsaved")]);
    assert!(
        WorkspaceSession::default()
            .save_active(&mut st, current.clone(), Default::default())
            .is_err()
    );
    assert!(st.status.sql_issue.is_some());
    let path = st
        .export(tmp.path(), &current, &Default::default())
        .unwrap();
    assert!(path.join("index.toml").exists());
    assert!(!st.manifest.exists());
    assert!(!st.sql_dir.join(format!("{id}.sql")).exists());
    fs::write(st.sql_dir.join(format!("{id}.sql")), "orphan").unwrap();
    let mut restart = store(&tmp);
    assert!(restart.load_session().unwrap().sql.is_none());
    assert!(restart.status.sql_issue.is_some());
}

#[test]
fn malformed_sides_disable_only_their_own_writes_and_keep_unreferenced_files() {
    let tmp = TempDir::new().unwrap();
    let mut st = store(&tmp);
    let id = Uuid::new_v4();
    let valid = sql(&[(id, "original")]);
    st.save(&valid).unwrap();
    let command = mongo(id, "old");
    st.mongodb_store().save(&command).unwrap();
    let mongo_path = tmp.path().join("mongodb/workspace.toml");
    let mongo_bytes = fs::read(&mongo_path).unwrap();
    let orphan = tmp
        .path()
        .join(format!("mongodb/{}.mongodb.json", Uuid::new_v4()));
    fs::write(&orphan, "orphan").unwrap();
    fs::write(&mongo_path, "invalid").unwrap();
    let loaded = st.load_session().unwrap();
    assert_eq!(loaded.sql, Some(valid.clone()));
    assert!(loaded.mongo.is_none() && st.status.mongo_issue.is_some());
    let edited = sql(&[(id, "saved")]);
    WorkspaceSession::new(valid, Default::default())
        .save_active(&mut st, edited, command.clone())
        .unwrap();
    assert_eq!(fs::read_to_string(&mongo_path).unwrap(), "invalid");
    assert_eq!(st.load().unwrap().unwrap().sql[0].1, "saved");
    fs::write(&mongo_path, &mongo_bytes).unwrap();
    for invalid in [
        "version = 999",
        "invalid",
        "version=5\n[[consoles]]\nsql_file='../escape'",
    ] {
        fs::write(&st.manifest, invalid).unwrap();
        let loaded = st.load_session().unwrap();
        assert!(loaded.sql.is_none() && st.status.sql_issue.is_some());
        let mut updated = loaded.mongo.clone().unwrap();
        updated.commands[0].1.push('!');
        WorkspaceSession::new(Default::default(), loaded.mongo.unwrap())
            .save_active(&mut st, Default::default(), updated.clone())
            .unwrap();
        assert_eq!(st.mongodb_store().load().unwrap(), Some(updated));
        assert_eq!(fs::read_to_string(&st.manifest).unwrap(), invalid);
        assert_eq!(fs::read_to_string(&orphan).unwrap(), "orphan");
    }
}

#[test]
fn a_broken_lock_never_reads_or_rewrites_the_originals() {
    let tmp = TempDir::new().unwrap();
    let mut st = store(&tmp);
    fs::create_dir(st.manifest.with_extension("lock")).unwrap();
    fs::write(&st.manifest, "fixture").unwrap();
    let loaded = st.load_session().unwrap();
    assert!(loaded.sql.is_none() && loaded.mongo.is_none());
    assert!(st.status.sql_issue.is_some() && st.status.mongo_issue.is_some());
    let id = Uuid::new_v4();
    let snapshot = sql(&[(id, "safe")]);
    WorkspaceSession::default()
        .save_active(&mut st, snapshot.clone(), mongo(id, "cmd"))
        .unwrap();
    let dir = st
        .export(tmp.path(), &snapshot, &Default::default())
        .unwrap();
    assert!(dir.join("index.toml").exists());
    assert_eq!(fs::read_to_string(&st.manifest).unwrap(), "fixture");
    assert!(!st.sql_dir.exists() && !tmp.path().join("mongodb").exists());
}

#[cfg(unix)]
#[test]
fn valid_uuid_symlink_and_corrupt_recovery_are_preview_only() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let (first, [a, _, _]) = damaged(&tmp, false);
    let mut st = store(&tmp);
    fs::write(first.active_manifest(), "version = 99").unwrap();
    let loaded = st.load_session().unwrap();
    assert!(loaded.sql.is_none() && st.status.sql_issue.is_some());
    assert!(
        st.inspect(&Default::default(), &Default::default())
            .rows
            .iter()
            .any(|r| r.id == a)
    );
    let secret = tmp.path().join("outside");
    fs::write(&secret, "outside").unwrap();
    let path = st.sql_dir.join(format!("{a}.sql"));
    fs::remove_file(&path).unwrap();
    symlink(&secret, &path).unwrap();
    assert!(st.load_session().unwrap().sql.is_none());
    assert!(
        st.inspect(&Default::default(), &Default::default())
            .rows
            .is_empty()
    );
    assert!(st.save(&Default::default()).is_err());
    assert_eq!(fs::read_to_string(&secret).unwrap(), "outside");
}
