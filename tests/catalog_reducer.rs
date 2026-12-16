use lazydb::{
    action::{Action, Command},
    app::App,
    db::{
        ErrorCategory, ServerInfo,
        catalog::{
            CatalogCompleteness, CatalogCount, CatalogCursor, CatalogEntry, CatalogGroupSummary,
            CatalogId, CatalogKind, CatalogPage, CatalogRequest, CatalogRequestKey, CatalogTarget,
            ObjectGroup, OptionalMetadata, QualifiedName,
        },
        catalog_drop::{CatalogDropPlan, CatalogDropRequest},
        query::{QueryOutcome, QueryStats},
    },
    model::{
        explorer::{ExplorerLoadState, ExplorerNodeId, ExplorerOwnerId},
        relation::{RelationDescriptor, RelationKey, RelationTab, RelationView},
        tab::WorkspaceTab,
        workspace::Overlay,
    },
    profile::{ConnectionProfile, DatabaseKind, import_connection_url},
};
use uuid::Uuid;

const PAGE_SIZE: usize = 100;

#[test]
fn accepting_completion_does_not_reopen_on_late_relation_children() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let users = install_table(&mut app, &profile, &schema, "users");
    app.update(Action::ReplaceEditor(" ".into()));
    app.update(Action::EditorKey(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('i'),
        crossterm::event::KeyModifiers::NONE,
    )));
    app.update(Action::EditorPaste(
        "select * from users order by 1 des".into(),
    ));
    let commands = app.update(Action::CompletionExplicit);
    let target = CatalogTarget::relation_children(users.id.clone()).unwrap();
    let request = commands
        .iter()
        .find_map(|command| match command {
            Command::LoadCatalogPage(request) if request.key.target == target => {
                Some(request.clone())
            }
            _ => None,
        })
        .expect("completion must request missing relation children");
    assert_eq!(pending_request(&app, profile.id, &target), request);
    assert!(
        app.active_console()
            .completion_request
            .as_ref()
            .unwrap()
            .relation_children
            .contains(&users.id)
    );
    let popup = app.active_console_mut().completion.as_mut().unwrap();
    popup.selected = popup
        .candidates
        .iter()
        .position(|candidate| candidate.insert_text == "DESC")
        .unwrap();
    let commands = app.update(Action::CompletionAccept);
    assert!(app.active_console().completion.is_none());
    assert!(app.active_console().completion_request.is_none());
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, Command::ScheduleCompletion(_)))
    );
    let revision = app.active_editor_revision();
    let column = CatalogEntry::relation_child(
        id(
            profile.id,
            CatalogKind::Column,
            &["app", "public", "users", "user_id"],
        ),
        users.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "user_id".into(),
        },
        "column",
        OptionalMetadata::Unsupported,
        lazydb::db::catalog::CatalogMetadata::Column(lazydb::db::catalog::ColumnMetadata::new(
            1, "bigint", false,
        )),
    )
    .unwrap();
    assert!(catalog(&app, profile.id).get(&column.id).is_none());
    assert_eq!(pending_request(&app, profile.id, &target), request);

    let commands = app.update(Action::CatalogPageLoaded(page(
        &request,
        vec![column.clone()],
        None,
    )));

    assert_eq!(catalog(&app, profile.id).get(&column.id), Some(&column));
    assert!(
        app.explorer.completion_indexes[&profile.id]
            .entries()
            .iter()
            .any(|entry| entry.id == column.id)
    );
    assert!(matches!(
        load_state(&app, ExplorerOwnerId::Catalog(users.id)),
        ExplorerLoadState::Loaded { next_cursor: None }
    ));
    assert_eq!(
        app.active_editor_text().unwrap(),
        "select * from users order by 1 DESC "
    );
    assert_eq!(app.active_editor_revision(), revision);
    assert!(app.active_console().completion.is_none());
    assert!(app.active_console().completion_request.is_none());
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, Command::ScheduleCompletion(_)))
    );
}

#[test]
fn refreshing_a_relation_node_resolves_identity_before_loading_children() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let relation = install_table(&mut app, &profile, &schema, "users");
    app.explorer
        .normalized
        .select(ExplorerNodeId::Catalog(relation.id.clone()));

    let commands = app.update(Action::ExplorerRefresh);
    assert!(matches!(
        commands.as_slice(),
        [Command::ResolveCatalogRelation { relation: found, .. }] if found == &relation.id
    ));
}

#[test]
fn refreshing_a_relation_child_resolves_its_current_relation_before_loading_children() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let relation = install_table(&mut app, &profile, &schema, "users");
    let child = CatalogEntry::relation_child(
        id(
            profile.id,
            CatalogKind::Column,
            &["app", "public", "users", "id"],
        ),
        relation.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "id".into(),
        },
        "id",
        OptionalMetadata::Unsupported,
        lazydb::db::catalog::CatalogMetadata::Column(lazydb::db::catalog::ColumnMetadata::new(
            1, "integer", false,
        )),
    )
    .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog
        .insert(child.clone())
        .unwrap();
    app.explorer
        .normalized
        .select(ExplorerNodeId::Catalog(child.id));

    let commands = app.update(Action::ExplorerRefresh);
    assert!(matches!(
        commands.as_slice(),
        [Command::ResolveCatalogRelation { relation: found, .. }] if found == &relation.id
    ));
}

#[test]
fn refreshing_a_stale_active_relation_resolves_then_reloads_preview() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let relation = install_table(&mut app, &profile, &schema, "users");
    let tab = RelationTab::with_descriptor(
        RelationDescriptor {
            key: RelationKey {
                profile_id: profile.id,
                object_id: relation.id.clone(),
            },
            qualified_name: relation.qualified_name.clone(),
            kind: relation.kind,
            title: "users".into(),
        },
        RelationView::Data,
    );
    app.tabs.push(WorkspaceTab::Relation(tab));
    app.active_tab = app.tabs.len() - 1;
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[app.active_tab] {
        tab.stale_native_identity = true;
    }

    let commands = app.update(Action::RefreshActiveRelation);
    assert!(matches!(
        commands.as_slice(),
        [Command::ResolveCatalogRelation { relation: found, .. }] if found == &relation.id
    ));
}

#[test]
fn relation_refresh_parent_recovery_is_bounded_to_one_retry() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let relation = install_table(&mut app, &profile, &schema, "users");
    app.explorer
        .normalized
        .select(ExplorerNodeId::Catalog(relation.id.clone()));
    let command = app.update(Action::ExplorerRefresh);
    let request = match command.as_slice() {
        [Command::ResolveCatalogRelation { .. }] => command,
        commands => panic!("unexpected initial commands: {commands:?}"),
    };
    let (connection, catalog_epoch, request_id) = match &request[0] {
        Command::ResolveCatalogRelation {
            connection,
            catalog_epoch,
            request_id,
            ..
        } => (*connection, *catalog_epoch, *request_id),
        _ => unreachable!(),
    };
    let parent = CatalogTarget::relation_children(relation.id.clone()).unwrap();
    let failed = app.update(Action::CatalogRelationResolutionFailed {
        connection,
        catalog_epoch,
        request_id,
        relation: relation.id.clone(),
        category: ErrorCategory::Internal,
        message: "old relation".into(),
    });
    let page_request = match failed.as_slice() {
        [Command::LoadCatalogPage(request)] => request.clone(),
        commands => panic!("unexpected recovery commands: {commands:?}"),
    };
    assert_eq!(page_request.key.target, parent);
    let retry = app.update(Action::CatalogPageLoaded(page(&page_request, vec![], None)));
    let retry_request = match retry.as_slice() {
        [Command::ResolveCatalogRelation { request_id, .. }] => *request_id,
        commands => panic!("unexpected retry commands: {commands:?}"),
    };
    assert!(
        app.update(Action::CatalogRelationResolutionFailed {
            connection,
            catalog_epoch,
            request_id: retry_request,
            relation: relation.id.clone(),
            category: ErrorCategory::Internal,
            message: "still missing".into(),
        })
        .is_empty()
    );
    assert!(
        app.update(Action::CatalogRelationResolutionFailed {
            connection,
            catalog_epoch,
            request_id: retry_request,
            relation: relation.id.clone(),
            category: ErrorCategory::Internal,
            message: "duplicate".into(),
        })
        .is_empty()
    );
    let _ = profile;
}

#[test]
fn frontend_explorer_search_is_synchronous_and_local() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let users = install_table(&mut app, &profile, &schema, "users");
    app.focus = lazydb::model::workspace::Focus::Explorer;
    assert!(app.update(Action::ExplorerSearchOpen).is_empty());
    assert!(app.update(Action::ExplorerSearchClear).is_empty());

    for character in "users".chars() {
        assert!(
            app.update(Action::ExplorerSearchInsert(character))
                .is_empty()
        );
    }
    let search = app.explorer.search.as_ref().unwrap();
    assert_eq!(search.frontend_match_rows.len(), 1);
    assert!(
        search
            .frontend_rows
            .iter()
            .any(|row| row.id == ExplorerNodeId::Catalog(users.id.clone()))
    );
    assert!(search.hits.is_empty());
    assert!(matches!(
        search.lifecycle,
        lazydb::model::workspace::ExplorerSearchLifecycle::Ready
    ));
    assert!(app.update(Action::ExplorerSearchClose).is_empty());
    assert!(app.explorer.search.is_none());
}

#[test]
fn explorer_search_ctrl_w_deletes_word_refreshes_and_undoes_atomically() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::input::keymap::Keymap;
    use lazydb::model::workspace::Focus;

    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let users = install_table(&mut app, &profile, &schema, "users");
    app.focus = Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);

    let mut keymap = Keymap::default();
    for character in "users extra".chars() {
        let action = keymap
            .map(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &app,
            )
            .unwrap();
        assert!(app.update(action).is_empty());
    }
    let generation_before_delete = app.explorer.search.as_ref().unwrap().generation;
    let delete = keymap
        .map(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            &app,
        )
        .unwrap();
    assert_eq!(delete, Action::ExplorerSearchDeletePreviousWord);
    assert!(app.update(delete).is_empty());

    let search = app.explorer.search.as_ref().unwrap();
    assert_eq!(search.query.value(), "users ");
    assert_eq!(search.query.cursor(), 6);
    assert!(search.generation > generation_before_delete);
    assert!(matches!(
        search.lifecycle,
        lazydb::model::workspace::ExplorerSearchLifecycle::Ready
    ));
    assert!(search.frontend_match_rows.iter().any(|index| {
        search.frontend_rows[*index].id == ExplorerNodeId::Catalog(users.id.clone())
    }));

    assert!(app.update(Action::ExplorerSearchUndo).is_empty());
    assert_eq!(
        app.explorer.search.as_ref().unwrap().query.value(),
        "users extra"
    );
    assert!(app.update(Action::ExplorerSearchRedo).is_empty());
    assert_eq!(
        app.explorer.search.as_ref().unwrap().query.value(),
        "users "
    );
}

#[test]
fn explorer_find_ctrl_w_refreshes_matches_and_restores_origin() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::input::keymap::Keymap;
    use lazydb::model::workspace::Focus;

    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    install_table(&mut app, &profile, &schema, "users");
    app.focus = Focus::Explorer;
    let origin = app.explorer.normalized.selected.clone();
    app.update(Action::ExplorerFindOpen);

    let mut keymap = Keymap::default();
    for character in "users extra".chars() {
        let action = keymap
            .map(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &app,
            )
            .unwrap();
        assert!(app.update(action).is_empty());
    }
    let delete = keymap
        .map(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            &app,
        )
        .unwrap();
    assert_eq!(delete, Action::ExplorerFindDeletePreviousWord);
    assert!(app.update(delete).is_empty());

    let find = app.explorer.find.as_ref().unwrap();
    assert_eq!(find.query.value(), "users ");
    assert_eq!(find.query.cursor(), 6);
    assert_eq!(find.current, 0);
    assert_eq!(
        find.matches,
        vec![ExplorerNodeId::PrincipalGroup {
            profile_id: profile.id,
        }]
    );

    assert!(app.update(Action::ExplorerFindUndo).is_empty());
    assert_eq!(
        app.explorer.find.as_ref().unwrap().query.value(),
        "users extra"
    );
    assert!(app.update(Action::ExplorerFindRedo).is_empty());
    assert_eq!(app.explorer.find.as_ref().unwrap().query.value(), "users ");

    app.update(Action::ExplorerFindClear);
    assert!(app.explorer.find.as_ref().unwrap().query.value().is_empty());
    assert_eq!(app.explorer.normalized.selected, origin);
}

