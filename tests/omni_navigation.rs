use lazydb::{
    action::{Action, Command},
    app::App,
    commands::{CommandContext, CommandId},
    db::{
        ServerInfo,
        catalog::{
            CatalogEntry, CatalogId, CatalogKind, CatalogSearchHit, OptionalMetadata, QualifiedName,
        },
    },
    model::{
        omni::OmniItemId,
        relation::RelationView,
        workspace::{ConnectionStatus, Focus},
    },
    profile::{DatabaseKind, import_connection_url},
};
use uuid::Uuid;

fn server(kind: DatabaseKind) -> ServerInfo {
    ServerInfo {
        kind,
        version: "test".into(),
        database: ":memory:".into(),
        current_user: None,
    }
}

#[test]
fn selecting_cross_profile_relation_resumes_only_after_matching_connection_success() {
    let first = import_connection_url("sqlite::memory:", Some("first"))
        .unwrap()
        .profile;
    let second = import_connection_url("sqlite:/tmp/second.db", Some("second"))
        .unwrap()
        .profile;
    let first_id = first.id;
    let second_id = second.id;
    let mut app = App::new(vec![first, second]);

    let generation = match app.update(Action::RequestConnect(first_id)).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: first_id,
        generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    let other_table = add_table(&mut app, first_id, "other");
    let target_table = add_table(&mut app, second_id, "users");

    app.update(Action::OpenOmni);
    app.omni.as_mut().unwrap().selected = Some(OmniItemId::Catalog(target_table.clone()));
    let commands = app.update(Action::OmniConfirm);
    let next_generation = match commands.as_slice() {
        [
            Command::Connect {
                profile_id,
                generation,
                ..
            },
        ] if *profile_id == second_id => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    assert_eq!(app.connection.profile_id, Some(first_id));
    assert!(!app.tabs.iter().any(|tab| matches!(
        tab,
        lazydb::model::tab::WorkspaceTab::Relation(tab)
            if tab.descriptor.key.object_id == target_table
    )));

    app.update(Action::ConnectionSucceeded {
        profile_id: first_id,
        generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    assert_eq!(app.connection.profile_id, Some(first_id));

    app.update(Action::ConnectionSucceeded {
        profile_id: second_id,
        generation: next_generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    assert_eq!(app.connection.profile_id, Some(second_id));
    assert!(matches!(app.connection.status, ConnectionStatus::Connected));
    assert!(!app.tabs.iter().any(|tab| matches!(
        tab,
        lazydb::model::tab::WorkspaceTab::Relation(tab)
            if tab.descriptor.key.object_id == other_table
    )));
    assert!(app.tabs.iter().any(|tab| matches!(
        tab,
        lazydb::model::tab::WorkspaceTab::Relation(tab)
            if tab.descriptor.key.object_id == target_table
                && tab.view == RelationView::Data
    )));
}

#[test]
fn selecting_cached_relation_from_another_connected_profile_opens_immediately() {
    let first = import_connection_url("sqlite::memory:", Some("first"))
        .unwrap()
        .profile;
    let second = import_connection_url("sqlite:/tmp/second.db", Some("second"))
        .unwrap()
        .profile;
    let first_id = first.id;
    let second_id = second.id;
    let mut app = App::new(vec![first, second]);

    let first_generation = match app.update(Action::RequestConnect(first_id)).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: first_id,
        generation: first_generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    let target_table = add_table(&mut app, first_id, "agreement");

    let second_generation = match app.update(Action::RequestConnect(second_id)).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: second_id,
        generation: second_generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    assert_eq!(app.connection.profile_id, Some(second_id));

    app.update(Action::OpenOmni);
    app.omni.as_mut().unwrap().selected = Some(OmniItemId::Catalog(target_table.clone()));
    let commands = app.update(Action::OmniConfirm);

    assert!(app.omni.is_none());
    assert_eq!(app.connection.profile_id, Some(first_id));
    assert!(app.tabs.iter().any(|tab| matches!(
        tab,
        lazydb::model::tab::WorkspaceTab::Relation(tab)
            if tab.descriptor.key.object_id == target_table
                && tab.descriptor.key.profile_id == first_id
                && tab.view == RelationView::Data
    )));
    assert!(matches!(app.focus, Focus::Results));
    assert!(!commands.iter().any(|command| matches!(
        command,
        Command::Connect { profile_id, .. } if *profile_id == first_id
    )));
}

#[test]
fn selecting_relation_with_existing_connection_attempt_waits_without_reconnecting() {
    let target = import_connection_url("sqlite::memory:", Some("target"))
        .unwrap()
        .profile;
    let source = import_connection_url("sqlite:/tmp/source.db", Some("source"))
        .unwrap()
        .profile;
    let target_id = target.id;
    let source_id = source.id;
    let mut app = App::new(vec![target, source]);

    let target_generation = match app.update(Action::RequestConnect(target_id)).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    let source_generation = match app.update(Action::RequestConnect(source_id)).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: source_id,
        generation: source_generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    let target_table = add_table(&mut app, target_id, "agreement");

    app.update(Action::OpenOmni);
    app.omni.as_mut().unwrap().selected = Some(OmniItemId::Catalog(target_table.clone()));
    let commands = app.update(Action::OmniConfirm);

    assert!(app.omni.is_none());
    assert_eq!(app.connection.profile_id, Some(source_id));
    assert!(matches!(
        app.connection.status,
        ConnectionStatus::Connecting
    ));
    assert!(!commands.iter().any(|command| matches!(
        command,
        Command::Connect { profile_id, .. } if *profile_id == target_id
    )));
    assert!(!app.tabs.iter().any(|tab| matches!(
        tab,
        lazydb::model::tab::WorkspaceTab::Relation(tab)
            if tab.descriptor.key.object_id == target_table
    )));

    app.update(Action::ConnectionSucceeded {
        profile_id: target_id,
        generation: target_generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    assert!(app.tabs.iter().any(|tab| matches!(
        tab,
        lazydb::model::tab::WorkspaceTab::Relation(tab)
            if tab.descriptor.key.object_id == target_table
                && tab.descriptor.key.profile_id == target_id
    )));
}

#[test]
fn opening_another_console_records_and_restores_the_previous_location() {
    let mut app = App::new(Vec::new());
    let first = app.active_console().id;
    app.update(Action::NewConsoleNamed("analysis".into()));
    let second = app.active_console().id;

    app.update(Action::OpenOmni);
    app.omni.as_mut().unwrap().selected = Some(OmniItemId::Console {
        profile_id: None,
        console_id: first,
    });
    app.update(Action::OmniConfirm);
    assert_eq!(app.active_console().id, first);

    app.update(Action::ExecuteSemanticCommand {
        id: CommandId::ReturnToPreviousLocation,
        context: CommandContext::default(),
    });
    assert_eq!(app.active_console().id, second);

    app.update(Action::ExecuteSemanticCommand {
        id: CommandId::ReturnToPreviousLocation,
        context: CommandContext::default(),
    });
    assert_eq!(app.active_console().id, second);
    app.update(Action::ExecuteSemanticCommand {
        id: CommandId::ReturnToPreviousLocation,
        context: CommandContext::default(),
    });
    assert_eq!(app.active_console().id, second);
}

#[test]
fn equal_table_names_prefer_the_current_connection_and_keep_a_manual_choice() {
    let current = import_connection_url("sqlite::memory:", Some("z-work"))
        .unwrap()
        .profile;
    let other = import_connection_url("sqlite:/tmp/archive.db", Some("a-archive"))
        .unwrap()
        .profile;
    let (current_id, other_id) = (current.id, other.id);
    let mut app = App::new(vec![other, current]);
    app.update(Action::ConnectionSucceeded {
        profile_id: current_id,
        generation: 1,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    let local = add_table(&mut app, current_id, "orders");
    let remote = add_table(&mut app, other_id, "orders");
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste("orders".into()));
    let omni = app.omni.as_mut().unwrap();
    assert_eq!(omni.selected, Some(OmniItemId::Catalog(local)));
    omni.move_selection(1);
    omni.set_items(omni.items.clone());
    assert_eq!(omni.selected, Some(OmniItemId::Catalog(remote)));
    assert_eq!(app.connection.profile_id, Some(current_id));
}

#[test]
fn active_catalog_response_keeps_other_profiles_local_matches_until_confirmed() {
    use lazydb::{action::CatalogSearchOwner, db::catalog::CatalogSearchPage};

    let local = import_connection_url("sqlite::memory:", Some("local"))
        .unwrap()
        .profile;
    let archive = import_connection_url("sqlite:/tmp/archive.db", Some("archive"))
        .unwrap()
        .profile;
    let profile_id = local.id;
    let archive_id = archive.id;
    let mut app = App::new(vec![local, archive]);
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: 1,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    let table = add_table(&mut app, archive_id, "archived_orders");
    app.update(Action::OpenOmni);
    let commands = app.update(Action::OmniPaste("archived_orders".into()));
    let [Command::SearchCatalog { request, .. }] = commands.as_slice() else {
        panic!("missing active catalog search");
    };
    assert_eq!(request.connection.profile_id, profile_id);
    let page = CatalogSearchPage::new(request, vec![], Some(0), false).unwrap();
    app.update(Action::CatalogSearchSucceeded {
        owner: CatalogSearchOwner::Omni,
        page,
    });
    assert_eq!(
        app.omni.as_ref().unwrap().selected,
        Some(OmniItemId::Catalog(table))
    );
    assert_eq!(app.connection.profile_id, Some(profile_id));
    assert!(matches!(
        app.update(Action::OmniConfirm).as_slice(),
        [Command::Connect { profile_id, .. }] if *profile_id == archive_id
    ));
}

#[test]
fn omni_opens_an_unloaded_server_hit_only_on_the_connection_that_found_it() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::{action::CatalogSearchOwner, db::catalog::CatalogSearchPage};

    for (reconnect, via_actions) in [(false, false), (true, false), (false, true), (true, true)] {
        let profile = import_connection_url("sqlite::memory:", Some("local"))
            .unwrap()
            .profile;
        let profile_id = profile.id;
        let mut app = App::new(vec![profile]);
        app.update(Action::ConnectionSucceeded {
            profile_id,
            generation: 1,
            server: server(DatabaseKind::Sqlite),
            mutation_capabilities: Default::default(),
        });
        let hit = table_hit(profile_id, "unloaded_orders");
        let id = hit.entry.id.clone();
        app.update(Action::OpenOmni);
        let commands = app.update(Action::OmniPaste("unloaded_orders".into()));
        let [Command::SearchCatalog { request, .. }] = commands.as_slice() else {
            panic!("expected a catalog search");
        };
        let page = CatalogSearchPage::new(request, vec![hit], Some(1), false).unwrap();
        app.update(Action::CatalogSearchSucceeded {
            owner: CatalogSearchOwner::Omni,
            page,
        });
        assert!(
            app.explorer.normalized.profiles[&profile_id]
                .catalog
                .get(&id)
                .is_none()
        );
        assert_eq!(
            app.omni.as_ref().unwrap().selected,
            Some(OmniItemId::Catalog(id.clone()))
        );
        if via_actions {
            let show_actions = lazydb::input::keymap::Keymap::default()
                .map(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), &app)
                .unwrap();
            assert_eq!(show_actions, Action::OmniShowActions);
            assert!(app.update(show_actions.clone()).is_empty());
            let omni = app.omni.as_ref().unwrap();
            assert_eq!(omni.visible_items().len(), 2);
            assert_eq!(
                omni.selected,
                Some(OmniItemId::Command(CommandId::OpenRelation))
            );
            assert!(app.update(Action::OmniCancel).is_empty());
            let omni = app.omni.as_ref().unwrap();
            assert_eq!(omni.query(), "unloaded_orders");
            assert_eq!(
                omni.selected_item().unwrap().id,
                OmniItemId::Catalog(id.clone())
            );
            assert!(
                app.explorer.normalized.profiles[&profile_id]
                    .catalog
                    .get(&id)
                    .is_none()
            );
            app.update(show_actions);
            app.update(Action::OmniPaste("ddl".into()));
            assert_eq!(
                app.omni.as_ref().unwrap().selected,
                Some(OmniItemId::Command(CommandId::ShowRelationDdl))
            );
        }
        if reconnect {
            app.connection.generation += 1;
        }
        let commands = app.update(Action::OmniConfirm);
        let catalog = &app.explorer.normalized.profiles[&profile_id].catalog;
        if reconnect {
            assert!(commands.is_empty());
            assert!(catalog.get(&id).is_none());
            assert!(app.omni.as_ref().unwrap().status.is_some());
        } else if via_actions {
            assert!(catalog.get(&id).is_some());
            assert!(app.tabs.iter().any(|tab| matches!(tab,
                lazydb::model::tab::WorkspaceTab::Relation(tab)
                    if tab.descriptor.key.object_id == id && tab.view == RelationView::Ddl
            )));
        } else {
            assert!(catalog.get(&id).is_some());
            assert!(commands.iter().any(|command| matches!(command,
                Command::LoadRelationPreview(request) if request.relation.object_id == id
            )));
        }
    }
}

fn table_hit(profile_id: Uuid, name: &str) -> CatalogSearchHit {
    let database_id = CatalogId::new(profile_id, CatalogKind::Database, [":memory:"]);
    let schema_id = CatalogId::new(profile_id, CatalogKind::Schema, [":memory:", "main"]);
    let table_id = CatalogId::new(profile_id, CatalogKind::Table, [":memory:", "main", name]);
    let database = CatalogEntry::database(
        database_id.clone(),
        QualifiedName {
            database: Some(":memory:".into()),
            schema: None,
            object: ":memory:".into(),
        },
        "database",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let schema = CatalogEntry::schema(
        schema_id.clone(),
        database_id,
        QualifiedName {
            database: Some(":memory:".into()),
            schema: Some("main".into()),
            object: "main".into(),
        },
        "schema",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let table = CatalogEntry::relation(
        table_id.clone(),
        schema_id,
        QualifiedName {
            database: Some(":memory:".into()),
            schema: Some("main".into()),
            object: name.into(),
        },
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    CatalogSearchHit {
        entry: table,
        ancestors: vec![database, schema],
    }
}

fn add_table(app: &mut App, profile_id: Uuid, name: &str) -> CatalogId {
    let hit = table_hit(profile_id, name);
    let table_id = hit.entry.id.clone();
    let tree = &mut app
        .explorer
        .normalized
        .profiles
        .get_mut(&profile_id)
        .unwrap()
        .catalog;
    let mut entries = hit.ancestors;
    entries.push(hit.entry);
    tree.insert_subtree(entries).unwrap();
    table_id
}

#[test]
fn related_rows_self_reference_preserves_each_tab_and_two_returns() {
    use lazydb::{
        db::{
            catalog::{ForeignKeyLink, LinkPage},
            query::{ColumnMeta, QueryOutcome, QueryStats, ResultSet},
            relationships::LookupResult,
            value::CellValue,
        },
        model::{
            relation::{RelationLoad, RelationSnapshot},
            tab::WorkspaceTab,
            text_input::TextInputEdit,
            workspace::Overlay,
        },
    };
    let profile = import_connection_url("sqlite::memory:", Some("tree"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    let commands = app.update(Action::RequestConnect(profile_id));
    let [Command::Connect { generation, .. }] = commands.as_slice() else {
        panic!()
    };
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: *generation,
        server: server(DatabaseKind::Sqlite),
        mutation_capabilities: Default::default(),
    });
    let relation = add_table(&mut app, profile_id, "people");
    let apply = |app: &mut App, commands: Vec<Command>, row: i64| {
        let request = commands
            .into_iter()
            .find_map(|c| match c {
                Command::LoadRelationPreview(r) | Command::LoadRelatedPreview(r, _) => Some(r),
                _ => None,
            })
            .expect("expected one page");
        let snapshot = lazydb::db::RelationPreview {
            sql: "SELECT * FROM people".into(),
            pagination: lazydb::model::pagination::ResultPagination::from_page(request.page, 1),
            row_versions: None,
            result: QueryOutcome {
                stats: QueryStats::new(Default::default(), Default::default(), 1),
                result_sets: vec![ResultSet {
                    columns: ["id", "parent"]
                        .map(|name| ColumnMeta {
                            name: name.into(),
                            type_name: "INTEGER".into(),
                        })
                        .into(),
                    rows: vec![vec![CellValue::Integer(row), CellValue::Integer(row - 1)]],
                    affected_rows: 0,
                }],
            },
        };
        app.update(Action::RelationSucceeded {
            request,
            snapshot: Box::new(RelationSnapshot::Preview(snapshot)),
        });
    };
    let commands = app.update(Action::ExecuteSemanticCommand {
        id: CommandId::OpenRelation,
        context: CommandContext {
            catalog_id: Some(relation.clone()),
            ..Default::default()
        },
    });
    apply(&mut app, commands, 5);
    let source = app.tabs[app.active_tab].id();
    let mut ids = vec![source];
    let name = QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: "people".into(),
    };
    for row in [4, 3] {
        app.update(Action::OpenOmni);
        for c in ">外键".chars() {
            app.update(Action::OmniEdit(TextInputEdit::Insert(c)));
        }
        let commands = app.update(Action::OmniConfirm);
        let [Command::LookupRelationships(lookup)] = commands.as_slice() else {
            panic!("missing Related Rows {commands:?}")
        };
        app.update(Action::RelatedRowsLoaded {
            id: lookup.id,
            result: Ok(LookupResult::Page(LinkPage {
                revision: "1".into(),
                next_table: None,
                links: vec![ForeignKeyLink {
                    constraint: "fk_parent".into(),
                    from: name.clone(),
                    to: name.clone(),
                    column_pairs: Some(vec![("parent".into(), "id".into())]),
                }],
            })),
        });
        let Some(Overlay::RelatedRows(picker)) = &app.overlay else {
            panic!()
        };
        assert_eq!(picker.choices.len(), 2);
        assert!(!picker.choices[0].incoming && picker.choices[1].incoming);
        let commands = app.update(Action::ConfirmForeignKeySelector);
        assert_eq!(
            commands
                .iter()
                .filter(|c| matches!(c, Command::LoadRelatedPreview(..)))
                .count(),
            1
        );
        apply(&mut app, commands, row);
        assert!(!ids.contains(&app.tabs[app.active_tab].id()));
        ids.push(app.tabs[app.active_tab].id());
    }
    for expected in [ids[1], ids[0]] {
        app.update(Action::OpenOmni);
        for c in ">back".chars() {
            app.update(Action::OmniEdit(TextInputEdit::Insert(c)));
        }
        let commands = app.update(Action::OmniConfirm);
        assert!(commands.is_empty(), "{commands:?}");
        let WorkspaceTab::Relation(t) = &app.tabs[app.active_tab] else {
            panic!()
        };
        assert_eq!(t.id, expected);
        assert!(matches!(t.data, RelationLoad::Ready(_)));
    }
}
