use tempfile::TempDir;
use uuid::Uuid;

use lazydb::{
    action::Action,
    app::App,
    db::catalog::{CatalogId, CatalogKind, QualifiedName},
    model::execution_target::ExecutionTarget,
    model::relation::RelationView,
    model::transaction::TransactionMode,
    persistence::workspace::{
        PersistedConsole, PersistedPrincipalTab, PersistedProfileWorkspace, PersistedRelationTab,
        PersistedTab, WorkspaceError, WorkspaceSnapshot, WorkspaceStore,
    },
};

#[test]
fn principal_ddl_tab_serialization_keeps_discriminator_and_principal_kind_distinct() {
    let tab = PersistedTab::PrincipalDdl(PersistedPrincipalTab {
        id: Uuid::new_v4(),
        profile_id: Uuid::new_v4(),
        scope: lazydb::db::principal::PrincipalScope::Cluster,
        native_id: "16392".into(),
        kind: lazydb::db::principal::PrincipalKind::User,
        display_name: "app_user".into(),
        native_kind: "login_role".into(),
        system: false,
    });

    let encoded = toml::to_string(&tab).unwrap();
    assert!(encoded.contains("kind = \"principal_ddl\""));
    assert!(encoded.contains("principal_kind = \"User\""));
    assert_eq!(
        encoded
            .lines()
            .filter(|line| line.starts_with("kind = "))
            .count(),
        1
    );
    assert_eq!(toml::from_str::<PersistedTab>(&encoded).unwrap(), tab);
}

#[test]
fn empty_app_workspace_snapshot_is_persistable() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(
        temp.path().join("state/workspace.toml"),
        temp.path().join("state/sql"),
    );
    let app = App::new(Vec::new());

    store
        .save(&app.workspace_snapshot())
        .expect("an empty app must be able to save its workspace");
}

#[test]
fn empty_app_snapshot_does_not_persist_its_placeholder_console() {
    let app = App::new(Vec::new());
    let snapshot = app.workspace_snapshot();

    assert!(snapshot.profiles.is_empty());
    assert!(snapshot.consoles.is_empty());
    assert!(snapshot.sql.is_empty());
}

#[test]
fn edited_unbound_console_round_trips_without_acquiring_a_profile_target() {
    let profile = lazydb::profile::import_connection_url(":memory:", Some("configured"))
        .unwrap()
        .profile;
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let mut app = App::new(vec![profile.clone()]);

    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 42".into()));
    let console_id = app.active_console().id;
    let snapshot = app.workspace_snapshot();

    assert!(snapshot.profiles.is_empty());
    assert_eq!(snapshot.consoles.len(), 1);
    assert_eq!(snapshot.consoles[0].id, console_id);
    assert!(snapshot.consoles[0].target.is_none());
    store.save(&snapshot).unwrap();

    let restored_snapshot = store.load().unwrap().unwrap();
    let mut restored = App::new(vec![profile]);
    restored.restore_workspace(restored_snapshot, None);

    assert_eq!(restored.editor_text(console_id).unwrap(), "SELECT 42");
    assert_eq!(restored.sql_editors.len(), 1);
    assert!(restored.sql_editors[0].execution_target.is_none());
    assert!(
        restored
            .active_console_opt()
            .unwrap()
            .execution_target
            .is_none()
    );
}

#[test]
fn restoring_a_profile_keeps_top_level_unbound_console_documents() {
    let profile = lazydb::profile::import_connection_url(":memory:", Some("configured"))
        .unwrap()
        .profile;
    let bound_id = Uuid::new_v4();
    let unbound_id = Uuid::new_v4();
    let bound_target = ExecutionTarget::from_profile(&profile);
    let snapshot = WorkspaceSnapshot {
        active_profile: Some(profile.id),
        profiles: vec![PersistedProfileWorkspace {
            profile_id: profile.id,
            active_tab: Some(bound_id),
            consoles: vec![PersistedConsole {
                id: bound_id,
                name: "bound".into(),
                sql_file: format!("{bound_id}.sql").into(),
                target: Some(bound_target),
                transaction_mode: TransactionMode::Auto,
                open: true,
            }],
            tabs: vec![PersistedTab::Console {
                console_id: bound_id,
            }],
        }],
        sql: vec![
            (bound_id, "SELECT bound".into()),
            (unbound_id, "SELECT unbound".into()),
        ],
        active_console: unbound_id,
        consoles: vec![PersistedConsole {
            id: unbound_id,
            name: "unbound".into(),
            sql_file: format!("{unbound_id}.sql").into(),
            target: None,
            transaction_mode: TransactionMode::Auto,
            open: true,
        }],
        tabs: vec![PersistedTab::Console {
            console_id: unbound_id,
        }],
        recent_targets: Vec::new(),
    };
    let mut app = App::new(vec![profile]);

    app.restore_workspace(snapshot, None);

    assert_eq!(app.sql_editors.len(), 2);
    assert_eq!(app.editor_text(bound_id).unwrap(), "SELECT bound");
    assert_eq!(app.editor_text(unbound_id).unwrap(), "SELECT unbound");
    assert!(
        app.sql_editors
            .iter()
            .find(|record| record.id == unbound_id)
            .is_some_and(|record| record.execution_target.is_none())
    );
}