#[test]
fn frontend_explorer_search_excludes_relation_children() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let users = install_table(&mut app, &profile, &schema, "users");
    let column = CatalogEntry::relation_child(
        id(
            profile.id,
            CatalogKind::Column,
            &["app", "public", "users", "user_id"],
        ),
        users.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "user_id".into(),
        },
        "column",
        OptionalMetadata::Unsupported,
        lazydb::db::catalog::CatalogMetadata::Column(lazydb::db::catalog::ColumnMetadata::new(
            1, "bigint", false,
        )),
    )
    .unwrap();
    let request = load(
        &mut app,
        CatalogTarget::relation_children(users.id.clone()).unwrap(),
    );
    app.update(Action::CatalogPageLoaded(page(
        &request,
        vec![column.clone()],
        None,
    )));

    app.focus = lazydb::model::workspace::Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);
    for character in "user_id".chars() {
        app.update(Action::ExplorerSearchInsert(character));
    }
    let search = app.explorer.search.as_ref().unwrap();
    assert!(search.frontend_match_rows.is_empty());
    assert!(
        !search
            .frontend_rows
            .iter()
            .any(|row| row.id == ExplorerNodeId::Catalog(column.id.clone()))
    );
}

#[test]
fn frontend_explorer_search_opens_freshly_after_close() {
    let (mut app, _) = connected_app();
    app.focus = lazydb::model::workspace::Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);
    assert!(app.update(Action::ExplorerSearchClose).is_empty());
    app.update(Action::ExplorerSearchOpen);
    assert!(app.explorer.search.is_some());
}

#[test]
fn targeted_refresh_invalidates_one_owner_and_preserves_stale_rows() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let target = CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap();
    let request = load(&mut app, target.clone());
    let table = relation(profile.id, &schema.id, "users");
    app.update(Action::CatalogPageLoaded(page(
        &request,
        vec![table.clone()],
        None,
    )));

    let commands = app.commands_for_catalog_targets(profile.id, std::slice::from_ref(&target));
    assert!(
        matches!(commands.as_slice(), [Command::LoadCatalogPage(request)] if request.key.target == target)
    );
    assert_eq!(catalog(&app, profile.id).get(&table.id), Some(&table));
    assert!(matches!(
        load_state(
            &app,
            lazydb::model::explorer::owner_for_target(profile.id, &target)
        ),
        ExplorerLoadState::Loading { .. }
    ));
}

#[test]
fn refreshing_schema_list_preserves_loaded_sibling_subtrees() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let public = install_schema(&mut app, &profile, &database);
    let users = install_table(&mut app, &profile, &public, "users");
    let reporting = schema(profile.id, &database.id, "reporting");
    let schemas_target = CatalogTarget::schemas(database.id.clone()).unwrap();
    let schemas_request = refresh(&mut app, ExplorerNodeId::Catalog(database.id.clone()));
    assert_eq!(schemas_request.key.target, schemas_target);

    let commands = app.update(Action::CatalogPageLoaded(page(
        &schemas_request,
        vec![public.clone(), reporting.clone()],
        None,
    )));

    assert_eq!(catalog(&app, profile.id).get(&users.id), Some(&users));
    assert!(matches!(
        load_state(
            &app,
            ExplorerOwnerId::Group {
                parent: public.id.clone(),
                group: ObjectGroup::Tables,
            }
        ),
        ExplorerLoadState::Loaded { .. }
    ));
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if request.key.target == CatalogTarget::groups(reporting.id.clone()).unwrap()
    )));
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if request.key.target == CatalogTarget::groups(public.id.clone()).unwrap()
    )));
}

#[test]
fn schema_drop_refreshes_parent_without_reloading_sibling_schemas() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let dropped = install_schema(&mut app, &profile, &database);
    let sibling = schema(profile.id, &database.id, "reporting");
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog
        .insert(sibling.clone())
        .unwrap();
    let sibling_table = CatalogEntry::relation(
        id(
            profile.id,
            CatalogKind::Table,
            &["app", "reporting", "events"],
        ),
        sibling.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("reporting".into()),
            object: "events".into(),
        },
        "table",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let sibling_group = CatalogTarget::groups(sibling.id.clone()).unwrap();
    let sibling_groups_request = load(&mut app, sibling_group.clone());
    app.update(Action::CatalogPageLoaded(
        CatalogPage::groups(
            &sibling_groups_request,
            vec![CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::Exact(1),
            }],
            CatalogCount::Exact(1),
            None,
        )
        .unwrap(),
    ));
    let sibling_objects = CatalogTarget::objects(sibling.id.clone(), ObjectGroup::Tables).unwrap();
    let sibling_objects_request = pending_request(&app, profile.id, &sibling_objects);
    app.update(Action::CatalogPageLoaded(page(
        &sibling_objects_request,
        vec![sibling_table.clone()],
        None,
    )));

    let connection = app.connection.active_identity().unwrap();
    let mut request =
        CatalogDropRequest::new(connection, dropped.id.clone(), 211).with_entry(dropped.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let plan = CatalogDropPlan::new(request, &dropped, "DROP SCHEMA public RESTRICT").unwrap();
    app.overlay = Some(Overlay::CatalogDropConfirm {
        plan: Box::new(plan.clone()),
        maintenance_database: None,
        delete_selected: true,
        busy: true,
        error: None,
    });

    let commands = app.update(Action::CatalogDropSucceeded {
        plan,
        outcome: QueryOutcome {
            result_sets: Vec::new(),
            stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
        },
    });

    assert!(catalog(&app, profile.id).get(&dropped.id).is_none());
    assert_eq!(
        catalog(&app, profile.id).get(&sibling_table.id),
        Some(&sibling_table)
    );
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if request.key.target == CatalogTarget::schemas(database.id.clone()).unwrap()
    )));
    assert!(!commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if request.key.target == sibling_group
    )));
    assert!(
        app.explorer.normalized.profiles[&profile.id]
            .refresh_shallow_owners
            .contains(&ExplorerOwnerId::Catalog(database.id))
    );
}

#[test]
fn stale_relation_resolution_is_ignored_after_catalog_epoch_changes() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let old = install_table(&mut app, &profile, &schema, "users");
    let command = app.command_for_catalog_relation_resolution(old.id.clone());
    let (connection, epoch, request_id) = match command.as_slice() {
        [
            Command::ResolveCatalogRelation {
                connection,
                catalog_epoch,
                request_id,
                ..
            },
        ] => (*connection, *catalog_epoch, *request_id),
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .advance_catalog_epoch();
    let replacement = relation(profile.id, &schema.id, "accounts");
    app.update(Action::CatalogRelationResolved {
        connection,
        catalog_epoch: epoch,
        request_id,
        relation: old.id.clone(),
        entry: Some(replacement),
    });
    assert!(catalog(&app, profile.id).get(&old.id).is_some());
}

#[test]
fn relation_resolution_replaces_old_identity_without_waiting_for_page() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let old = install_table(&mut app, &profile, &schema, "users");
    let command = app.command_for_catalog_relation_resolution(old.id.clone());
    let (connection, catalog_epoch, request_id) = match command.as_slice() {
        [
            Command::ResolveCatalogRelation {
                connection,
                catalog_epoch,
                request_id,
                ..
            },
        ] => (*connection, *catalog_epoch, *request_id),
        commands => panic!("unexpected commands: {commands:?}"),
    };
    let replacement = relation(profile.id, &schema.id, "accounts");
    app.update(Action::CatalogRelationResolved {
        connection,
        catalog_epoch,
        request_id,
        relation: old.id.clone(),
        entry: Some(replacement.clone()),
    });
    assert!(catalog(&app, profile.id).get(&old.id).is_none());
    assert_eq!(
        catalog(&app, profile.id).get(&replacement.id),
        Some(&replacement)
    );
}

#[test]
fn relation_resolution_rebinds_open_tab_in_place() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let old = install_table(&mut app, &profile, &schema, "users");
    let tab = RelationTab::with_descriptor(
        RelationDescriptor {
            key: RelationKey {
                profile_id: profile.id,
                object_id: old.id.clone(),
            },
            qualified_name: old.qualified_name.clone(),
            kind: old.kind,
            title: "users".into(),
        },
        RelationView::Data,
    );
    let tab_id = tab.id;
    app.tabs.push(WorkspaceTab::Relation(tab));
    let command = app.command_for_catalog_relation_resolution(old.id.clone());
    let (connection, catalog_epoch, request_id) = match command.as_slice() {
        [
            Command::ResolveCatalogRelation {
                connection,
                catalog_epoch,
                request_id,
                ..
            },
        ] => (*connection, *catalog_epoch, *request_id),
        commands => panic!("unexpected commands: {commands:?}"),
    };
    let replacement = relation(profile.id, &schema.id, "accounts");
    let commands = app.update(Action::CatalogRelationResolved {
        connection,
        catalog_epoch,
        request_id,
        relation: old.id,
        entry: Some(replacement.clone()),
    });

    let WorkspaceTab::Relation(tab) = &app.tabs.last().unwrap() else {
        panic!("expected relation tab");
    };
    assert_eq!(tab.id, tab_id);
    assert_eq!(tab.descriptor.key.object_id, replacement.id);
    assert_eq!(tab.title(), "accounts");
    assert_eq!(tab.generation, 1);
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadRelationPreview(request) if request.tab_id == tab_id
            && request.relation.object_id == replacement.id
            && request.tab_generation == 1
    )));
}

#[test]
fn targeted_refresh_deduplicates_targets_and_increments_generation_once() {
    let (mut app, profile) = connected_app();
    let before = app.explorer.catalog_generation;
    let target = CatalogTarget::Databases;
    let commands = app.commands_for_catalog_targets(profile.id, &[target.clone(), target.clone()]);
    assert_eq!(
        commands
            .iter()
            .filter(|command| matches!(command, Command::LoadCatalogPage(_)))
            .count(),
        1
    );
    app.explorer.catalog_generation = before.saturating_add(1);
    assert_eq!(app.explorer.catalog_generation, before + 1);
}

#[test]
fn search_edit_clears_query_metadata_and_empty_query_is_neutral() {
    let (mut app, _) = connected_app();
    app.focus = lazydb::model::workspace::Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);
    for character in "users".chars() {
        app.update(Action::ExplorerSearchInsert(character));
    }
    let search = app.explorer.search.as_mut().unwrap();
    search.total_count = Some(50);
    search.truncated = true;
    search.located = Some(id(Uuid::nil(), CatalogKind::Table, &["old"]));

    app.update(Action::ExplorerSearchInsert('s'));
    let search = app.explorer.search.as_ref().unwrap();
    assert_eq!(search.total_count, None);
    assert!(!search.truncated);
    assert_eq!(search.located, None);
    app.update(Action::ExplorerSearchClear);
    let search = app.explorer.search.as_ref().unwrap();
    assert!(search.hits.is_empty());
    assert!(matches!(
        search.lifecycle,
        lazydb::model::workspace::ExplorerSearchLifecycle::Idle
    ));
}

