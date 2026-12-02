use lazydb::persistence::mongodb_workspace::{
    MongoWorkspaceStore, PersistedMongoConsole, PersistedMongoWorkspace,
};
use tempfile::TempDir;
use uuid::Uuid;

#[test]
fn mongo_workspace_restores_static_command_and_target_without_execution_state() {
    let temp = TempDir::new().unwrap();
    let store = MongoWorkspaceStore::new(temp.path().join("mongodb"));
    let id = Uuid::new_v4();
    let profile = Uuid::new_v4();
    let snapshot = PersistedMongoWorkspace {
        consoles: vec![PersistedMongoConsole {
            id,
            profile_id: profile,
            database: "app".into(),
            command_file: format!("{id}.mongodb.json").into(),
            open: true,
        }],
        commands: vec![(id, r#"{"find":"items","filter":{}}"#.into())],
    };
    store.save(&snapshot).unwrap();
    let restored = store.load().unwrap().unwrap();
    assert_eq!(restored, snapshot);
}

#[test]
fn mongo_workspace_rejects_path_traversal_and_removes_deleted_console_file() {
    let temp = TempDir::new().unwrap();
    let store = MongoWorkspaceStore::new(temp.path().join("mongodb"));
    let id = Uuid::new_v4();
    let entry = |command_file: String| PersistedMongoConsole {
        id,
        profile_id: Uuid::new_v4(),
        database: "app".into(),
        command_file: command_file.into(),
        open: true,
    };
    let bad = PersistedMongoWorkspace {
        consoles: vec![entry("../escape.json".into())],
        commands: vec![],
    };
    assert!(store.save(&bad).is_err());
    let good = PersistedMongoWorkspace {
        consoles: vec![entry(format!("{id}.mongodb.json"))],
        commands: vec![(id, "{}".into())],
    };
    store.save(&good).unwrap();
    store
        .save(&PersistedMongoWorkspace {
            consoles: vec![],
            commands: vec![],
        })
        .unwrap();
    assert!(
        !temp
            .path()
            .join("mongodb")
            .join(format!("{id}.mongodb.json"))
            .exists()
    );
}

#[test]
fn closed_mongo_console_keeps_command_file_but_does_not_restore_as_open() {
    let temp = TempDir::new().unwrap();
    let store = MongoWorkspaceStore::new(temp.path().join("mongodb"));
    let id = Uuid::new_v4();
    let snapshot = PersistedMongoWorkspace {
        consoles: vec![PersistedMongoConsole {
            id,
            profile_id: Uuid::new_v4(),
            database: "app".into(),
            command_file: format!("{id}.mongodb.json").into(),
            open: false,
        }],
        commands: vec![(id, r#"{"find":"items"}"#.into())],
    };
    store.save(&snapshot).unwrap();
    let file = temp
        .path()
        .join("mongodb")
        .join(format!("{id}.mongodb.json"));
    assert!(file.exists());
    let restored = store.load().unwrap().unwrap();
    assert_eq!(restored.consoles, snapshot.consoles);
    assert_eq!(restored.commands, snapshot.commands);
}

#[test]
fn closing_or_deleting_one_document_preserves_the_others_and_unrelated_files() {
    let temp = TempDir::new().unwrap();
    let store = MongoWorkspaceStore::new(temp.path().into());
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mut snapshot = PersistedMongoWorkspace::default();
    for (id, text) in [(a, "first draft"), (b, "second draft")] {
        snapshot.consoles.push(PersistedMongoConsole {
            id,
            profile_id: Uuid::nil(),
            database: "db".into(),
            command_file: format!("{id}.mongodb.json").into(),
            open: true,
        });
        snapshot.commands.push((id, text.to_owned()));
    }
    let notes = temp.path().join("notes.json");
    std::fs::write(&notes, "user notes").unwrap();
    store.save(&snapshot).unwrap();
    store.mark_closed(a).unwrap();
    let closed = store.load().unwrap().unwrap();
    assert!(!closed.consoles[0].open);
    assert!(closed.consoles[1].open);
    assert_eq!(closed.commands, snapshot.commands);
    store.delete_console(a).unwrap();
    assert_eq!(
        store.load().unwrap().unwrap().commands,
        [(b, "second draft".to_owned())]
    );
    assert_eq!(std::fs::read_to_string(notes).unwrap(), "user notes");
    // Simulate a prior delete whose manifest rename succeeded before unlink failed.
    let orphan = temp.path().join(format!("{a}.mongodb.json"));
    std::fs::write(&orphan, "first draft").unwrap();
    store.delete_console(a).unwrap();
    assert!(!orphan.exists());
    let mut invalid = snapshot;
    invalid.commands.clear();
    assert!(store.save(&invalid).is_err());
    assert_eq!(store.load().unwrap().unwrap().commands[0].1, "second draft");
}

#[test]
fn tui_close_emits_one_snapshot_and_both_commands_survive_restart() {
    use lazydb::{
        action::{Action, Command},
        app::App,
        profile::import_connection_url,
    };
    let profile = import_connection_url("mongodb://localhost:27017/app", Some("mongo"))
        .unwrap()
        .profile;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mut snapshot = PersistedMongoWorkspace::default();
    for (id, text) in [(a, "first draft"), (b, "second draft")] {
        snapshot.consoles.push(PersistedMongoConsole {
            id,
            profile_id: profile.id,
            database: "app".into(),
            command_file: format!("{id}.mongodb.json").into(),
            open: true,
        });
        snapshot.commands.push((id, text.to_owned()));
    }
    let temp = TempDir::new().unwrap();
    let store = MongoWorkspaceStore::new(temp.path().into());
    store.save(&snapshot).unwrap();
    let mut app = App::new(vec![profile.clone()]);
    app.restore_mongo_workspace(store.load().unwrap().unwrap());
    let commands = app.update(Action::CloseTab(a));
    let [Command::PersistWorkspace { mongo, .. }] = commands.as_slice() else {
        panic!("close did not emit a single workspace save")
    };
    store.save(mongo).unwrap();
    let restored = store.load().unwrap().unwrap();
    for (id, text) in &snapshot.commands {
        assert!(restored.commands.contains(&(*id, text.clone())));
        assert_eq!(
            restored
                .consoles
                .iter()
                .find(|entry| entry.id == *id)
                .unwrap()
                .open,
            *id == b
        );
    }
    let mut restarted = App::new(vec![profile]);
    restarted.restore_mongo_workspace(restored);
    assert!(restarted.tabs.iter().any(|tab| tab.id() == b));
    assert!(restarted.tabs.iter().all(|tab| tab.id() != a));
}