#[test]
fn workspace_v3_round_trip_restores_two_profile_workspaces_and_durable_state() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(
        temp.path().join("state/workspace.toml"),
        temp.path().join("state/sql"),
    );
    let profile_a = Uuid::new_v4();
    let profile_b = Uuid::new_v4();
    let console_a = Uuid::new_v4();
    let hidden_console_a = Uuid::new_v4();
    let relation_b = Uuid::new_v4();
    let console_b = Uuid::new_v4();
    let snapshot = WorkspaceSnapshot {
        recent_targets: Vec::new(),
        active_profile: Some(profile_b),
        profiles: vec![
            PersistedProfileWorkspace {
                profile_id: profile_a,
                active_tab: Some(relation_b),
                consoles: vec![
                    console(profile_a, console_a, "a", true),
                    console(profile_a, hidden_console_a, "hidden", false),
                ],
                tabs: vec![
                    PersistedTab::Console {
                        console_id: console_a,
                    },
                    PersistedTab::Relation(PersistedRelationTab {
                        id: relation_b,
                        object_id: CatalogId::new(
                            profile_a,
                            CatalogKind::Table,
                            ["public", "users"],
                        ),
                        qualified_name: QualifiedName {
                            database: Some("app".into()),
                            schema: Some("public".into()),
                            object: "users".into(),
                        },
                        catalog_kind: CatalogKind::Table,
                        title: "users".into(),
                        view: RelationView::Ddl,
                    }),
                ],
            },
            PersistedProfileWorkspace {
                profile_id: profile_b,
                active_tab: Some(console_b),
                consoles: vec![console(profile_b, console_b, "b", true)],
                tabs: vec![PersistedTab::Console {
                    console_id: console_b,
                }],
            },
        ],
        sql: vec![
            (console_a, "select from_a;".into()),
            (hidden_console_a, "select hidden;".into()),
            (console_b, "select from_b;".into()),
        ],
        active_console: Uuid::nil(),
        consoles: Vec::new(),
        tabs: Vec::new(),
    };
    store.save(&snapshot).unwrap();
    let restored = store.load().unwrap().unwrap();
    assert_eq!(restored.active_profile, Some(profile_b));
    assert_eq!(restored.profiles.len(), 2);
    assert_eq!(restored.profiles[0].tabs[1], snapshot.profiles[0].tabs[1]);
    assert!(!restored.profiles[0].consoles[1].open);
    assert_eq!(restored.sql, snapshot.sql);
    let manifest = std::fs::read_to_string(temp.path().join("state/workspace.toml")).unwrap();
    for transient in ["outcome", "transaction_state", "rows", "edit", "generation"] {
        assert!(
            !manifest.contains(transient),
            "found transient field {transient}"
        );
    }
}