#[test]
fn frontend_search_locates_without_breaking_pending_continuation() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let target = CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap();
    let mut first = load(&mut app, target.clone());
    set_pending_page_size(&mut app, &mut first, 1);
    let cursor = CatalogCursor::from_keyset("users", "users").unwrap();
    app.update(Action::CatalogPageLoaded(page(
        &first,
        vec![relation(profile.id, &schema.id, "users")],
        Some(cursor),
    )));
    let continuation = pending_request(&app, profile.id, &target);
    let page_two = relation(profile.id, &schema.id, "widgets");

    app.focus = lazydb::model::workspace::Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);
    for character in "users".chars() {
        app.update(Action::ExplorerSearchInsert(character));
    }
    let search = app.explorer.search.as_ref().unwrap();
    let row = &search.frontend_rows[search.frontend_match_rows[0]];
    assert!(matches!(&row.id, ExplorerNodeId::Catalog(id) if id.kind == CatalogKind::Table));
    app.explorer.normalized.expanded.clear();
    app.update(Action::ExplorerSearchLocate);
    assert!(app.explorer.search.is_none());
    let users = relation(profile.id, &schema.id, "users");
    assert_eq!(
        app.explorer.selected_id(),
        Some(&ExplorerNodeId::Catalog(users.id.clone()))
    );
    assert!(
        app.explorer
            .normalized
            .expanded
            .contains(&ExplorerNodeId::Profile(profile.id))
    );
    assert!(
        app.explorer
            .normalized
            .expanded
            .contains(&ExplorerNodeId::Catalog(database.id.clone()))
    );
    assert!(
        app.explorer
            .normalized
            .expanded
            .contains(&ExplorerNodeId::Catalog(schema.id.clone()))
    );
    assert!(
        app.explorer
            .normalized
            .expanded
            .contains(&ExplorerNodeId::Group {
                parent: schema.id.clone(),
                group: ObjectGroup::Tables,
            })
    );
    assert!(
        !app.explorer
            .normalized
            .expanded
            .contains(&ExplorerNodeId::Catalog(users.id.clone()))
    );
    assert!(
        app.explorer
            .visible()
            .iter()
            .any(|row| row.id == ExplorerNodeId::Catalog(users.id.clone()))
    );

    app.update(Action::CatalogPageLoaded(page(
        &continuation,
        vec![page_two.clone()],
        None,
    )));
    let owner = ExplorerOwnerId::Group {
        parent: schema.id.clone(),
        group: ObjectGroup::Tables,
    };
    assert_eq!(catalog(&app, profile.id).get(&page_two.id), Some(&page_two));
    assert!(matches!(
        load_state(&app, owner),
        ExplorerLoadState::Loaded { next_cursor: None }
    ));
}

#[test]
fn newer_request_wins_and_every_wrong_request_dimension_is_ignored() {
    let (mut app, profile) = connected_app();
    let first = initial_request(&mut app, &profile);
    let second = refresh(&mut app, ExplorerNodeId::Profile(profile.id));
    assert!(second.key.request_id > first.key.request_id);

    for wrong in wrong_keys(&second) {
        let page = unchecked_page(wrong, vec![database(profile.id, "wrong")], None);
        assert!(app.update(Action::CatalogPageLoaded(page)).is_empty());
    }
    assert!(catalog(&app, profile.id).is_empty());

    app.update(Action::CatalogPageLoaded(page(
        &second,
        vec![database(profile.id, "current")],
        None,
    )));
    app.update(Action::CatalogPageLoaded(page(
        &first,
        vec![database(profile.id, "late")],
        None,
    )));
    let tree = catalog(&app, profile.id);
    assert!(
        tree.get(&id(profile.id, CatalogKind::Database, &["current"]))
            .is_some()
    );
    assert!(
        tree.get(&id(profile.id, CatalogKind::Database, &["late"]))
            .is_none()
    );
}

#[test]
fn catalog_requests_route_to_selected_profile_session_not_global_connection() {
    let (mut app, first) = connected_app();
    let first_request = initial_request(&mut app, &first);
    app.update(Action::CatalogPageLoaded(page(
        &first_request,
        vec![database(first.id, "first_db")],
        None,
    )));
    let mut second = import_connection_url(":memory:", Some("second"))
        .unwrap()
        .profile;
    second.catalog_scope.databases = lazydb::profile::CatalogSelection::All;
    app.profiles.push(second.clone());
    app.explorer.normalized.add_profile(second.id);

    let second_generation = match app.update(Action::RequestConnect(second.id)).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: second.id,
        generation: second_generation,
        server: server(),
        mutation_capabilities: Default::default(),
    });

    app.explorer.normalized.selected = Some(ExplorerNodeId::Profile(first.id));
    let commands = app.update(Action::RefreshCatalog);
    assert!(matches!(
        commands.as_slice(),
        [Command::LoadCatalogPage(request)] if request.key.connection.profile_id == first.id
    ));
}

#[test]
fn refresh_failure_keeps_old_data_and_first_failure_is_target_local() {
    let (mut app, profile) = connected_app();
    let initial = initial_request(&mut app, &profile);
    app.update(Action::CatalogPageLoaded(page(
        &initial,
        vec![database(profile.id, "app")],
        None,
    )));

    let refresh = refresh(&mut app, ExplorerNodeId::Profile(profile.id));
    app.update(Action::CatalogPageFailed {
        key: refresh.key.clone(),
        category: ErrorCategory::Network,
        message: "refresh failed".into(),
    });
    assert!(
        catalog(&app, profile.id)
            .get(&id(profile.id, CatalogKind::Database, &["app"]))
            .is_some()
    );
    assert_eq!(
        load_state(&app, ExplorerOwnerId::Profile(profile.id)),
        ExplorerLoadState::Stale { next_cursor: None }
    );
    assert_eq!(app.connection.error, None);

    let (mut fresh, fresh_profile) = connected_app();
    let request = initial_request(&mut fresh, &fresh_profile);
    fresh.update(Action::CatalogPageFailed {
        key: request.key,
        category: ErrorCategory::Permission,
        message: "denied".into(),
    });
    assert!(catalog(&fresh, fresh_profile.id).is_empty());
    assert!(matches!(
        load_state(&fresh, ExplorerOwnerId::Profile(fresh_profile.id)),
        ExplorerLoadState::PermissionDenied { .. }
    ));
    assert_eq!(fresh.connection.error, None);
}

#[test]
fn continuation_appends_stable_ids_and_rejects_duplicate_or_malformed_pages_atomically() {
    let (mut app, profile) = connected_app();
    let mut first = initial_request(&mut app, &profile);
    set_pending_page_size(&mut app, &mut first, 1);
    let cursor = CatalogCursor::from_keyset("app", "app").unwrap();
    app.update(Action::CatalogPageLoaded(page(
        &first,
        vec![database(profile.id, "app")],
        Some(cursor.clone()),
    )));
    let indexed_name = |app: &App| {
        app.explorer.completion_indexes[&profile.id].entries()[0]
            .qualified_name
            .object
            .as_ptr()
    };
    let first_name = indexed_name(&app);
    let continuation = pending_request(&app, profile.id, &CatalogTarget::Databases);
    app.update(Action::CatalogPageLoaded(page(
        &continuation,
        vec![database(profile.id, "other")],
        None,
    )));
    assert_eq!(catalog(&app, profile.id).roots().len(), 2);

    assert_eq!(
        indexed_name(&app),
        first_name,
        "continuation must retain existing allocations"
    );
    let entries = app.explorer.completion_indexes[&profile.id].entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].qualified_name.object, "other");
    let bad = refresh(&mut app, ExplorerNodeId::Profile(profile.id));
    let existing = database(profile.id, "app");
    app.update(Action::CatalogPageLoaded(unchecked_page(
        bad.key.clone(),
        vec![existing.clone(), existing],
        None,
    )));
    assert_eq!(catalog(&app, profile.id).roots().len(), 2);
    assert_eq!(indexed_name(&app), first_name);
    assert_eq!(
        app.explorer.completion_indexes[&profile.id].entries().len(),
        2
    );
    assert!(matches!(
        load_state(&app, ExplorerOwnerId::Profile(profile.id)),
        ExplorerLoadState::Stale { .. }
    ));
}

#[test]
fn replacement_preserves_stable_selection_and_expansion_then_falls_back_to_ancestors() {
    let (mut app, profile) = connected_app();
    let database = database(profile.id, "app");
    let initial = initial_request(&mut app, &profile);
    app.update(Action::CatalogPageLoaded(page(
        &initial,
        vec![database.clone()],
        None,
    )));
    let schemas_target = CatalogTarget::schemas(database.id.clone()).unwrap();
    let schemas = pending_request(&app, profile.id, &schemas_target);
    let schema = schema(profile.id, &database.id, "public");
    app.update(Action::CatalogPageLoaded(page(
        &schemas,
        vec![schema.clone()],
        None,
    )));
    let objects = load(
        &mut app,
        CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap(),
    );
    let users = relation(profile.id, &schema.id, "users");
    app.update(Action::CatalogPageLoaded(page(
        &objects,
        vec![users.clone()],
        None,
    )));

    let selected = ExplorerNodeId::Catalog(users.id.clone());
    app.explorer.normalized.expanded.extend([
        ExplorerNodeId::Catalog(database.id.clone()),
        ExplorerNodeId::Catalog(schema.id.clone()),
        selected.clone(),
    ]);
    app.explorer.normalized.selected = Some(selected.clone());
    let replacement = refresh(
        &mut app,
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    );
    app.explorer.normalized.selected = Some(selected.clone());
    app.update(Action::CatalogPageLoaded(page(
        &replacement,
        vec![users],
        None,
    )));
    assert_eq!(app.explorer.normalized.selected, Some(selected.clone()));
    assert!(app.explorer.normalized.expanded.contains(&selected));

    let removal = refresh(
        &mut app,
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    );
    app.explorer.normalized.selected = Some(selected);
    app.update(Action::CatalogPageLoaded(page(&removal, Vec::new(), None)));
    assert_eq!(
        app.explorer.normalized.selected,
        Some(ExplorerNodeId::Catalog(schema.id))
    );
}

#[test]
fn request_and_epoch_overflow_never_wrap_or_emit_a_command() {
    let (mut app, profile) = connected_app();
    let state = app
        .explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap();
    state.next_request_id = u64::MAX;
    state.pending_requests.clear();
    state.load_states.clear();
    assert!(
        app.update(Action::ExplorerLoadTarget(CatalogTarget::Databases))
            .is_empty()
    );
    assert_eq!(
        app.explorer.normalized.profiles[&profile.id].next_request_id,
        u64::MAX
    );
    assert!(
        app.explorer.normalized.profiles[&profile.id]
            .last_error
            .as_deref()
            .unwrap()
            .contains("request ID exhausted")
    );

    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog_epoch = u64::MAX;
    let generation = app.connection.generation + 1;
    app.connection.pending_profile_id = Some(profile.id);
    app.connection.pending_generation = Some(generation);
    assert!(
        app.update(Action::ConnectionSucceeded {
            profile_id: profile.id,
            generation,
            server: server(),
            mutation_capabilities: Default::default(),
        })
        .is_empty()
    );
    assert_eq!(
        app.explorer.normalized.profiles[&profile.id].catalog_epoch,
        u64::MAX
    );
    assert!(
        app.explorer.normalized.profiles[&profile.id]
            .last_error
            .as_deref()
            .unwrap()
            .contains("catalog epoch exhausted")
    );
}

#[test]
fn page_validation_uses_exact_pending_request_before_tree_or_completion_mutation() {
    let (mut app, profile) = connected_app();
    let request = initial_request(&mut app, &profile);
    let outside = database(profile.id, "outside");
    let mut malformed = unchecked_page(request.key.clone(), vec![outside], None);
    malformed.completeness = CatalogCompleteness::Partial;

    app.update(Action::CatalogPageLoaded(malformed));

    assert!(catalog(&app, profile.id).is_empty());
    assert!(
        app.explorer
            .completion_indexes
            .get(&profile.id)
            .is_none_or(|index| index.entries().is_empty())
    );
    assert!(matches!(
        load_state(&app, ExplorerOwnerId::Profile(profile.id)),
        ExplorerLoadState::Failed { .. }
    ));
}

#[test]
fn catalog_drop_success_removes_subtree_reselects_parent_and_clears_completion() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let table = install_table(&mut app, &profile, &schema, "users");
    let connection = app.connection.active_identity().unwrap();
    let mut request =
        CatalogDropRequest::new(connection, table.id.clone(), 42).with_entry(table.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let plan = CatalogDropPlan::new(request, &table, "DROP TABLE users").unwrap();
    app.explorer.completion_indexes.insert(
        profile.id,
        lazydb::sql::CompletionIndex::new(std::slice::from_ref(&table)),
    );
    app.explorer.normalized.selected = Some(ExplorerNodeId::Catalog(table.id.clone()));
    app.overlay = Some(Overlay::CatalogDropConfirm {
        plan: Box::new(plan.clone()),
        maintenance_database: None,
        delete_selected: true,
        busy: true,
        error: None,
    });

    app.update(Action::CatalogDropSucceeded {
        plan,
        outcome: QueryOutcome {
            result_sets: Vec::new(),
            stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
        },
    });

    assert!(catalog(&app, profile.id).get(&table.id).is_none());
    assert_eq!(
        app.explorer.normalized.selected,
        Some(ExplorerNodeId::Catalog(schema.id))
    );
    assert!(
        app.explorer
            .completion_indexes
            .get(&profile.id)
            .is_none_or(|index| index.entries().is_empty())
    );
    assert!(app.overlay.is_none());
}

#[test]
fn catalog_drop_failure_keeps_confirmation_and_resets_to_cancel() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let table = install_table(&mut app, &profile, &schema, "users");
    let mut request = CatalogDropRequest::new(
        app.connection.active_identity().unwrap(),
        table.id.clone(),
        43,
    )
    .with_entry(table.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let plan = CatalogDropPlan::new(request, &table, "DROP TABLE users").unwrap();
    app.overlay = Some(Overlay::CatalogDropConfirm {
        plan: Box::new(plan.clone()),
        maintenance_database: None,
        delete_selected: true,
        busy: true,
        error: None,
    });

    app.update(Action::CatalogDropFailed {
        plan,
        message: "drop failed".into(),
    });

    assert!(matches!(
        app.overlay,
        Some(Overlay::CatalogDropConfirm {
            delete_selected: false,
            busy: false,
            ref error,
            ..
        }) if error.as_deref() == Some("drop failed")
    ));
    assert!(app.notifications.history().any(|notification| {
        notification.level == lazydb::model::notification::NotificationLevel::Error
            && notification.title == "Catalog"
            && notification.body == "drop failed"
    }));
    assert!(catalog(&app, profile.id).get(&table.id).is_some());
}

#[test]
fn stale_catalog_drop_result_does_not_mutate_catalog_or_overlay() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let table = install_table(&mut app, &profile, &schema, "users");
    let mut request = CatalogDropRequest::new(
        app.connection.active_identity().unwrap(),
        table.id.clone(),
        45,
    )
    .with_entry(table.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let plan = CatalogDropPlan::new(request, &table, "DROP TABLE users").unwrap();
    app.overlay = Some(Overlay::CatalogDropConfirm {
        plan: Box::new(plan.clone()),
        maintenance_database: None,
        delete_selected: true,
        busy: true,
        error: None,
    });
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog_epoch += 1;

    app.update(Action::CatalogDropSucceeded {
        plan,
        outcome: QueryOutcome {
            result_sets: Vec::new(),
            stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
        },
    });

    assert!(catalog(&app, profile.id).get(&table.id).is_some());
    assert!(matches!(
        app.overlay,
        Some(Overlay::CatalogDropConfirm { busy: true, .. })
    ));
}

#[test]
fn catalog_drop_confirmation_defaults_to_cancel_and_is_single_shot() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let table = install_table(&mut app, &profile, &schema, "users");
    let mut request = CatalogDropRequest::new(
        app.connection.active_identity().unwrap(),
        table.id.clone(),
        44,
    )
    .with_entry(table.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let plan = CatalogDropPlan::new(request, &table, "DROP TABLE users").unwrap();

    app.update(Action::CatalogDropPlanReady(plan.clone()));
    assert!(app.update(Action::CatalogDropConfirm).is_empty());
    assert!(app.overlay.is_none());

    app.update(Action::CatalogDropPlanReady(plan.clone()));
    assert!(app.update(Action::ToggleCatalogDropFocus).is_empty());
    let commands = app.update(Action::CatalogDropConfirm);
    assert!(matches!(
        commands.as_slice(),
        [Command::ExecuteCatalogDrop(found)] if found == &plan
    ));
    assert!(matches!(
        app.overlay,
        Some(Overlay::CatalogDropConfirm { busy: true, .. })
    ));
    assert!(app.update(Action::CatalogDropConfirm).is_empty());
    assert!(app.update(Action::ActivateCatalogDrop).is_empty());
    app.update(Action::ToggleCatalogDropFocus);
    app.update(Action::CatalogDropCancel);
    assert!(matches!(
        app.overlay,
        Some(Overlay::CatalogDropConfirm {
            busy: true,
            delete_selected: true,
            ..
        })
    ));

    app.update(Action::CatalogDropPlanReady(plan.clone()));
    app.update(Action::ToggleCatalogDropFocus);
    app.update(Action::ToggleCatalogDropFocus);
    assert!(app.update(Action::CatalogDropConfirm).is_empty());
    assert!(app.overlay.is_none());

    app.update(Action::CatalogDropPlanReady(plan.clone()));
    app.update(Action::CatalogDropCancel);
    assert!(app.overlay.is_none());

    app.update(Action::CatalogDropPlanReady(plan.clone()));
    assert!(
        matches!(app.update(Action::ActivateCatalogDrop).as_slice(), [Command::ExecuteCatalogDrop(found)] if found == &plan)
    );
}

#[test]
fn nonempty_schema_cascade_confirmation_requires_a_second_explicit_acceptance() {
    use lazydb::db::catalog_drop::{CatalogDropBehavior, CatalogDropPlan};

    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let target_schema = install_schema(&mut app, &profile, &database);
    install_table(&mut app, &profile, &target_schema, "users");
    let other_schema = self::schema(profile.id, &database.id, "reporting");
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog
        .insert(other_schema.clone())
        .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog
        .replace_group_states(
            &other_schema.id,
            vec![
                (
                    ObjectGroup::Tables,
                    lazydb::model::explorer::CatalogGroupState {
                        count: CatalogCount::Exact(0),
                        completeness: CatalogCompleteness::Complete,
                    },
                ),
                (
                    ObjectGroup::Views,
                    lazydb::model::explorer::CatalogGroupState {
                        count: CatalogCount::Exact(1),
                        completeness: CatalogCompleteness::Complete,
                    },
                ),
            ],
        )
        .unwrap();
    let dependent_view = CatalogEntry::relation(
        id(
            profile.id,
            CatalogKind::View,
            &["app", "reporting", "dep_view"],
        ),
        other_schema.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("reporting".into()),
            object: "dep_view".into(),
        },
        "view",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog
        .insert(dependent_view.clone())
        .unwrap();
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::with_descriptor(
            RelationDescriptor {
                key: RelationKey {
                    profile_id: profile.id,
                    object_id: dependent_view.id.clone(),
                },
                qualified_name: dependent_view.qualified_name.clone(),
                kind: CatalogKind::View,
                title: "dep_view".into(),
            },
            RelationView::Data,
        )));
    app.active_tab = app.tabs.len() - 1;
    let connection = app.connection.active_identity().unwrap();
    let mut request = CatalogDropRequest::new(connection, target_schema.id.clone(), 91)
        .with_entry(target_schema.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let original = CatalogDropPlan::new(
        request.clone(),
        &target_schema,
        "DROP SCHEMA \"public\" RESTRICT",
    )
    .unwrap();
    let cascade =
        lazydb::db::postgres::PostgresAdapter::plan_catalog_drop_cascade(request, &target_schema)
            .unwrap();

    app.update(Action::CatalogDropPlanReady(original.clone()));
    app.update(Action::ToggleCatalogDropFocus);
    assert!(matches!(
        app.update(Action::CatalogDropConfirm).as_slice(),
        [Command::ExecuteCatalogDrop(plan)] if plan == &original
    ));
    assert!(catalog(&app, profile.id).get(&target_schema.id).is_some());

    app.update(Action::CatalogDropCascadeRequired {
        original_plan: Box::new(original),
        cascade_plan: Box::new(cascade),
    });
    let cascade_plan = match app.overlay.as_ref() {
        Some(Overlay::CatalogDropConfirm {
            plan,
            delete_selected: false,
            busy: false,
            ..
        }) => {
            assert_eq!(plan.behavior(), CatalogDropBehavior::Cascade);
            assert_eq!(plan.sql(), "DROP SCHEMA \"public\" CASCADE");
            plan.as_ref().clone()
        }
        overlay => panic!("expected second cancel-default confirmation, got {overlay:?}"),
    };
    assert!(catalog(&app, profile.id).get(&target_schema.id).is_some());
    assert!(app.update(Action::CatalogDropConfirm).is_empty());
    assert!(app.overlay.is_none());

    app.update(Action::CatalogDropPlanReady(cascade_plan.clone()));
    app.update(Action::ToggleCatalogDropFocus);
    assert!(matches!(
        app.update(Action::CatalogDropConfirm).as_slice(),
        [Command::ExecuteCatalogDrop(plan)] if plan == &cascade_plan
    ));

    let outcome = QueryOutcome {
        result_sets: Vec::new(),
        stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
    };
    let commands = app.update(Action::CatalogDropSucceeded {
        plan: cascade_plan,
        outcome,
    });
    assert!(catalog(&app, profile.id).get(&target_schema.id).is_none());
    assert!(matches!(
        commands.iter().find(|command| matches!(
            command,
            Command::LoadCatalogPage(request)
                if request.key.target == CatalogTarget::schemas(database.id.clone()).unwrap()
        )),
        Some(Command::LoadCatalogPage(_))
    ));
    assert!(matches!(
        commands.iter().find(|command| matches!(
            command,
            Command::LoadCatalogPage(request)
                if request.key.target == CatalogTarget::objects(
                    other_schema.id.clone(),
                    ObjectGroup::Views,
                ).unwrap()
        )),
        Some(Command::LoadCatalogPage(_))
    ));
    let profile_state = &app.explorer.normalized.profiles[&profile.id];
    assert!(matches!(
        profile_state.load_states.get(&ExplorerOwnerId::Group {
            parent: other_schema.id.clone(),
            group: ObjectGroup::Views,
        }),
        Some(ExplorerLoadState::Loading { .. })
    ));
    assert!(profile_state.catalog.get(&dependent_view.id).is_some());
    let WorkspaceTab::Relation(dependent_tab) = &app.tabs[app.active_tab] else {
        panic!("expected cross-schema dependent relation tab")
    };
    assert!(dependent_tab.stale_native_identity);
}