#[test]
fn workspace_round_trip_preserves_open_and_closed_console_sql_and_names() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let profile_id = Uuid::new_v4();
    let open_id = Uuid::new_v4();
    let closed_id = Uuid::new_v4();
    let snapshot = WorkspaceSnapshot {
        recent_targets: Vec::new(),
        active_profile: Some(profile_id),
        profiles: vec![PersistedProfileWorkspace {
            profile_id,
            active_tab: Some(open_id),
            consoles: vec![
                console(profile_id, open_id, "renamed open", true),
                console(profile_id, closed_id, "renamed closed", false),
            ],
            tabs: vec![PersistedTab::Console {
                console_id: open_id,
            }],
        }],
        sql: vec![
            (open_id, "select open;".into()),
            (closed_id, "select closed;".into()),
        ],
        active_console: Uuid::nil(),
        consoles: Vec::new(),
        tabs: Vec::new(),
    };

    store.save(&snapshot).unwrap();
    let restored = store.load().unwrap().unwrap();
    let consoles = &restored.profiles[0].consoles;

    assert_eq!(consoles[0].name, "renamed open");
    assert!(consoles[0].open);
    assert_eq!(consoles[1].name, "renamed closed");
    assert!(!consoles[1].open);
    assert_eq!(restored.sql, snapshot.sql);
}

#[test]
fn saving_an_unchanged_sql_document_does_not_rewrite_its_file() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let profile_id = Uuid::new_v4();
    let console_id = Uuid::new_v4();
    let snapshot = WorkspaceSnapshot {
        recent_targets: Vec::new(),
        active_profile: Some(profile_id),
        profiles: vec![PersistedProfileWorkspace {
            profile_id,
            active_tab: Some(console_id),
            consoles: vec![console(profile_id, console_id, "console", true)],
            tabs: vec![PersistedTab::Console { console_id }],
        }],
        sql: vec![(console_id, "select 1;".into())],
        active_console: Uuid::nil(),
        consoles: Vec::new(),
        tabs: Vec::new(),
    };

    store.save(&snapshot).unwrap();
    let path = temp.path().join("sql").join(format!("{console_id}.sql"));
    let first_modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    store.save(&snapshot).unwrap();
    let second_modified = std::fs::metadata(path).unwrap().modified().unwrap();

    assert_eq!(first_modified, second_modified);
}

#[test]
fn missing_workspace_is_empty_and_unsupported_version_is_rejected() {
    let temp = TempDir::new().unwrap();
    let manifest = temp.path().join("workspace.toml");
    let store = WorkspaceStore::new(manifest.clone(), temp.path().join("sql"));
    assert!(store.load().unwrap().is_none());
    std::fs::write(
        &manifest,
        "version = 99\nactive_profile = \"00000000-0000-0000-0000-000000000000\"\nprofiles = []\n",
    )
    .unwrap();
    assert!(matches!(
        store.load(),
        Err(lazydb::persistence::workspace::WorkspaceError::UnsupportedVersion { .. })
    ));
}

#[test]
fn workspace_v5_round_trip_persists_global_consoles_tabs_and_active_tab() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let profile_id = Uuid::new_v4();
    let console_id = Uuid::new_v4();
    let snapshot = WorkspaceSnapshot {
        active_profile: None,
        profiles: Vec::new(),
        sql: vec![(console_id, "select global;".into())],
        active_console: console_id,
        consoles: vec![console(profile_id, console_id, "global", true)],
        tabs: vec![PersistedTab::Console { console_id }],
        recent_targets: Vec::new(),
    };

    store.save(&snapshot).unwrap();
    let manifest = std::fs::read_to_string(temp.path().join("workspace.toml")).unwrap();
    assert!(manifest.contains("version = 5"));
    assert!(manifest.contains("active_tab"));
    assert!(manifest.contains("[[consoles]]"));
    assert!(manifest.contains("[[tabs]]"));

    let restored = store.load().unwrap().unwrap();
    assert_eq!(restored.active_console, console_id);
    assert_eq!(restored.consoles, snapshot.consoles);
    assert_eq!(restored.tabs, snapshot.tabs);
    assert_eq!(restored.sql, snapshot.sql);
}

#[test]
fn workspace_v4_load_migrates_missing_global_fields_to_empty() {
    let temp = TempDir::new().unwrap();
    let manifest = temp.path().join("workspace.toml");
    let store = WorkspaceStore::new(manifest.clone(), temp.path().join("sql"));
    std::fs::write(&manifest, "version = 4\nprofiles = []\n").unwrap();

    let restored = store.load().unwrap().unwrap();
    assert_eq!(restored.active_console, Uuid::nil());
    assert!(restored.consoles.is_empty());
    assert!(restored.tabs.is_empty());
}