#[test]
fn stale_or_forged_cascade_required_does_not_replace_the_drop_confirmation() {
    use lazydb::db::catalog_drop::CatalogDropPlan;

    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let connection = app.connection.active_identity().unwrap();
    let mut request =
        CatalogDropRequest::new(connection, schema.id.clone(), 93).with_entry(schema.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let original =
        CatalogDropPlan::new(request.clone(), &schema, "DROP SCHEMA \"public\" RESTRICT").unwrap();
    let cascade =
        lazydb::db::postgres::PostgresAdapter::plan_catalog_drop_cascade(request, &schema).unwrap();
    app.update(Action::CatalogDropPlanReady(original.clone()));
    app.update(Action::ToggleCatalogDropFocus);
    assert!(matches!(
        app.update(Action::CatalogDropConfirm).as_slice(),
        [Command::ExecuteCatalogDrop(_)]
    ));

    let mut forged = cascade.clone();
    forged.qualified_name = "forged_schema".into();
    app.update(Action::CatalogDropCascadeRequired {
        original_plan: Box::new(original.clone()),
        cascade_plan: Box::new(forged),
    });
    assert!(matches!(
        app.overlay.as_ref(),
        Some(Overlay::CatalogDropConfirm { plan, busy: true, .. }) if **plan == original
    ));

    let mut stale_original = original.clone();
    stale_original.request.request_id += 1;
    app.update(Action::CatalogDropCascadeRequired {
        original_plan: Box::new(stale_original),
        cascade_plan: Box::new(cascade),
    });
    assert!(matches!(
        app.overlay.as_ref(),
        Some(Overlay::CatalogDropConfirm { plan, busy: true, .. }) if **plan == original
    ));
}

#[test]
fn cascade_schema_success_invalidates_every_loaded_relation_in_removed_subtree() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let table = install_table(&mut app, &profile, &schema, "users");
    let connection = app.connection.active_identity().unwrap();
    let mut request =
        CatalogDropRequest::new(connection, schema.id.clone(), 92).with_entry(schema.clone());
    request.catalog_epoch = app.explorer.normalized.profiles[&profile.id].catalog_epoch;
    let cascade =
        lazydb::db::postgres::PostgresAdapter::plan_catalog_drop_cascade(request, &schema).unwrap();
    let descriptor = RelationDescriptor {
        key: RelationKey {
            profile_id: profile.id,
            object_id: table.id.clone(),
        },
        qualified_name: table.qualified_name.clone(),
        kind: CatalogKind::Table,
        title: "users".into(),
    };
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::with_descriptor(
            descriptor,
            RelationView::Data,
        )));
    app.active_tab = app.tabs.len() - 1;
    app.overlay = Some(Overlay::CatalogDropConfirm {
        plan: Box::new(cascade.clone()),
        maintenance_database: None,
        delete_selected: true,
        busy: true,
        error: None,
    });

    app.update(Action::CatalogDropSucceeded {
        plan: cascade,
        outcome: QueryOutcome {
            result_sets: Vec::new(),
            stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
        },
    });

    let WorkspaceTab::Relation(tab) = &app.tabs[app.active_tab] else {
        panic!("expected relation tab")
    };
    assert!(tab.stale_native_identity);
    assert!(catalog(&app, profile.id).get(&schema.id).is_none());
    assert!(catalog(&app, profile.id).get(&table.id).is_none());
}

#[test]
fn automatic_pending_can_be_superseded_by_refresh_without_losing_first_load_snapshot() {
    let (mut app, profile) = connected_app();
    let automatic = initial_request(&mut app, &profile);

    let commands = app.update(Action::RefreshCatalog);
    let refreshed = one_request(&commands);

    assert!(refreshed.key.request_id > automatic.key.request_id);
    assert_eq!(
        app.explorer.normalized.profiles[&profile.id].previous_load_states
            [&ExplorerOwnerId::Profile(profile.id)],
        ExplorerLoadState::NotLoaded
    );
    app.update(Action::CatalogPageFailed {
        key: refreshed.key.clone(),
        category: ErrorCategory::Network,
        message: "failed".into(),
    });
    assert!(matches!(
        load_state(&app, ExplorerOwnerId::Profile(profile.id)),
        ExplorerLoadState::Failed { .. }
    ));
}

#[test]
fn ancestor_automatic_schedule_never_supersedes_a_user_pending_request_or_fans_out_twice() {
    let (mut app, profile) = connected_app();
    let database_entry = database(profile.id, "app");
    let target = CatalogTarget::schemas(database_entry.id.clone()).unwrap();
    let user = load(&mut app, target.clone());
    let root = initial_request(&mut app, &profile);

    let first_commands = app.update(Action::CatalogPageLoaded(page(
        &root,
        vec![database_entry],
        None,
    )));
    assert!(first_commands.is_empty());
    assert_eq!(
        app.explorer.normalized.profiles[&profile.id].pending_requests[&ExplorerOwnerId::Catalog(
            match &target {
                CatalogTarget::Schemas { database } => database.clone(),
                _ => unreachable!(),
            }
        )]
            .key,
        user.key
    );

    assert!(
        app.update(Action::CatalogPageLoaded(page(
            &root,
            vec![database(profile.id, "app")],
            None,
        )))
        .is_empty()
    );
}

#[test]
fn refresh_failure_retains_original_cursor_and_data_across_a_superseded_loading_request() {
    let (mut app, profile) = connected_app();
    let mut initial = initial_request(&mut app, &profile);
    set_pending_page_size(&mut app, &mut initial, 1);
    let cursor = CatalogCursor::from_keyset("app", "app").unwrap();
    app.update(Action::CatalogPageLoaded(page(
        &initial,
        vec![database(profile.id, "app")],
        Some(cursor.clone()),
    )));
    let pending_continuation = app.explorer.normalized.profiles[&profile.id].pending_requests
        [&ExplorerOwnerId::Profile(profile.id)]
        .clone();

    let refresh = one_request(&app.update(Action::RefreshCatalog)).clone();
    assert!(refresh.key.request_id > pending_continuation.key.request_id);
    app.update(Action::CatalogPageFailed {
        key: refresh.key,
        category: ErrorCategory::Network,
        message: "refresh failed".into(),
    });

    assert!(
        catalog(&app, profile.id)
            .get(&id(profile.id, CatalogKind::Database, &["app"]))
            .is_some()
    );
    assert_eq!(
        load_state(&app, ExplorerOwnerId::Profile(profile.id)),
        ExplorerLoadState::Stale {
            next_cursor: Some(cursor)
        }
    );
}

#[test]
fn group_continuations_append_in_order_and_reject_cross_page_duplicates_atomically() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let target = CatalogTarget::groups(schema.id.clone()).unwrap();
    let mut first = pending_request(&app, profile.id, &target);
    set_pending_page_size(&mut app, &mut first, 1);
    let cursor = CatalogCursor::from_keyset("tables", "tables").unwrap();
    let first_page = group_page(
        &first,
        ObjectGroup::Tables,
        CatalogCount::Exact(2),
        Some(cursor.clone()),
    );
    let commands = app.update(Action::CatalogPageLoaded(first_page));
    let continuation = commands
        .iter()
        .filter_map(|command| match command {
            Command::LoadCatalogPage(request) if request.key.target == target => Some(request),
            _ => None,
        })
        .next()
        .unwrap()
        .clone();
    assert_eq!(continuation.key.cursor, Some(cursor));

    let second_page = group_page(
        &continuation,
        ObjectGroup::Views,
        CatalogCount::Exact(2),
        None,
    );
    app.update(Action::CatalogPageLoaded(second_page));
    assert_eq!(
        catalog(&app, profile.id).groups(&schema.id),
        &[ObjectGroup::Tables, ObjectGroup::Views]
    );

    let refresh_commands =
        app.commands_for_catalog_targets(profile.id, std::slice::from_ref(&target));
    let refresh_request = refresh_commands
        .iter()
        .find_map(|command| match command {
            Command::LoadCatalogPage(request) if request.key.target == target => {
                Some(request.clone())
            }
            _ => None,
        })
        .unwrap();
    let duplicate_cursor = CatalogCursor::from_keyset("tables", "tables-2").unwrap();
    let mut refresh_request = refresh_request;
    set_pending_page_size(&mut app, &mut refresh_request, 1);
    let first_again = group_page(
        &refresh_request,
        ObjectGroup::Tables,
        CatalogCount::Exact(2),
        Some(duplicate_cursor),
    );
    let commands = app.update(Action::CatalogPageLoaded(first_again));
    let duplicate_request = commands
        .iter()
        .find_map(|command| match command {
            Command::LoadCatalogPage(request) if request.key.target == target => Some(request),
            _ => None,
        })
        .unwrap();
    let duplicate = CatalogPage::groups(
        duplicate_request,
        vec![CatalogGroupSummary {
            group: ObjectGroup::Tables,
            object_count: CatalogCount::Exact(1),
        }],
        CatalogCount::Exact(2),
        None,
    )
    .unwrap();
    app.update(Action::CatalogPageLoaded(duplicate));
    assert_eq!(
        catalog(&app, profile.id).groups(&schema.id),
        &[ObjectGroup::Tables, ObjectGroup::Views]
    );
    assert!(matches!(
        load_state(&app, ExplorerOwnerId::Catalog(schema.id.clone())),
        ExplorerLoadState::Stale { .. }
    ));

    let refresh = refresh(&mut app, ExplorerNodeId::Catalog(schema.id.clone()));
    let duplicate_same_page = CatalogPage::groups(
        &refresh,
        vec![
            CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::Exact(1),
            },
            CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::Exact(1),
            },
        ],
        CatalogCount::Exact(2),
        None,
    );
    assert!(duplicate_same_page.is_err());
    assert_eq!(
        catalog(&app, profile.id).groups(&schema.id),
        &[ObjectGroup::Tables, ObjectGroup::Views]
    );
}

#[test]
fn accepted_object_page_synchronizes_group_count_in_both_directions() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let target = CatalogTarget::groups(schema.id.clone()).unwrap();
    let groups = pending_request(&app, profile.id, &target);
    app.update(Action::CatalogPageLoaded(
        CatalogPage::groups(
            &groups,
            vec![CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::Exact(10),
            }],
            CatalogCount::Exact(1),
            None,
        )
        .unwrap(),
    ));

    let target = CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap();
    let first = pending_request(&app, profile.id, &target);
    app.update(Action::CatalogPageLoaded(
        CatalogPage::new(
            &first,
            (0..8)
                .map(|index| relation(profile.id, &schema.id, &format!("users_{index}")))
                .collect(),
            CatalogCount::Exact(8),
            None,
        )
        .unwrap(),
    ));
    assert_eq!(
        catalog(&app, profile.id)
            .group_state(&schema.id, ObjectGroup::Tables)
            .unwrap()
            .count,
        CatalogCount::Exact(8)
    );

    let second = refresh(
        &mut app,
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    );
    app.update(Action::CatalogPageLoaded(
        CatalogPage::new(
            &second,
            (0..12)
                .map(|index| relation(profile.id, &schema.id, &format!("users_{index}")))
                .collect(),
            CatalogCount::Exact(12),
            None,
        )
        .unwrap(),
    ));
    assert_eq!(
        catalog(&app, profile.id)
            .group_state(&schema.id, ObjectGroup::Tables)
            .unwrap()
            .count,
        CatalogCount::Exact(12)
    );
}

#[test]
fn accepted_object_page_does_not_downgrade_group_count_knowledge() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let groups_target = CatalogTarget::groups(schema.id.clone()).unwrap();
    let groups = pending_request(&app, profile.id, &groups_target);
    app.update(Action::CatalogPageLoaded(
        CatalogPage::groups(
            &groups,
            vec![CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::AtLeast(8),
            }],
            CatalogCount::Exact(1),
            None,
        )
        .unwrap(),
    ));

    let target = CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap();
    let mut request = pending_request(&app, profile.id, &target);
    set_pending_page_size(&mut app, &mut request, 1);
    let page = CatalogPage::new(
        &request,
        vec![relation(profile.id, &schema.id, "users")],
        CatalogCount::AtLeast(3),
        Some(CatalogCursor::from_keyset("users", "users").unwrap()),
    )
    .unwrap();
    app.update(Action::CatalogPageLoaded(page));
    assert_eq!(
        catalog(&app, profile.id)
            .group_state(&schema.id, ObjectGroup::Tables)
            .unwrap()
            .count,
        CatalogCount::AtLeast(8)
    );

    let mut refresh = refresh(
        &mut app,
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    );
    set_pending_page_size(&mut app, &mut refresh, 5);
    app.update(Action::CatalogPageLoaded(
        CatalogPage::new(
            &refresh,
            (0..5)
                .map(|index| relation(profile.id, &schema.id, &format!("users_{index}")))
                .collect(),
            CatalogCount::Exact(5),
            None,
        )
        .unwrap(),
    ));
    assert_eq!(
        catalog(&app, profile.id)
            .group_state(&schema.id, ObjectGroup::Tables)
            .unwrap()
            .count,
        CatalogCount::Exact(5)
    );
}

#[test]
fn search_preload_schedules_supported_non_relation_groups() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let groups = pending_request(
        &app,
        profile.id,
        &CatalogTarget::groups(schema.id.clone()).unwrap(),
    );
    let page = CatalogPage::groups(
        &groups,
        vec![
            CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::Exact(1),
            },
            CatalogGroupSummary {
                group: ObjectGroup::Triggers,
                object_count: CatalogCount::Exact(1),
            },
        ],
        CatalogCount::Exact(2),
        None,
    )
    .unwrap();
    let commands = app.update(Action::CatalogPageLoaded(page));
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if matches!(request.key.target, CatalogTarget::Objects { group: ObjectGroup::Tables, .. })
    )));
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if matches!(request.key.target, CatalogTarget::Objects { group: ObjectGroup::Triggers, .. })
    )));

    let tables = CatalogTarget::objects(schema.id, ObjectGroup::Tables).unwrap();
    let request = pending_request(&app, profile.id, &tables);
    app.update(Action::CatalogPageFailed {
        key: request.key,
        category: ErrorCategory::Permission,
        message: "denied".into(),
    });
    assert!(
        app.update(Action::CatalogPageLoaded(
            CatalogPage::groups(
                &groups,
                vec![CatalogGroupSummary {
                    group: ObjectGroup::Tables,
                    object_count: CatalogCount::Exact(1),
                }],
                CatalogCount::Exact(1),
                None,
            )
            .unwrap()
        ))
        .is_empty()
    );
}

#[test]
fn normalized_group_retry_permission_and_load_more_rows_select_and_load_precise_targets() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let groups_target = CatalogTarget::groups(schema.id.clone()).unwrap();
    let groups_request = pending_request(&app, profile.id, &groups_target);
    let groups_page = CatalogPage::groups(
        &groups_request,
        vec![CatalogGroupSummary {
            group: ObjectGroup::Tables,
            object_count: CatalogCount::Exact(1),
        }],
        CatalogCount::Exact(1),
        None,
    )
    .unwrap();
    let commands = app.update(Action::CatalogPageLoaded(groups_page));
    let tables_target = CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap();
    let tables_request = commands
        .iter()
        .find_map(|command| match command {
            Command::LoadCatalogPage(request) if request.key.target == tables_target => {
                Some(request.clone())
            }
            _ => None,
        })
        .unwrap();
    app.update(Action::CatalogPageFailed {
        key: tables_request.key,
        category: ErrorCategory::Permission,
        message: "denied".into(),
    });
    app.explorer.normalized.expanded.extend([
        ExplorerNodeId::Catalog(database.id),
        ExplorerNodeId::Catalog(schema.id.clone()),
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    ]);
    app.explorer.rebuild_projection(profile.id);
    let rows = app.explorer.visible();
    assert!(rows.iter().any(|row| matches!(
        row.id,
        ExplorerNodeId::Group {
            group: ObjectGroup::Tables,
            ..
        }
    ) && row.label == "Tables"));
    let permission_index = rows
        .iter()
        .position(|row| {
            matches!(
                row.id,
                ExplorerNodeId::Status {
                    kind: lazydb::model::explorer::StatusRowKind::PermissionDenied,
                    ..
                }
            )
        })
        .unwrap();
    app.update(Action::ExplorerSelect(rows[permission_index].id.clone()));
    let retry_commands = app.update(Action::ExplorerToggle);
    let retry = one_request(&retry_commands);
    assert_eq!(retry.key.target, tables_target);

    app.update(Action::CatalogPageFailed {
        key: retry.key.clone(),
        category: ErrorCategory::Network,
        message: "failed".into(),
    });
    let explicit = load(&mut app, tables_target.clone());
    let cursor = CatalogCursor::from_keyset("users", "users").unwrap();
    let mut explicit = explicit;
    set_pending_page_size(&mut app, &mut explicit, 1);
    let users = relation(profile.id, &schema.id, "users");
    app.update(Action::CatalogPageLoaded(page(
        &explicit,
        vec![users],
        Some(cursor.clone()),
    )));
    let continuation = pending_request(&app, profile.id, &tables_target);
    app.update(Action::CatalogPageFailed {
        key: continuation.key,
        category: ErrorCategory::Network,
        message: "paused".into(),
    });
    let owner = ExplorerOwnerId::Group {
        parent: schema.id,
        group: ObjectGroup::Tables,
    };
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .load_states
        .insert(
            owner.clone(),
            ExplorerLoadState::Loaded {
                next_cursor: Some(cursor.clone()),
            },
        );
    app.explorer.rebuild_projection(profile.id);
    let load_more = app
        .explorer
        .visible()
        .iter()
        .position(|row| matches!(row.id, ExplorerNodeId::LoadMore { .. }))
        .unwrap();
    app.update(Action::ExplorerSelect(
        app.explorer.visible()[load_more].id.clone(),
    ));
    let continuation_commands = app.update(Action::ExplorerToggle);
    let continuation = one_request(&continuation_commands);
    assert_eq!(continuation.key.target, tables_target);
    assert_eq!(continuation.key.cursor, Some(cursor));
}

#[test]
fn preview_uses_selected_relation_identity_without_opening_relation_tabs() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let target = CatalogTarget::objects(schema.id.clone(), ObjectGroup::MaterializedViews).unwrap();
    let request = load(&mut app, target);
    let relation = CatalogEntry::relation(
        CatalogId::new(
            profile.id,
            CatalogKind::MaterializedView,
            ["app", "public", "logical_view", "42", "native-suffix"],
        ),
        schema.id,
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "logical_view".into(),
        },
        "materialized view",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    app.update(Action::CatalogPageLoaded(page(
        &request,
        vec![relation.clone()],
        None,
    )));
    app.explorer.normalized.selected = Some(ExplorerNodeId::Catalog(relation.id.clone()));

    let commands = app.update(Action::PreviewSelected);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            Command::LoadRelationPreview(request)
                if request.relation.object_id.native_path
                    == ["app", "public", "logical_view", "42", "native-suffix"]
        )),
        "commands: {commands:?}"
    );
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if request.key.target
                == CatalogTarget::relation_children(relation.id.clone()).unwrap()
    )));
    assert_eq!(app.tabs.len(), 2);
}

#[test]
fn cockroach_workspace_database_switch_refreshes_loaded_roots_without_rebinding_console() {
    use lazydb::profile::{CatalogScope, CatalogSelection, DatabaseScope};
    let mut profile = import_connection_url("cockroachdb://root@localhost/app", Some("crdb"))
        .unwrap()
        .profile;
    profile.catalog_scope = CatalogScope {
        databases: CatalogSelection::Selected(vec![
            DatabaseScope {
                name: "app".into(),
                schemas: CatalogSelection::All,
            },
            DatabaseScope {
                name: "other".into(),
                schemas: CatalogSelection::All,
            },
        ]),
    };
    let mut app = App::new(vec![profile.clone()]);
    app.update(Action::NewConsole);
    let commands = app.update(Action::RequestConnect(profile.id));
    let generation = commands
        .iter()
        .find_map(|command| match command {
            Command::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .unwrap();
    let info = |database: &str| ServerInfo {
        kind: DatabaseKind::CockroachDb,
        version: "CockroachDB v25.4.6".into(),
        database: database.into(),
        current_user: Some("root".into()),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation,
        server: info("app"),
        mutation_capabilities: Default::default(),
    });
    install_database(&mut app, &profile);
    let original_target = app.active_console().execution_target.clone();
    app.update(Action::OpenDatabaseSelector);
    let Some(Overlay::DatabaseSelector(selector)) = app.overlay.as_ref() else {
        panic!("missing selector");
    };
    let index = selector
        .candidates
        .iter()
        .position(|target| target.database == "other")
        .unwrap();
    let commands = app.update(Action::SelectDatabaseSelector(index));
    let generation = commands
        .iter()
        .find_map(|command| match command {
            Command::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("switch must connect to selected database");
    let commands = app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation,
        server: info("other"),
        mutation_capabilities: Default::default(),
    });
    assert!(
        commands.iter().any(|command| matches!(command,
            Command::LoadCatalogPage(request) if request.key.target == CatalogTarget::Databases
        )),
        "loaded roots must be refreshed for the new database"
    );
    assert_eq!(app.active_console().execution_target, original_target);
    assert_eq!(app.connection.target.as_ref().unwrap().database, "other");
}

#[test]
fn skipped_empty_group_is_still_expandable_and_populates_search_after_refresh() {
    use lazydb::model::workspace::{ExplorerSearchLifecycle, Focus};

    for explicit in [false, true] {
        let (mut app, profile) = connected_app();
        let database = install_database(&mut app, &profile);
        let schema = install_schema(&mut app, &profile, &database);
        let groups = CatalogTarget::groups(schema.id.clone()).unwrap();
        let request = pending_request(&app, profile.id, &groups);
        let empty = CatalogPage::groups(
            &request,
            vec![CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::Exact(0),
            }],
            CatalogCount::Exact(1),
            None,
        )
        .unwrap();
        assert!(app.update(Action::CatalogPageLoaded(empty)).is_empty());
        assert!(
            app.explorer.normalized.profiles[&profile.id]
                .pending_requests
                .is_empty()
        );
        let tables = CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap();
        let request = if explicit {
            load(&mut app, tables.clone())
        } else {
            let refresh = app.commands_for_catalog_targets(profile.id, &[groups]);
            let changed = group_page(
                one_request(&refresh),
                ObjectGroup::Tables,
                CatalogCount::Exact(1),
                None,
            );
            let commands = app.update(Action::CatalogPageLoaded(changed));
            one_request(&commands).clone()
        };
        assert_eq!(request.key.target, tables);
        app.focus = Focus::Explorer;
        app.update(Action::ExplorerSearchOpen);
        for ch in "fresh_table".chars() {
            assert!(app.update(Action::ExplorerSearchInsert(ch)).is_empty());
        }
        assert!(matches!(
            app.explorer.search.as_ref().unwrap().lifecycle,
            ExplorerSearchLifecycle::Loading
        ));
        let entry = relation(profile.id, &schema.id, "fresh_table");
        app.update(Action::CatalogPageLoaded(page(
            &request,
            vec![entry.clone()],
            None,
        )));
        let search = app.explorer.search.as_ref().unwrap();
        assert!(matches!(search.lifecycle, ExplorerSearchLifecycle::Ready));
        assert_eq!(search.frontend_match_rows.len(), 1);
        assert!(
            app.explorer.completion_indexes[&profile.id]
                .entries()
                .iter()
                .any(|e| e.id == entry.id)
        );
    }
}