#[test]
fn loading_a_workspace_with_duplicate_console_ids_reports_the_id() {
    let temp = TempDir::new().unwrap();
    let manifest = temp.path().join("workspace.toml");
    let id = Uuid::new_v4();
    let store = WorkspaceStore::new(manifest.clone(), temp.path().join("sql"));
    std::fs::write(
        &manifest,
        format!(
            "version = 5\n\n[[consoles]]\nid = \"{id}\"\nname = \"first\"\nsql_file = \"{id}.sql\"\ntransaction_mode = \"auto\"\n\n[[consoles]]\nid = \"{id}\"\nname = \"second\"\nsql_file = \"{id}.sql\"\ntransaction_mode = \"auto\"\n"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(temp.path().join("sql")).unwrap();
    std::fs::write(
        temp.path().join("sql").join(format!("{id}.sql")),
        "select 1",
    )
    .unwrap();

    assert!(matches!(
        store.load(),
        Err(WorkspaceError::Invalid(message))
            if message.contains("duplicate console ID") && message.contains(&id.to_string())
    ));
}

#[test]
fn loading_a_workspace_with_a_path_traversal_sql_file_is_rejected() {
    let temp = TempDir::new().unwrap();
    let manifest = temp.path().join("workspace.toml");
    let id = Uuid::new_v4();
    let store = WorkspaceStore::new(manifest.clone(), temp.path().join("sql"));
    std::fs::write(
        &manifest,
        format!(
            "version = 5\n\n[[consoles]]\nid = \"{id}\"\nname = \"unsafe\"\nsql_file = \"../outside.sql\"\ntransaction_mode = \"auto\"\n"
        ),
    )
    .unwrap();

    assert!(matches!(
        store.load(),
        Err(WorkspaceError::Invalid(message)) if message.contains("invalid SQL file")
    ));
}

#[test]
fn deleting_a_sql_file_is_idempotent_and_only_removes_that_console() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let deleted = Uuid::new_v4();
    let retained = Uuid::new_v4();
    std::fs::create_dir_all(temp.path().join("sql")).unwrap();
    std::fs::write(
        temp.path().join("sql").join(format!("{deleted}.sql")),
        "delete",
    )
    .unwrap();
    std::fs::write(
        temp.path().join("sql").join(format!("{retained}.sql")),
        "retain",
    )
    .unwrap();

    store.delete_sql_file(deleted).unwrap();
    store.delete_sql_file(deleted).unwrap();
    assert!(
        !temp
            .path()
            .join("sql")
            .join(format!("{deleted}.sql"))
            .exists()
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("sql").join(format!("{retained}.sql"))).unwrap(),
        "retain"
    );
}

#[test]
fn workspace_v1_migrates_all_consoles_open_and_preserves_root_active_console() {
    let temp = TempDir::new().unwrap();
    let active = Uuid::new_v4();
    let hidden = Uuid::new_v4();
    let profile = Uuid::new_v4();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    std::fs::write(
        temp.path().join("workspace.toml"),
        format!(
            "version = 1\nactive_console = \"{active}\"\n\n[[consoles]]\nid = \"{active}\"\nname = \"active\"\nsql_file = \"{active}.sql\"\ntarget = {{ profile_id = \"{profile}\", database = \"app\", schema = \"public\" }}\ntransaction_mode = \"auto\"\n\n[[consoles]]\nid = \"{hidden}\"\nname = \"hidden\"\nsql_file = \"{hidden}.sql\"\ntarget = {{ profile_id = \"{profile}\", database = \"app\", schema = \"public\" }}\ntransaction_mode = \"auto\"\n"
        ),
    )
    .unwrap();

    let snapshot = store.load().unwrap().unwrap();
    assert_eq!(snapshot.active_console, active);
    assert_eq!(snapshot.profiles.len(), 1);
    assert_eq!(snapshot.profiles[0].active_tab, Some(active));
    assert!(
        snapshot.profiles[0]
            .consoles
            .iter()
            .all(|console| console.open)
    );
    assert_eq!(snapshot.profiles[0].tabs.len(), 2);
}

#[test]
fn workspace_v2_migrates_targeted_consoles_into_their_profiles() {
    let temp = TempDir::new().unwrap();
    let first_profile = Uuid::new_v4();
    let second_profile = Uuid::new_v4();
    let first_console = Uuid::new_v4();
    let second_console = Uuid::new_v4();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    std::fs::write(
        temp.path().join("workspace.toml"),
        format!(
            "version = 2\nactive_console = \"{second_console}\"\n\n[[consoles]]\nid = \"{first_console}\"\nname = \"first\"\nsql_file = \"{first_console}.sql\"\ntarget = {{ profile_id = \"{first_profile}\", database = \"one\", schema = \"public\" }}\ntransaction_mode = \"auto\"\nopen = true\n\n[[consoles]]\nid = \"{second_console}\"\nname = \"second\"\nsql_file = \"{second_console}.sql\"\ntarget = {{ profile_id = \"{second_profile}\", database = \"two\", schema = \"public\" }}\ntransaction_mode = \"manual\"\nopen = false\n"
        ),
    )
    .unwrap();

    let snapshot = store.load().unwrap().unwrap();
    assert_eq!(snapshot.active_console, second_console);
    assert_eq!(snapshot.profiles.len(), 2);
    assert_eq!(snapshot.profiles[0].profile_id, first_profile);
    assert_eq!(snapshot.profiles[1].profile_id, second_profile);
    assert_eq!(snapshot.profiles[1].active_tab, None);
    assert_eq!(snapshot.profiles[1].tabs.len(), 0);
}

fn console(profile_id: Uuid, id: Uuid, name: &str, open: bool) -> PersistedConsole {
    PersistedConsole {
        id,
        name: name.into(),
        sql_file: format!("{id}.sql").into(),
        target: Some(ExecutionTarget {
            profile_id,
            database: "app".into(),
            schema: Some("public".into()),
        }),
        transaction_mode: TransactionMode::Manual,
        open,
    }
}

fn valid_snapshot() -> WorkspaceSnapshot {
    let profile_id = Uuid::new_v4();
    let console_id = Uuid::new_v4();
    WorkspaceSnapshot {
        active_profile: Some(profile_id),
        profiles: vec![PersistedProfileWorkspace {
            profile_id,
            active_tab: Some(console_id),
            consoles: vec![console(profile_id, console_id, "console", true)],
            tabs: vec![PersistedTab::Console { console_id }],
        }],
        sql: vec![(console_id, "select 1".into())],
        active_console: Uuid::nil(),
        consoles: Vec::new(),
        tabs: Vec::new(),
        recent_targets: Vec::new(),
    }
}

#[test]
fn workspace_v3_validation_rejects_duplicate_and_cross_profile_references() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));

    let mut duplicate_profiles = valid_snapshot();
    duplicate_profiles
        .profiles
        .push(duplicate_profiles.profiles[0].clone());
    assert!(matches!(
        store.save(&duplicate_profiles),
        Err(WorkspaceError::Invalid(_))
    ));

    let mut duplicate_consoles = valid_snapshot();
    duplicate_consoles.profiles[0].consoles[0].name = "same display name".into();
    duplicate_consoles.profiles.push(PersistedProfileWorkspace {
        profile_id: Uuid::new_v4(),
        active_tab: None,
        consoles: vec![duplicate_consoles.profiles[0].consoles[0].clone()],
        tabs: Vec::new(),
    });
    assert!(matches!(
        store.save(&duplicate_consoles),
        Err(WorkspaceError::Invalid(message))
            if message.contains("duplicate console ID")
                && message.contains(&duplicate_consoles.profiles[0].consoles[0].id.to_string())
    ));

    let mut missing_console = valid_snapshot();
    missing_console.profiles[0].tabs = vec![PersistedTab::Console {
        console_id: Uuid::new_v4(),
    }];
    assert!(matches!(
        store.save(&missing_console),
        Err(WorkspaceError::Invalid(_))
    ));

    let mut wrong_profile_relation = valid_snapshot();
    let other_profile = Uuid::new_v4();
    wrong_profile_relation.profiles[0].tabs = vec![PersistedTab::Relation(PersistedRelationTab {
        id: Uuid::new_v4(),
        object_id: CatalogId::new(other_profile, CatalogKind::Table, ["users"]),
        qualified_name: QualifiedName {
            database: None,
            schema: None,
            object: "users".into(),
        },
        catalog_kind: CatalogKind::Table,
        title: "users".into(),
        view: RelationView::Data,
    })];
    assert!(matches!(
        store.save(&wrong_profile_relation),
        Err(WorkspaceError::Invalid(_))
    ));
}