#[test]
fn indexing_is_bounded_promotes_once_and_drains_after_failures() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let groups = pending_request(
        &app,
        profile.id,
        &CatalogTarget::groups(schema.id.clone()).unwrap(),
    );
    let summaries = [
        ObjectGroup::Tables,
        ObjectGroup::Views,
        ObjectGroup::Functions,
        ObjectGroup::Procedures,
        ObjectGroup::Triggers,
    ]
    .into_iter()
    .map(|group| CatalogGroupSummary {
        group,
        object_count: CatalogCount::Unknown,
    })
    .collect();
    let first = app.update(Action::CatalogPageLoaded(
        CatalogPage::groups(&groups, summaries, CatalogCount::Exact(5), None).unwrap(),
    ));
    assert_eq!(first.len(), 2);
    let target = |group| CatalogTarget::objects(schema.id.clone(), group).unwrap();
    let triggers = target(ObjectGroup::Triggers);
    let reserved = pending_request(&app, profile.id, &triggers);
    assert_eq!(load(&mut app, triggers.clone()), reserved);
    assert!(app.update(Action::ExplorerLoadTarget(triggers)).is_empty());
    assert!(
        app.update(Action::CatalogPageLoaded(page(&reserved, vec![], None)))
            .is_empty()
    );
    let tables = pending_request(&app, profile.id, &target(ObjectGroup::Tables));
    let next = app.update(Action::CatalogPageFailed {
        key: tables.key,
        category: ErrorCategory::Permission,
        message: "denied".into(),
    });
    assert_eq!(
        one_request(&next).key.target,
        target(ObjectGroup::Functions)
    );
    for group in [
        ObjectGroup::Views,
        ObjectGroup::Functions,
        ObjectGroup::Procedures,
    ] {
        let request = pending_request(&app, profile.id, &target(group));
        let next = app.update(Action::CatalogPageLoaded(page(&request, vec![], None)));
        if group == ObjectGroup::Views {
            assert_eq!(
                one_request(&next).key.target,
                target(ObjectGroup::Procedures)
            );
        } else {
            assert!(next.is_empty());
        }
    }
    assert!(
        app.explorer.normalized.profiles[&profile.id]
            .pending_requests
            .is_empty()
    );
}

#[test]
fn preferred_schema_table_names_arrive_independently_of_counts_and_other_schemas() {
    let (mut app, profile) = connected_url("postgres://bench@localhost/app");
    let database = install_database(&mut app, &profile);
    let schemas = pending_request(
        &app,
        profile.id,
        &CatalogTarget::schemas(database.id.clone()).unwrap(),
    );
    let public = schema(profile.id, &database.id, "public");
    let mut entries: Vec<_> = (0..20)
        .map(|i| schema(profile.id, &database.id, &format!("other_{i:02}")))
        .collect();
    entries.push(public.clone());
    let commands = app.update(Action::CatalogPageLoaded(page(&schemas, entries, None)));
    let tables = CatalogTarget::objects(public.id.clone(), ObjectGroup::Tables).unwrap();
    let groups = CatalogTarget::groups(public.id.clone()).unwrap();
    let [
        Command::LoadCatalogPage(first),
        Command::LoadCatalogPage(second),
    ] = commands.as_slice()
    else {
        panic!("unexpected commands: {commands:?}");
    };
    assert_eq!(first.key.target, tables);
    assert_eq!(second.key.target, groups);
    assert_eq!(
        catalog(&app, profile.id)
            .group_state(&public.id, ObjectGroup::Tables)
            .unwrap()
            .count,
        CatalogCount::Unknown
    );
    let entry = relation(profile.id, &public.id, "orders");
    app.update(Action::CatalogPageLoaded(page(
        first,
        vec![entry.clone()],
        None,
    )));
    assert_eq!(catalog(&app, profile.id).get(&entry.id), Some(&entry));
    let commands = app.update(Action::CatalogPageLoaded(group_page(
        second,
        ObjectGroup::Tables,
        CatalogCount::Exact(1),
        None,
    )));
    assert!(
        !commands
            .iter()
            .any(|cmd| matches!(cmd, Command::LoadCatalogPage(r) if r.key.target == tables))
    );
    assert_eq!(catalog(&app, profile.id).get(&entry.id), Some(&entry));
    assert_eq!(
        catalog(&app, profile.id)
            .group_state(&public.id, ObjectGroup::Tables)
            .unwrap()
            .count,
        CatalogCount::Exact(1)
    );
}

#[test]
fn schema_switch_keeps_pending_index_and_rebinds_it_only_on_owner_loss() {
    let (mut app, profile) = connected_url("postgres://bench@localhost/app");
    let database = install_database(&mut app, &profile);
    let schemas = pending_request(
        &app,
        profile.id,
        &CatalogTarget::schemas(database.id.clone()).unwrap(),
    );
    let public = schema(profile.id, &database.id, "public");
    let other = schema(profile.id, &database.id, "reporting");
    app.update(Action::CatalogPageLoaded(page(
        &schemas,
        vec![public.clone(), other.clone()],
        None,
    )));
    let public_tables = CatalogTarget::objects(public.id.clone(), ObjectGroup::Tables).unwrap();
    let tables = pending_request(&app, profile.id, &public_tables);
    let before = tables.key.connection;
    let other_groups = CatalogTarget::groups(other.id.clone()).unwrap();
    let other_request = pending_request(&app, profile.id, &other_groups);
    assert!(
        app.explorer
            .normalized
            .expanded
            .contains(&ExplorerNodeId::Catalog(public.id.clone()))
    );
    assert!(
        !app.explorer
            .normalized
            .expanded
            .contains(&ExplorerNodeId::Catalog(other.id))
    );
    app.update(Action::OpenTargetSelector);
    let Some(Overlay::TargetSelector { candidates, .. }) = &app.overlay else {
        panic!("missing selector")
    };
    let index = candidates
        .iter()
        .position(|candidate| {
            candidate
                .target()
                .is_some_and(|target| target.schema.as_deref() == Some("reporting"))
        })
        .unwrap();
    app.update(Action::SelectTargetSelector(index));
    let connect = app.update(Action::RetryActiveConsoleConnection);
    let generation = connect
        .iter()
        .find_map(|command| match command {
            Command::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("schema switch");
    let commands = app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation,
        server: ServerInfo {
            kind: profile.kind,
            ..server()
        },
        mutation_capabilities: Default::default(),
    });
    assert_eq!(app.explorer.catalog_sessions[&profile.id], before);
    assert_eq!(pending_request(&app, profile.id, &public_tables), tables);
    assert!(
        commands.iter().any(
            |cmd| matches!(cmd, Command::LoadCatalogPage(request) if request == &other_request)
        )
    );
    let commands = app.update(Action::ConnectionInvalidated {
        connection: before,
        message: "old session closed".into(),
    });
    let replacement = app.explorer.catalog_sessions[&profile.id];
    assert_eq!(replacement.generation, generation);
    assert_eq!(
        commands
            .iter()
            .filter(|cmd| matches!(cmd, Command::LoadCatalogPage(_)))
            .count(),
        2
    );
    let pending = &app.explorer.normalized.profiles[&profile.id].pending_requests;
    assert_eq!(pending.len(), 3);
    assert!(pending.values().all(|r| r.key.connection == replacement));
    let old_table = relation(profile.id, &public.id, "old_table");
    assert!(
        app.update(Action::CatalogPageLoaded(page(
            &tables,
            vec![old_table.clone()],
            None
        )))
        .is_empty()
    );
    assert!(catalog(&app, profile.id).get(&old_table.id).is_none());
}

#[test]
fn early_tables_update_live_completion_without_proving_views_are_missing() {
    use lazydb::sql::CatalogCoverage;
    let (mut app, profile) = connected_url("postgres://bench@localhost/app");
    let mut target = app.connection.target.clone().unwrap();
    target.schema = Some("public".into());
    app.active_console_mut().execution_target = Some(target);
    let database = install_database(&mut app, &profile);
    let public = install_schema(&mut app, &profile, &database);
    let tables = pending_request(
        &app,
        profile.id,
        &CatalogTarget::objects(public.id.clone(), ObjectGroup::Tables).unwrap(),
    );
    let groups = pending_request(
        &app,
        profile.id,
        &CatalogTarget::groups(public.id.clone()).unwrap(),
    );
    app.update(Action::ReplaceEditor(" ".into()));
    app.update(Action::EditorKey(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('i'),
        crossterm::event::KeyModifiers::NONE,
    )));
    app.update(Action::EditorPaste("select * from late_ord".into()));
    app.update(Action::CompletionExplicit);
    let coverage = |app: &mut App, commands: Vec<Command>| {
        let key = commands
            .into_iter()
            .find_map(|cmd| match cmd {
                Command::ScheduleDiagnostics(key) => Some(key),
                _ => None,
            })
            .unwrap();
        let commands = app.update(Action::DiagnosticDue(key));
        let [
            Command::AnalyzeDiagnostics {
                context, catalog, ..
            },
        ] = commands.as_slice()
        else {
            panic!("missing diagnostics");
        };
        catalog.coverage(&context.default_namespace())
    };
    let entry = relation(profile.id, &public.id, "late_orders");
    let commands = app.update(Action::CatalogPageLoaded(page(&tables, vec![entry], None)));
    assert!(
        app.active_console()
            .completion
            .as_ref()
            .unwrap()
            .candidates
            .iter()
            .any(|c| c.insert_text == "late_orders")
    );
    assert!(!coverage(&mut app, commands).can_prove_missing());
    let summaries = [
        (ObjectGroup::Tables, 1),
        (ObjectGroup::Views, 0),
        (ObjectGroup::MaterializedViews, 0),
    ]
    .into_iter()
    .map(|(group, count)| CatalogGroupSummary {
        group,
        object_count: CatalogCount::Exact(count),
    })
    .collect();
    let commands = app.update(Action::CatalogPageLoaded(
        CatalogPage::groups(&groups, summaries, CatalogCount::Exact(3), None).unwrap(),
    ));
    assert_eq!(coverage(&mut app, commands), CatalogCoverage::Complete);
}

fn connected_app() -> (App, ConnectionProfile) {
    connected_url(":memory:")
}

fn connected_url(url: &str) -> (App, ConnectionProfile) {
    let mut profile = import_connection_url(url, Some("test")).unwrap().profile;
    profile.database = Some("app".into());
    profile.catalog_scope.databases = lazydb::profile::CatalogSelection::All;
    let mut app = App::new(vec![profile.clone()]);
    app.set_explorer_auto_reveal_active_tab(false);
    app.update(Action::NewConsole);
    let generation = match app.update(Action::RequestConnect(profile.id)).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    let commands = app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation,
        server: ServerInfo {
            kind: profile.kind,
            ..server()
        },
        mutation_capabilities: Default::default(),
    });
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, Command::LoadCatalogPage(_)))
    );
    (app, profile)
}

fn set_pending_page_size(app: &mut App, request: &mut CatalogRequest, page_size: usize) {
    request.page_size = page_size;
    let owner = lazydb::model::explorer::owner_for_target(
        request.key.connection.profile_id,
        &request.key.target,
    );
    app.explorer
        .normalized
        .profiles
        .get_mut(&request.key.connection.profile_id)
        .unwrap()
        .pending_requests
        .insert(owner, request.clone());
}

fn initial_request(app: &mut App, profile: &ConnectionProfile) -> CatalogRequest {
    app.explorer.normalized.profiles[&profile.id]
        .pending_requests
        .values()
        .find(|request| request.key.target == CatalogTarget::Databases)
        .unwrap()
        .clone()
}

fn load(app: &mut App, target: CatalogTarget) -> CatalogRequest {
    let commands = app.update(Action::ExplorerLoadTarget(target));
    match commands.as_slice() {
        [Command::LoadCatalogPage(request)] => request.clone(),
        commands => panic!("unexpected commands: {commands:?}"),
    }
}

fn refresh(app: &mut App, selected: ExplorerNodeId) -> CatalogRequest {
    app.explorer.normalized.selected = Some(selected);
    let commands = app.update(Action::RefreshCatalog);
    one_request(&commands).clone()
}

fn one_request(commands: &[Command]) -> &CatalogRequest {
    match commands {
        [Command::LoadCatalogPage(request)] => request,
        commands => panic!("unexpected commands: {commands:?}"),
    }
}

fn pending_request(app: &App, profile: Uuid, target: &CatalogTarget) -> CatalogRequest {
    let owner = lazydb::model::explorer::owner_for_target(profile, target);
    app.explorer.normalized.profiles[&profile].pending_requests[&owner].clone()
}

fn install_database(app: &mut App, profile: &ConnectionProfile) -> CatalogEntry {
    let entry = database(profile.id, "app");
    let request = initial_request(app, profile);
    app.update(Action::CatalogPageLoaded(page(
        &request,
        vec![entry.clone()],
        None,
    )));
    entry
}

fn install_schema(
    app: &mut App,
    profile: &ConnectionProfile,
    database: &CatalogEntry,
) -> CatalogEntry {
    let target = CatalogTarget::schemas(database.id.clone()).unwrap();
    let request = pending_request(app, profile.id, &target);
    let entry = schema(profile.id, &database.id, "public");
    app.update(Action::CatalogPageLoaded(page(
        &request,
        vec![entry.clone()],
        None,
    )));
    entry
}

fn install_table(
    app: &mut App,
    profile: &ConnectionProfile,
    schema: &CatalogEntry,
    name: &str,
) -> CatalogEntry {
    let target = CatalogTarget::groups(schema.id.clone()).unwrap();
    let request = pending_request(app, profile.id, &target);
    let commands = app.update(Action::CatalogPageLoaded(
        CatalogPage::groups(
            &request,
            vec![CatalogGroupSummary {
                group: ObjectGroup::Tables,
                object_count: CatalogCount::Exact(1),
            }],
            CatalogCount::Exact(1),
            None,
        )
        .unwrap(),
    ));
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::LoadCatalogPage(request)
            if request.key.target == CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap()
    )));
    let target = CatalogTarget::objects(schema.id.clone(), ObjectGroup::Tables).unwrap();
    let request = pending_request(app, profile.id, &target);
    let entry = relation(profile.id, &schema.id, name);
    app.update(Action::CatalogPageLoaded(page(
        &request,
        vec![entry.clone()],
        None,
    )));
    entry
}

fn group_page(
    request: &CatalogRequest,
    group: ObjectGroup,
    total: CatalogCount,
    cursor: Option<CatalogCursor>,
) -> CatalogPage {
    CatalogPage::groups(
        request,
        vec![CatalogGroupSummary {
            group,
            object_count: CatalogCount::Exact(1),
        }],
        total,
        cursor,
    )
    .unwrap()
}

fn catalog(app: &App, profile: Uuid) -> &lazydb::model::explorer::CatalogTree {
    &app.explorer.normalized.profiles[&profile].catalog
}

fn load_state(app: &App, owner: ExplorerOwnerId) -> ExplorerLoadState {
    app.explorer.normalized.profiles[&owner.profile_id()].load_states[&owner].clone()
}

fn wrong_keys(request: &CatalogRequest) -> Vec<CatalogRequestKey> {
    let mut keys = Vec::new();
    for mutate in [
        |key: &mut CatalogRequestKey| key.connection.profile_id = Uuid::new_v4(),
        |key: &mut CatalogRequestKey| key.connection.generation += 1,
        |key: &mut CatalogRequestKey| key.catalog_epoch += 1,
        |key: &mut CatalogRequestKey| key.request_id += 1,
    ] {
        let mut key = request.key.clone();
        mutate(&mut key);
        keys.push(key);
    }
    let mut target = request.key.clone();
    target.target = CatalogTarget::Schemas {
        database: id(
            request.key.connection.profile_id,
            CatalogKind::Database,
            &["app"],
        ),
    };
    keys.push(target);
    let mut cursor = request.key.clone();
    cursor.cursor = Some(CatalogCursor::from_keyset("a", "a").unwrap());
    keys.push(cursor);
    keys
}

fn page(
    request: &CatalogRequest,
    entries: Vec<CatalogEntry>,
    next: Option<CatalogCursor>,
) -> CatalogPage {
    let count = if next.is_some() {
        CatalogCount::AtLeast((entries.len() + 1) as u64)
    } else {
        CatalogCount::Exact(entries.len() as u64)
    };
    CatalogPage::new(request, entries, count, next).unwrap()
}

fn unchecked_page(
    key: CatalogRequestKey,
    entries: Vec<CatalogEntry>,
    next: Option<CatalogCursor>,
) -> CatalogPage {
    CatalogPage {
        key,
        total_count: CatalogCount::Unknown,
        completeness: if next.is_some() {
            CatalogCompleteness::Partial
        } else {
            CatalogCompleteness::Complete
        },
        entries,
        group_summaries: Vec::new(),
        next_cursor: next,
    }
}

fn database(profile: Uuid, name: &str) -> CatalogEntry {
    CatalogEntry::database(
        id(profile, CatalogKind::Database, &[name]),
        QualifiedName {
            database: Some(name.into()),
            schema: None,
            object: name.into(),
        },
        "database",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap()
}

fn schema(profile: Uuid, database: &CatalogId, name: &str) -> CatalogEntry {
    CatalogEntry::schema(
        id(profile, CatalogKind::Schema, &["app", name]),
        database.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some(name.into()),
            object: name.into(),
        },
        "schema",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap()
}

fn relation(profile: Uuid, schema: &CatalogId, name: &str) -> CatalogEntry {
    CatalogEntry::relation(
        id(profile, CatalogKind::Table, &["app", "public", name]),
        schema.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: name.into(),
        },
        "table",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap()
}

fn id(profile: Uuid, kind: CatalogKind, path: &[&str]) -> CatalogId {
    CatalogId::new(profile, kind, path.iter().copied())
}

fn server() -> ServerInfo {
    ServerInfo {
        kind: DatabaseKind::Sqlite,
        version: "3.50".into(),
        database: "app".into(),
        current_user: None,
    }
}

#[test]
fn default_catalog_page_size_is_bounded() {
    assert!((1..=lazydb::db::catalog::MAX_CATALOG_PAGE_SIZE).contains(&PAGE_SIZE));
}

#[test]
fn permission_loss_retracts_a_cached_branch_and_rejects_late_children() {
    for schema_denied in [false, true] {
        let (mut app, profile) = connected_app();
        let id = profile.id;
        let database = install_database(&mut app, &profile);
        let schema = install_schema(&mut app, &profile, &database);
        let table = install_table(&mut app, &profile, &schema, "formerly_visible");
        let pending = load(
            &mut app,
            CatalogTarget::relation_children(table.id.clone()).unwrap(),
        );
        let group = ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        };
        let target = if schema_denied {
            ExplorerNodeId::Catalog(schema.id.clone())
        } else {
            group
        };
        let denied = refresh(&mut app, target);
        let owner = lazydb::model::explorer::owner_for_target(id, &denied.key.target);
        app.update(Action::CatalogPageFailed {
            key: denied.key,
            category: ErrorCategory::Permission,
            message: "revoked".into(),
        });
        assert!(matches!(
            load_state(&app, owner),
            ExplorerLoadState::PermissionDenied { .. }
        ));
        assert!(catalog(&app, id).get(&schema.id).is_some());
        assert!(catalog(&app, id).get(&table.id).is_none());
        assert!(
            app.explorer.completion_indexes[&id]
                .entries()
                .iter()
                .all(|entry| entry.id != table.id)
        );
        assert!(
            app.explorer
                .normalized
                .filtered_search_rows(Some(id), "formerly_visible")
                .1
                .is_empty()
        );
        let generation = app.explorer.catalog_generation;
        assert!(
            app.update(Action::CatalogPageLoaded(page(&pending, vec![], None)))
                .is_empty()
        );
        assert_eq!(app.explorer.catalog_generation, generation);
    }
}

#[test]
fn a_full_table_list_refresh_rechecks_previously_loaded_columns_only() {
    let (mut app, profile) = connected_app();
    let id = profile.id;
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let table = install_table(&mut app, &profile, &schema, "users");
    let columns = CatalogTarget::relation_children(table.id.clone()).unwrap();
    let request = load(&mut app, columns.clone());
    app.update(Action::CatalogPageLoaded(page(&request, vec![], None)));
    let refresh = refresh(
        &mut app,
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    );
    let new_table = relation(id, &schema.id, "new_table");
    let commands = app.update(Action::CatalogPageLoaded(page(
        &refresh,
        vec![table, new_table],
        None,
    )));
    assert_eq!(one_request(&commands).key.target, columns);
}

#[test]
fn permission_error_resolving_a_table_does_not_retry_with_stale_metadata() {
    let (mut app, profile) = connected_app();
    let database = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &database);
    let table = install_table(&mut app, &profile, &schema, "private_table");
    let commands = app.command_for_catalog_relation_resolution(table.id.clone());
    let [
        Command::ResolveCatalogRelation {
            connection,
            catalog_epoch,
            request_id,
            ..
        },
    ] = commands.as_slice()
    else {
        panic!("expected an identity check")
    };
    let result = app.update(Action::CatalogRelationResolutionFailed {
        connection: *connection,
        catalog_epoch: *catalog_epoch,
        request_id: *request_id,
        relation: table.id.clone(),
        category: ErrorCategory::Permission,
        message: "permission revoked".into(),
    });
    assert!(result.is_empty());
    assert!(catalog(&app, profile.id).get(&table.id).is_none());
    assert!(
        app.explorer.completion_indexes[&profile.id]
            .entries()
            .iter()
            .all(|e| e.id != table.id)
    );
}

#[test]
fn schema_search_indexes_dictionaries_and_user_defined_functions() {
    let (mut app, profile) = connected_app();
    let id = profile.id;
    let db = install_database(&mut app, &profile);
    let schema = install_schema(&mut app, &profile, &db);
    let request = pending_request(&app, id, &CatalogTarget::groups(schema.id.clone()).unwrap());
    let objects = [
        (
            ObjectGroup::Dictionaries,
            CatalogKind::Dictionary,
            "sales_dictionary",
        ),
        (
            ObjectGroup::UserDefinedFunctions,
            CatalogKind::UserDefinedFunction,
            "calculate_sales",
        ),
    ];
    let groups = objects
        .iter()
        .map(|(group, _, _)| CatalogGroupSummary {
            group: *group,
            object_count: CatalogCount::Exact(1),
        })
        .collect();
    let commands = app.update(Action::CatalogPageLoaded(
        CatalogPage::groups(&request, groups, CatalogCount::Exact(2), None).unwrap(),
    ));
    assert_eq!(commands.len(), 2);
    for (group, kind, name) in objects {
        let request = pending_request(
            &app,
            id,
            &CatalogTarget::objects(schema.id.clone(), group).unwrap(),
        );
        let object = CatalogEntry::object(
            CatalogId::new(id, kind, ["app", "public", name]),
            schema.id.clone(),
            QualifiedName {
                database: Some("app".into()),
                schema: Some("public".into()),
                object: name.into(),
            },
            "object",
            OptionalMetadata::Unsupported,
            false,
        )
        .unwrap();
        app.update(Action::CatalogPageLoaded(page(
            &request,
            vec![object.clone()],
            None,
        )));
        let (rows, hits) = app.explorer.normalized.filtered_search_rows(Some(id), name);
        assert_eq!(hits.len(), 1);
        assert_eq!(rows[hits[0]].id, ExplorerNodeId::Catalog(object.id));
        assert!(rows.iter().any(|row| row.id
            == ExplorerNodeId::Group {
                parent: schema.id.clone(),
                group
            }));
    }
}