#[test]
fn workspace_v3_validation_rejects_duplicate_tab_ids_and_incomplete_sql() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let mut duplicate_tabs = valid_snapshot();
    let console_id = duplicate_tabs.profiles[0].consoles[0].id;
    duplicate_tabs.profiles[0]
        .tabs
        .push(PersistedTab::Console { console_id });
    assert!(matches!(
        store.save(&duplicate_tabs),
        Err(WorkspaceError::Invalid(_))
    ));

    let mut incomplete_sql = valid_snapshot();
    incomplete_sql.sql.clear();
    assert!(matches!(
        store.save(&incomplete_sql),
        Err(WorkspaceError::Invalid(_))
    ));
}

#[test]
fn workspace_v3_validation_rejects_console_tab_from_another_profile() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let mut snapshot = valid_snapshot();
    let first_profile = snapshot.profiles[0].clone();
    let second_profile_id = Uuid::new_v4();
    let second_console_id = Uuid::new_v4();
    snapshot.profiles.push(PersistedProfileWorkspace {
        profile_id: second_profile_id,
        active_tab: Some(first_profile.consoles[0].id),
        consoles: vec![console(
            second_profile_id,
            second_console_id,
            "second",
            true,
        )],
        tabs: vec![PersistedTab::Console {
            console_id: first_profile.consoles[0].id,
        }],
    });
    snapshot.sql.push((second_console_id, "select 2".into()));

    assert!(matches!(
        store.save(&snapshot),
        Err(WorkspaceError::Invalid(message))
            if message == "console tab references a missing console"
    ));
}

#[test]
fn deleting_sql_file_is_exact_and_missing_files_are_allowed() {
    let temp = TempDir::new().unwrap();
    let sql_dir = temp.path().join("sql");
    std::fs::create_dir_all(&sql_dir).unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    std::fs::write(sql_dir.join(format!("{first}.sql")), "first").unwrap();
    std::fs::write(sql_dir.join(format!("{second}.sql")), "second").unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), sql_dir.clone());

    store.delete_sql_file(first).unwrap();
    store.delete_sql_file(first).unwrap();

    assert!(!sql_dir.join(format!("{first}.sql")).exists());
    assert_eq!(
        std::fs::read_to_string(sql_dir.join(format!("{second}.sql"))).unwrap(),
        "second"
    );
}

#[test]
fn loading_a_missing_sql_file_returns_an_error_instead_of_empty_text() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let snapshot = valid_snapshot();

    store.save(&snapshot).unwrap();
    std::fs::remove_file(
        temp.path()
            .join("sql")
            .join(format!("{}.sql", snapshot.profiles[0].consoles[0].id)),
    )
    .unwrap();

    assert!(matches!(
        store.load(),
        Err(WorkspaceError::Invalid(message))
            if message.contains("failed to read SQL for console")
    ));
}

#[test]
fn workspace_lock_allows_one_writer_and_releases_on_drop() {
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));
    let lock = store.lock().unwrap();
    assert!(matches!(
        store.lock(),
        Err(lazydb::persistence::workspace::WorkspaceError::Locked)
    ));
    drop(lock);
    assert!(store.lock().is_ok());
}

#[test]
fn temporary_console_is_unbound_excluded_from_disk_and_discarded_on_close() {
    use lazydb::{action::Command, model::workspace::Overlay};
    let temp = TempDir::new().unwrap();
    let manifest = temp.path().join("workspace.toml");
    let sql = temp.path().join("sql");
    let store = WorkspaceStore::new(manifest.clone(), sql.clone());
    let mut app = App::new(Vec::new());
    let original = app.active_console().id;
    app.update(Action::ReplaceEditor("SELECT 'keep_together'".into()));
    assert!(app.update(Action::NewTemporaryConsole).is_empty());
    let ephemeral = app.active_console().id;
    assert_ne!(ephemeral, original);
    assert!(app.is_temporary_console(ephemeral));
    assert!(app.active_console().execution_target.is_none());
    app.update(Action::ReplaceEditor("SELECT 'TEMP_PRIVATE_2736'".into()));
    let snapshot = app.workspace_snapshot();
    assert_eq!(snapshot.active_console, original);
    assert_eq!(
        snapshot.sql,
        vec![(original, "SELECT 'keep_together'".into())]
    );
    store.save(&snapshot).unwrap();
    assert!(
        !std::fs::read_to_string(manifest)
            .unwrap()
            .contains(&ephemeral.to_string())
    );
    assert!(!sql.join(format!("{ephemeral}.sql")).exists());
    let mut restarted = App::new(Vec::new());
    restarted.restore_workspace(store.load().unwrap().unwrap(), None);
    assert_eq!(
        restarted.editor_text(original).unwrap(),
        "SELECT 'keep_together'"
    );
    assert!(restarted.editor_text(ephemeral).is_err());
    app.update(Action::CloseActiveTab);
    assert!(matches!(
        app.overlay,
        Some(Overlay::TemporaryClose { preview: false, .. })
    ));
    app.update(Action::CancelTemporaryClose);
    assert_eq!(
        app.editor_text(ephemeral).unwrap(),
        "SELECT 'TEMP_PRIVATE_2736'"
    );
    app.update(Action::CloseActiveTab);
    let commands = app.update(Action::DiscardTemporary);
    assert!(
        !commands
            .iter()
            .any(|c| matches!(c, Command::DeleteSqlFile(_)))
    );
    assert!(!app.is_temporary_console(ephemeral));
    assert!(app.editor_text(ephemeral).is_err());
    assert_eq!(app.active_console().id, original);
}

#[test]
fn temporary_copy_closes_only_after_matching_save_acknowledgement() {
    use lazydb::{action::Command, model::workspace::Overlay};
    let mut app = App::new(Vec::new());
    app.update(Action::NewTemporaryConsole);
    let ephemeral = app.active_console().id;
    app.update(Action::ReplaceEditor("SELECT 'approved_copy'".into()));
    for success in [false, true] {
        app.update(Action::RequestDeleteActiveConsole);
        assert!(app.update(Action::SaveTemporaryCopy).is_empty());
        assert!(matches!(
            app.overlay,
            Some(Overlay::TemporaryClose {
                preview: true,
                saving: None,
                ..
            })
        ));
        let commands = app.update(Action::SaveTemporaryCopy);
        let [
            Command::PersistWorkspace {
                revision, snapshot, ..
            },
        ] = commands.as_slice()
        else {
            panic!("copy was not offered")
        };
        let ordinary = snapshot
            .sql
            .iter()
            .find(|(_, text)| text.contains("approved_copy"))
            .unwrap()
            .0;
        assert_ne!(ordinary, ephemeral);
        assert!(
            snapshot
                .consoles
                .iter()
                .any(|c| c.id == ordinary && c.target.is_none())
        );
        app.update(Action::WorkspaceSaveSucceeded {
            revision: revision - 1,
        });
        assert!(app.is_temporary_console(ephemeral));
        if success {
            app.update(Action::WorkspaceSaveSucceeded {
                revision: *revision,
            });
            assert!(app.editor_text(ephemeral).is_err());
            assert_eq!(app.editor_text(ordinary).unwrap(), "SELECT 'approved_copy'");
        } else {
            app.update(Action::WorkspaceSaveFailed {
                revision: *revision,
                sql_saved: false,
                message: "test failure".into(),
                retryable: true,
            });
            assert!(app.is_temporary_console(ephemeral));
            assert!(app.editor_text(ordinary).is_err());
            assert!(
                !app.workspace_snapshot()
                    .sql
                    .iter()
                    .any(|(_, text)| text.contains("approved_copy"))
            );
        }
    }
}

#[test]
fn temporary_quit_reviews_all_nonempty_drafts_once_and_defaults_to_cancel() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::{input::keymap::Keymap, model::workspace::Overlay};
    let mut app = App::new(Vec::new());
    for n in 0..2 {
        app.update(Action::NewTemporaryConsole);
        app.update(Action::ReplaceEditor(format!("SELECT {n}")));
    }
    app.update(Action::NewTemporaryConsole);
    assert!(app.update(Action::Quit).is_empty());
    assert!(
        matches!(&app.overlay, Some(Overlay::TemporaryClose { documents, .. }) if documents.len() == 2)
    );
    let action = Keymap::default()
        .map(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &app)
        .unwrap();
    assert_eq!(action, Action::CancelTemporaryClose);
    app.update(action);
    assert!(app.overlay.is_none() && !app.should_quit);
    assert_eq!(app.sql_editors.iter().filter(|r| r.temporary).count(), 3);
}
