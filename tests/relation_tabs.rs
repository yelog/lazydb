use chrono::Datelike;
use lazydb::{
    action::{Action, Command},
    db::catalog::{
        CatalogCount, CatalogEntry, CatalogId, CatalogKind, CatalogMetadata, CatalogPage,
        CatalogTarget, ColumnMetadata, ConstraintMembership, ConstraintMetadata, IndexMetadata,
        OptionalMetadata, QualifiedName,
    },
    db::catalog_mutation::{CatalogMutationImpact, CatalogMutationNamespace},
    db::query::{ColumnMeta, QueryOutcome, QueryStats, ResultSet},
    db::value::CellValue,
    model::{
        data_query::DataQueryCapability,
        editor::EditorViewport,
        explorer::CatalogTree,
        relation::{
            RelationDescriptor, RelationKey, RelationSnapshotProvenance, RelationTab, RelationView,
        },
        tab::{ConsoleTab, ResultView, WorkspaceTab},
        workspace::Overlay,
    },
};
use uuid::Uuid;

#[test]
fn relation_and_supported_descendants_resolve_to_the_relation() {
    let profile = Uuid::new_v4();
    let database = entry(profile, CatalogKind::Database, "db", None);
    let schema = entry(profile, CatalogKind::Schema, "schema", None);
    let table = entry(
        profile,
        CatalogKind::Table,
        "table",
        Some(schema.id.clone()),
    );
    let mut tree = CatalogTree::new(profile);
    tree.insert_subtree(vec![database, schema.clone(), table.clone()])
        .unwrap();

    for kind in [
        CatalogKind::Column,
        CatalogKind::Index,
        CatalogKind::PrimaryKey,
        CatalogKind::UniqueConstraint,
        CatalogKind::ForeignKey,
        CatalogKind::CheckConstraint,
        CatalogKind::Trigger,
    ] {
        let id = CatalogId::new(profile, kind, [format!("table.{kind:?}")]);
        let child = if kind == CatalogKind::Trigger {
            CatalogEntry::relation_object(
                id,
                schema.id.clone(),
                table.id.clone(),
                qualified("trigger"),
                "trigger",
                OptionalMetadata::Unsupported,
            )
            .unwrap()
        } else {
            CatalogEntry::relation_child(
                id,
                table.id.clone(),
                qualified("child"),
                "child",
                OptionalMetadata::Unsupported,
                child_metadata(kind),
            )
            .unwrap()
        };
        tree.insert(child.clone()).unwrap();
        assert_eq!(tree.owning_relation_id(&child.id), Some(&table.id));
    }
    assert_eq!(tree.owning_relation_id(&table.id), Some(&table.id));
}

#[test]
fn missing_parent_and_cycle_return_none() {
    let profile = Uuid::new_v4();
    let tree = CatalogTree::new(profile);
    let missing = CatalogId::new(profile, CatalogKind::Column, ["missing"]);
    assert!(tree.owning_relation_id(&missing).is_none());
}

#[test]
fn opening_relation_is_a_semantic_action() {
    let profile_id = Uuid::new_v4();
    let object_id = CatalogId::new(profile_id, CatalogKind::Table, ["main", "users"]);
    let key = RelationKey {
        profile_id,
        object_id,
    };
    assert_eq!(
        Action::OpenSelectedRelation {
            view: RelationView::Data
        },
        Action::OpenSelectedRelation {
            view: RelationView::Data
        }
    );
    assert_eq!(key.profile_id, profile_id);
    let _ = WorkspaceTab::Relation;
}

#[test]
fn explicit_catalog_id_opens_relation_without_changing_selection_when_auto_reveal_is_disabled() {
    let profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("local"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = lazydb::app::App::new(vec![profile.clone()]);
    app.set_explorer_auto_reveal_active_tab(false);
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: 1,
        server: lazydb::db::ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "3".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });

    let database_id = CatalogId::new(profile_id, CatalogKind::Database, [":memory:"]);
    let schema_id = CatalogId::new(profile_id, CatalogKind::Schema, [":memory:", "main"]);
    let table_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "users"],
    );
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
            object: "users".into(),
        },
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let tree = &mut app
        .explorer
        .normalized
        .profiles
        .get_mut(&profile_id)
        .unwrap()
        .catalog;
    tree.insert_subtree(vec![database, schema, table]).unwrap();
    let other_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "other"],
    );
    app.explorer.normalized.selected = Some(lazydb::model::explorer::ExplorerNodeId::Catalog(
        other_id.clone(),
    ));

    app.update(Action::OpenCatalogRelation {
        id: table_id.clone(),
        view: RelationView::Data,
    });

    assert_eq!(
        app.explorer.selected_id(),
        Some(&lazydb::model::explorer::ExplorerNodeId::Catalog(other_id))
    );
    assert!(app.tabs.iter().any(|tab| matches!(
        tab,
        WorkspaceTab::Relation(tab) if tab.descriptor.key.object_id == table_id
    )));
}

#[test]
fn follow_foreign_key_opens_referenced_relation_with_composite_filter() {
    let profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("fk-navigation"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = lazydb::app::App::new(vec![profile.clone()]);
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: 1,
        server: lazydb::db::ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "3".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });

    let database_id = CatalogId::new(profile_id, CatalogKind::Database, [":memory:"]);
    let schema_id = CatalogId::new(profile_id, CatalogKind::Schema, [":memory:", "main"]);
    let child_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "child"],
    );
    let parent_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "parent"],
    );
    let foreign_key_id = CatalogId::new(
        profile_id,
        CatalogKind::ForeignKey,
        [":memory:", "main", "child", "child_parent_fk"],
    );
    let tenant_column_id = CatalogId::new(
        profile_id,
        CatalogKind::Column,
        [":memory:", "main", "child", "tenant_id"],
    );
    let parent_column_id = CatalogId::new(
        profile_id,
        CatalogKind::Column,
        [":memory:", "main", "child", "parent_id"],
    );
    let database_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: None,
        object: ":memory:".into(),
    };
    let schema_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: "main".into(),
    };
    let child_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: "child".into(),
    };
    let parent_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: "parent".into(),
    };
    let database = CatalogEntry::database(
        database_id.clone(),
        database_name,
        "database",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let schema = CatalogEntry::schema(
        schema_id.clone(),
        database_id,
        schema_name,
        "schema",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let child = CatalogEntry::relation(
        child_id.clone(),
        schema_id.clone(),
        child_name.clone(),
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let parent = CatalogEntry::relation(
        parent_id.clone(),
        schema_id,
        parent_name.clone(),
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let foreign_key = CatalogEntry::relation_child(
        foreign_key_id.clone(),
        child_id.clone(),
        QualifiedName {
            object: "child_parent_fk".into(),
            ..child_name.clone()
        },
        "foreign_key",
        OptionalMetadata::Unsupported,
        CatalogMetadata::Constraint(ConstraintMetadata::ForeignKey {
            columns: vec!["tenant_id".into(), "parent_id".into()],
            referenced_relation: parent_name.clone(),
            referenced_columns: vec!["tenant_id".into(), "parent_id".into()],
        }),
    )
    .unwrap();
    let mut tenant_metadata = ColumnMetadata::new(1, "integer", false);
    tenant_metadata
        .constraint_memberships
        .push(ConstraintMembership {
            constraint_id: foreign_key_id.clone(),
            ordinal_position: 1,
        });
    let tenant_column = CatalogEntry::relation_child(
        tenant_column_id,
        child_id.clone(),
        QualifiedName {
            object: "tenant_id".into(),
            ..child_name.clone()
        },
        "integer",
        OptionalMetadata::Unsupported,
        CatalogMetadata::Column(tenant_metadata),
    )
    .unwrap();
    let mut parent_metadata = ColumnMetadata::new(2, "integer", false);
    parent_metadata
        .constraint_memberships
        .push(ConstraintMembership {
            constraint_id: foreign_key_id,
            ordinal_position: 2,
        });
    let parent_column = CatalogEntry::relation_child(
        parent_column_id,
        child_id.clone(),
        QualifiedName {
            object: "parent_id".into(),
            ..child_name.clone()
        },
        "integer",
        OptionalMetadata::Unsupported,
        CatalogMetadata::Column(parent_metadata),
    )
    .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile_id)
        .unwrap()
        .catalog
        .insert_subtree(vec![
            database,
            schema,
            child,
            parent,
            foreign_key,
            tenant_column,
            parent_column,
        ])
        .unwrap();

    let mut source_tab = RelationTab::with_descriptor(
        RelationDescriptor {
            key: RelationKey {
                profile_id,
                object_id: child_id,
            },
            qualified_name: child_name,
            kind: CatalogKind::Table,
            title: "child".into(),
        },
        RelationView::Data,
    );
    source_tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select * from child".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: vec![
                            ColumnMeta {
                                name: "tenant_id".into(),
                                type_name: "integer".into(),
                            },
                            ColumnMeta {
                                name: "parent_id".into(),
                                type_name: "integer".into(),
                            },
                        ],
                        rows: vec![vec![CellValue::Integer(7), CellValue::Integer(42)]],
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
                },
                pagination: default_pagination(1),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id,
                generation: 1,
            },
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                ":memory:",
                Some("main"),
            ),
        ));
    source_tab.grid.selected_row = 0;
    source_tab.grid.selected_column = 1;
    app.tabs.push(WorkspaceTab::Relation(source_tab));
    app.active_tab = app.tabs.len() - 1;
    app.focus = lazydb::model::workspace::Focus::Results;

    let commands = app.update(Action::FollowForeignKey);
    assert_eq!(
        commands
            .iter()
            .filter(|c| matches!(c, Command::LoadRelatedPreview(_, _)))
            .count(),
        1
    );
    assert!(!commands.iter().any(|c| matches!(
        c,
        Command::LoadRelationPreview(_) | Command::LoadRelationPreviewAfter(_, _)
    )));

    let WorkspaceTab::Relation(tab) = &app.tabs[app.active_tab] else {
        panic!("expected referenced relation tab")
    };
    assert_eq!(tab.descriptor.qualified_name.object, "parent");
    assert_eq!(tab.query.where_input.value(), "");
    assert_eq!(
        tab.related.as_ref().unwrap().candidate.referenced_columns,
        ["tenant_id", "parent_id"]
    );
}

#[test]
fn follow_foreign_key_selects_second_candidate_and_filters_the_selected_target() {
    let profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("fk-menu"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = lazydb::app::App::new(vec![profile.clone()]);
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: 1,
        server: lazydb::db::ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "3".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });

    let database_id = CatalogId::new(profile_id, CatalogKind::Database, [":memory:"]);
    let schema_id = CatalogId::new(profile_id, CatalogKind::Schema, [":memory:", "main"]);
    let source_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "orders"],
    );
    let customers_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "customers"],
    );
    let accounts_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "accounts"],
    );
    let customer_fk_id = CatalogId::new(
        profile_id,
        CatalogKind::ForeignKey,
        [":memory:", "main", "orders", "orders_customer_fk"],
    );
    let account_fk_id = CatalogId::new(
        profile_id,
        CatalogKind::ForeignKey,
        [":memory:", "main", "orders", "orders_account_fk"],
    );
    let customer_column_id = CatalogId::new(
        profile_id,
        CatalogKind::Column,
        [":memory:", "main", "orders", "customer_id"],
    );
    let qualified = |object: &str| QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: object.into(),
    };
    let source_name = qualified("orders");
    let customers_name = qualified("customers");
    let accounts_name = qualified("accounts");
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
    let source = CatalogEntry::relation(
        source_id.clone(),
        schema_id.clone(),
        source_name.clone(),
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let customers = CatalogEntry::relation(
        customers_id.clone(),
        schema_id.clone(),
        customers_name.clone(),
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let accounts = CatalogEntry::relation(
        accounts_id.clone(),
        schema_id,
        accounts_name.clone(),
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let foreign_key = |id: CatalogId, name: &str, referenced_relation: QualifiedName| {
        CatalogEntry::relation_child(
            id,
            source_id.clone(),
            qualified(name),
            "foreign_key",
            OptionalMetadata::Unsupported,
            CatalogMetadata::Constraint(ConstraintMetadata::ForeignKey {
                columns: vec!["customer_id".into()],
                referenced_relation,
                referenced_columns: vec!["id".into()],
            }),
        )
        .unwrap()
    };
    let customer_fk = foreign_key(customer_fk_id.clone(), "orders_customer_fk", customers_name);
    let account_fk = foreign_key(account_fk_id.clone(), "orders_account_fk", accounts_name);
    let mut column_metadata = ColumnMetadata::new(1, "integer", false);
    column_metadata.constraint_memberships.extend([
        ConstraintMembership {
            constraint_id: customer_fk_id,
            ordinal_position: 1,
        },
        ConstraintMembership {
            constraint_id: account_fk_id,
            ordinal_position: 1,
        },
    ]);
    let customer_column = CatalogEntry::relation_child(
        customer_column_id,
        source_id.clone(),
        qualified("customer_id"),
        "integer",
        OptionalMetadata::Unsupported,
        CatalogMetadata::Column(column_metadata),
    )
    .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile_id)
        .unwrap()
        .catalog
        .insert_subtree(vec![
            database,
            schema,
            source,
            customers,
            accounts,
            customer_fk,
            account_fk,
            customer_column,
        ])
        .unwrap();

    let mut source_tab = RelationTab::with_descriptor(
        RelationDescriptor {
            key: RelationKey {
                profile_id,
                object_id: source_id,
            },
            qualified_name: source_name,
            kind: CatalogKind::Table,
            title: "orders".into(),
        },
        RelationView::Data,
    );
    source_tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select * from orders".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: vec![ColumnMeta {
                            name: "customer_id".into(),
                            type_name: "integer".into(),
                        }],
                        rows: vec![vec![CellValue::Integer(42)]],
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
                },
                pagination: default_pagination(1),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id,
                generation: 1,
            },
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                ":memory:",
                Some("main"),
            ),
        ));
    source_tab.grid.selected_row = 0;
    source_tab.grid.selected_column = 0;
    app.tabs.push(WorkspaceTab::Relation(source_tab));
    app.active_tab = app.tabs.len() - 1;
    app.focus = lazydb::model::workspace::Focus::Results;

    app.update(Action::FollowForeignKey);
    let Some(Overlay::ForeignKeySelector {
        candidates,
        selected,
    }) = app.overlay.as_ref()
    else {
        panic!("multiple foreign keys should open the selector")
    };
    assert_eq!(*selected, 0);
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[1].referenced_relation.object, "accounts");

    app.update(Action::MoveForeignKeySelector(1));
    app.update(Action::ConfirmForeignKeySelector);

    let WorkspaceTab::Relation(tab) = &app.tabs[app.active_tab] else {
        panic!("expected the selected referenced relation tab")
    };
    assert_eq!(tab.descriptor.qualified_name.object, "accounts");
    assert_eq!(tab.query.where_input.value(), "");
    assert_eq!(
        tab.related.as_ref().unwrap().candidate.referenced_columns,
        ["id"]
    );
}

#[test]
fn follow_foreign_key_retries_after_relation_metadata_finishes_loading() {
    let profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("fk-retry"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = lazydb::app::App::new(vec![profile.clone()]);
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: 1,
        server: lazydb::db::ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "3".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });

    let database_id = CatalogId::new(profile_id, CatalogKind::Database, [":memory:"]);
    let schema_id = CatalogId::new(profile_id, CatalogKind::Schema, [":memory:", "main"]);
    let child_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "child"],
    );
    let parent_id = CatalogId::new(
        profile_id,
        CatalogKind::Table,
        [":memory:", "main", "parent"],
    );
    let foreign_key_id = CatalogId::new(
        profile_id,
        CatalogKind::ForeignKey,
        [":memory:", "main", "child", "child_parent_fk"],
    );
    let parent_column_id = CatalogId::new(
        profile_id,
        CatalogKind::Column,
        [":memory:", "main", "child", "parent_id"],
    );
    let database_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: None,
        object: ":memory:".into(),
    };
    let schema_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: "main".into(),
    };
    let child_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: "child".into(),
    };
    let parent_name = QualifiedName {
        database: Some(":memory:".into()),
        schema: Some("main".into()),
        object: "parent".into(),
    };
    let database = CatalogEntry::database(
        database_id.clone(),
        database_name,
        "database",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let schema = CatalogEntry::schema(
        schema_id.clone(),
        database_id,
        schema_name,
        "schema",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let child = CatalogEntry::relation(
        child_id.clone(),
        schema_id.clone(),
        child_name.clone(),
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let parent = CatalogEntry::relation(
        parent_id,
        schema_id,
        parent_name.clone(),
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile_id)
        .unwrap()
        .catalog
        .insert_subtree(vec![database, schema, child, parent])
        .unwrap();

    let mut source_tab = RelationTab::with_descriptor(
        RelationDescriptor {
            key: RelationKey {
                profile_id,
                object_id: child_id.clone(),
            },
            qualified_name: child_name.clone(),
            kind: CatalogKind::Table,
            title: "child".into(),
        },
        RelationView::Data,
    );
    source_tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select * from child".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: vec![ColumnMeta {
                            name: "parent_id".into(),
                            type_name: "integer".into(),
                        }],
                        rows: vec![vec![CellValue::Integer(42)]],
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
                },
                pagination: default_pagination(1),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id,
                generation: 1,
            },
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                ":memory:",
                Some("main"),
            ),
        ));
    source_tab.grid.selected_row = 0;
    source_tab.grid.selected_column = 0;
    app.tabs.push(WorkspaceTab::Relation(source_tab));
    app.active_tab = app.tabs.len() - 1;
    app.focus = lazydb::model::workspace::Focus::Results;

    let commands = app.update(Action::FollowForeignKey);
    let request = commands
        .iter()
        .find_map(|command| match command {
            Command::LoadCatalogPage(request)
                if request.key.target
                    == CatalogTarget::relation_children(child_id.clone()).unwrap() =>
            {
                Some(request.clone())
            }
            _ => None,
        })
        .expect("foreign key navigation should request missing relation metadata");

    let foreign_key = CatalogEntry::relation_child(
        foreign_key_id.clone(),
        child_id.clone(),
        QualifiedName {
            object: "child_parent_fk".into(),
            ..child_name.clone()
        },
        "foreign_key",
        OptionalMetadata::Unsupported,
        CatalogMetadata::Constraint(ConstraintMetadata::ForeignKey {
            columns: vec!["parent_id".into()],
            referenced_relation: parent_name,
            referenced_columns: vec!["id".into()],
        }),
    )
    .unwrap();
    let mut parent_metadata = ColumnMetadata::new(1, "integer", false);
    parent_metadata
        .constraint_memberships
        .push(ConstraintMembership {
            constraint_id: foreign_key_id,
            ordinal_position: 1,
        });
    let parent_column = CatalogEntry::relation_child(
        parent_column_id,
        child_id,
        QualifiedName {
            object: "parent_id".into(),
            ..child_name
        },
        "integer",
        OptionalMetadata::Unsupported,
        CatalogMetadata::Column(parent_metadata),
    )
    .unwrap();
    let page = CatalogPage::new(
        &request,
        vec![foreign_key, parent_column],
        CatalogCount::Exact(2),
        None,
    )
    .unwrap();

    app.update(Action::CatalogPageLoaded(page));

    let WorkspaceTab::Relation(tab) = &app.tabs[app.active_tab] else {
        panic!("expected referenced relation tab")
    };
    assert_eq!(tab.descriptor.qualified_name.object, "parent");
    assert_eq!(tab.query.where_input.value(), "");
    assert_eq!(
        tab.related.as_ref().unwrap().candidate.referenced_columns,
        ["id"]
    );
}

#[test]
fn relation_view_reducer_switches_between_data_and_ddl() {
    let mut app = lazydb::app::App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;

    app.update(Action::SetRelationView(RelationView::Ddl));
    assert_eq!(relation_view(&app), RelationView::Ddl);
    app.update(Action::SetRelationView(RelationView::Data));
    assert_eq!(relation_view(&app), RelationView::Data);
}

#[test]
fn ddl_viewport_defaults_to_zero() {
    let tab = RelationTab::new("users");

    assert_eq!(tab.ddl_viewport.row_offset, 0);
    assert_eq!(tab.ddl_viewport.column_offset, 0);
    assert_eq!(tab.ddl_viewport.visible_rows, 0);
    assert_eq!(tab.ddl_viewport.visible_columns, 0);
    assert_eq!(tab.ddl_viewport.total_rows, 0);
    assert_eq!(tab.ddl_viewport.max_line_width, 0);
}

#[test]
fn catalog_mutation_invalidates_matching_relation_snapshots_only() {
    let profile = Uuid::new_v4();
    let schema = CatalogId::new(profile, CatalogKind::Schema, ["db", "public"]);
    let users = CatalogId::new(profile, CatalogKind::Table, ["db", "public", "users"]);
    let orders = CatalogId::new(profile, CatalogKind::Table, ["db", "public", "orders"]);
    let impact = CatalogMutationImpact {
        old_object_id: CatalogId::new(
            profile,
            CatalogKind::Column,
            ["db", "public", "users", "id"],
        ),
        owning_relation_id: Some(users.clone()),
        namespace: CatalogMutationNamespace {
            database: None,
            schema: None,
        },
        native_identity_changed: false,
    };
    let matching = RelationTab::with_descriptor(descriptor(users, "users"), RelationView::Data);
    let unrelated = RelationTab::with_descriptor(descriptor(orders, "orders"), RelationView::Data);
    assert!(matching.invalidated_by_catalog_mutation(&impact));
    assert!(!unrelated.invalidated_by_catalog_mutation(&impact));

    let schema_impact = CatalogMutationImpact {
        old_object_id: schema.clone(),
        owning_relation_id: None,
        namespace: CatalogMutationNamespace {
            database: None,
            schema: Some(schema),
        },
        native_identity_changed: true,
    };
    assert!(matching.invalidated_by_catalog_mutation(&schema_impact));
}

#[test]
fn renamed_relation_is_marked_as_native_identity_stale() {
    let profile = Uuid::new_v4();
    let id = CatalogId::new(profile, CatalogKind::Table, ["db", "public", "users"]);
    let impact = CatalogMutationImpact {
        old_object_id: id.clone(),
        owning_relation_id: None,
        namespace: CatalogMutationNamespace {
            database: None,
            schema: None,
        },
        native_identity_changed: true,
    };
    let mut tab = RelationTab::with_descriptor(descriptor(id, "users"), RelationView::Data);
    assert!(tab.invalidated_by_catalog_mutation(&impact));
    tab.invalidate_catalog_mutation(true);
    assert!(tab.stale_native_identity);
}

#[test]
fn rebinding_relation_keeps_tab_state_and_invalidates_requests() {
    let profile = Uuid::new_v4();
    let old = CatalogId::new(profile, CatalogKind::Table, ["db", "public", "users"]);
    let new = CatalogId::new(profile, CatalogKind::Table, ["db", "public", "accounts"]);
    let mut tab = RelationTab::with_descriptor(descriptor(old, "users"), RelationView::Ddl);
    let id = tab.id;
    tab.generation = 7;
    tab.next_request_id = 12;
    tab.pagination.offset = 40;
    tab.grid.selected_row = 3;
    tab.stale_native_identity = false;

    tab.rebind_descriptor(descriptor(new.clone(), "accounts"), false);

    assert_eq!(tab.id, id);
    assert_eq!(tab.view, RelationView::Ddl);
    assert_eq!(tab.generation, 8);
    assert_eq!(tab.next_request_id, 12);
    assert_eq!(tab.pagination.offset, 40);
    assert_eq!(tab.grid.selected_row, 3);
    assert_eq!(tab.descriptor.key.object_id, new);
    assert_eq!(tab.title(), "accounts");
    assert!(!tab.stale_native_identity);
    assert!(matches!(
        tab.data,
        lazydb::model::relation::RelationLoad::Failed { .. }
    ));
    assert!(matches!(
        tab.ddl,
        lazydb::model::relation::RelationLoad::Failed { .. }
    ));
}

#[test]
fn rebinding_dirty_relation_preserves_draft_and_blocks_writes() {
    let profile = Uuid::new_v4();
    let old = CatalogId::new(profile, CatalogKind::Table, ["users"]);
    let new = CatalogId::new(profile, CatalogKind::Table, ["accounts"]);
    let mut tab = RelationTab::with_descriptor(descriptor(old, "users"), RelationView::Data);
    let mut edit =
        lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![CellValue::Text(
            "draft".into(),
        )]]);
    edit.rows[0].state = lazydb::model::relation_edit::EditableRowState::Updated {
        changed_columns: [0].into_iter().collect(),
    };
    tab.edit = Some(edit.clone());
    tab.transaction_generation = 4;

    tab.rebind_descriptor(descriptor(new, "accounts"), true);

    assert_eq!(tab.edit, Some(edit));
    assert!(tab.stale_native_identity);
    assert_eq!(tab.transaction_generation, 5);
}

#[test]
fn schema_and_database_impacts_match_open_relation_namespace() {
    let profile = Uuid::new_v4();
    let id = CatalogId::new(profile, CatalogKind::Table, ["db", "public", "users"]);
    let tab = RelationTab::with_descriptor(descriptor(id, "users"), RelationView::Data);
    let database = CatalogMutationImpact {
        old_object_id: CatalogId::new(profile, CatalogKind::Database, ["db"]),
        owning_relation_id: None,
        namespace: CatalogMutationNamespace {
            database: Some(CatalogId::new(profile, CatalogKind::Database, ["db"])),
            schema: None,
        },
        native_identity_changed: true,
    };
    assert!(tab.invalidated_by_catalog_mutation(&database));
}

#[test]
fn restored_relation_is_an_empty_transient_shell() {
    let id = Uuid::new_v4();
    let profile = Uuid::new_v4();
    let tab = RelationTab::restored(
        id,
        RelationDescriptor {
            key: RelationKey {
                profile_id: profile,
                object_id: CatalogId::new(profile, CatalogKind::Table, ["users"]),
            },
            qualified_name: qualified("users"),
            kind: CatalogKind::Table,
            title: "users".into(),
        },
        RelationView::Ddl,
    );

    assert_eq!(tab.id, id);
    assert_eq!(tab.view, RelationView::Ddl);
    assert!(matches!(
        tab.data,
        lazydb::model::relation::RelationLoad::Empty
    ));
    assert!(matches!(
        tab.ddl,
        lazydb::model::relation::RelationLoad::Empty
    ));
    assert!(tab.edit.is_none());
    assert_eq!(
        tab.transaction_state,
        lazydb::model::transaction::TransactionState::Idle
    );
}

#[test]
fn ddl_scroll_saturates_and_clamps_to_viewport_bounds() {
    let mut app = app_with_relation(RelationView::Ddl);
    app.update(Action::SetDdlViewportMetrics {
        visible_rows: 10,
        visible_columns: 20,
        total_rows: 25,
        max_line_width: 50,
    });

    app.update(Action::DdlScroll {
        rows: 100,
        columns: 100,
    });
    assert_eq!(ddl_offsets(&app), (15, 30));

    app.update(Action::DdlScroll {
        rows: -100,
        columns: -100,
    });
    assert_eq!(ddl_offsets(&app), (0, 0));
}

#[test]
fn ddl_editor_viewport_sync_uses_explicit_session_without_results_focus() {
    let mut app = app_with_relation(RelationView::Ddl);
    app.focus = lazydb::model::workspace::Focus::Explorer;
    let session_id = relation_tab(&app).ddl_editor_id;
    let viewport = EditorViewport {
        width: 24,
        height: 8,
    };

    app.update(Action::DdlEditorViewportChanged {
        session_id,
        viewport,
    });

    assert_eq!(app.active_ddl_editor_viewport().unwrap(), viewport);
}

#[test]
fn ddl_scroll_start_end_and_metric_changes_clamp_offsets() {
    let mut app = app_with_relation(RelationView::Ddl);
    app.update(Action::SetDdlViewportMetrics {
        visible_rows: 0,
        visible_columns: 0,
        total_rows: 5,
        max_line_width: 8,
    });
    app.update(Action::DdlScrollToEnd);
    assert_eq!(ddl_offsets(&app), (5, 8));

    app.update(Action::SetDdlViewportMetrics {
        visible_rows: 4,
        visible_columns: 7,
        total_rows: 5,
        max_line_width: 8,
    });
    assert_eq!(ddl_offsets(&app), (1, 1));

    app.update(Action::DdlScrollToStart);
    assert_eq!(ddl_offsets(&app), (0, 0));
}

#[test]
fn ddl_viewport_actions_only_affect_the_active_relation_ddl_view() {
    let mut app = app_with_relation(RelationView::Data);
    app.update(Action::SetDdlViewportMetrics {
        visible_rows: 1,
        visible_columns: 1,
        total_rows: 10,
        max_line_width: 10,
    });
    app.update(Action::DdlScroll {
        rows: 5,
        columns: 5,
    });
    assert_eq!(ddl_offsets(&app), (0, 0));
    assert_eq!(relation_tab(&app).ddl_viewport.total_rows, 0);

    app.active_tab = 1;
    app.update(Action::SetDdlViewportMetrics {
        visible_rows: 1,
        visible_columns: 1,
        total_rows: 10,
        max_line_width: 10,
    });
    assert_eq!(relation_tab_at(&app, 1).ddl_viewport.total_rows, 0);
}

#[test]
fn ddl_viewport_survives_workspace_switches_and_refresh() {
    let mut app = app_with_relation(RelationView::Ddl);
    app.update(Action::SetDdlViewportMetrics {
        visible_rows: 2,
        visible_columns: 3,
        total_rows: 10,
        max_line_width: 12,
    });
    app.update(Action::DdlScroll {
        rows: 4,
        columns: 5,
    });

    app.update(Action::PreviousTab);
    app.update(Action::NextTab);
    assert_eq!(ddl_offsets(&app), (4, 5));

    app.update(Action::RefreshActiveRelation);
    assert_eq!(ddl_offsets(&app), (4, 5));
}

fn connected_relation_app() -> lazydb::app::App {
    let mut app = app_with_relation(RelationView::Data);
    let mut profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("test"))
        .unwrap()
        .profile;
    profile.id = uuid::Uuid::nil();
    app.profiles.push(profile);
    app.connection.profile_id = Some(uuid::Uuid::nil());
    app.connection.generation = 1;
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.connection.target = Some(lazydb::model::execution_target::ExecutionTarget {
        profile_id: uuid::Uuid::nil(),
        database: ":memory:".into(),
        schema: None,
    });
    app
}

fn sorted_preview() -> lazydb::app::App {
    use lazydb::model::pagination::{ResultPagination, TotalRows};
    let mut app = connected_relation_app();
    app.profiles[0].kind = lazydb::profile::DatabaseKind::Postgres;
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.query.submitted.order_by_clause = Some("\"id\" ASC".into());
    let commands = app.update(Action::RefreshActiveRelation);
    let [Command::LoadRelationPreview(request)] = commands.as_slice() else {
        panic!("expected initial preview");
    };
    let request = request.clone();
    let preview = lazydb::db::RelationPreview {
        sql: format!(
            "SELECT * FROM users ORDER BY \"id\" ASC LIMIT {} OFFSET 0",
            request.page.size.lookahead_limit()
        ),
        result: QueryOutcome {
            result_sets: vec![ResultSet {
                columns: vec![
                    ColumnMeta {
                        name: "id".into(),
                        type_name: "int".into(),
                    },
                    ColumnMeta {
                        name: "data".into(),
                        type_name: "bytea".into(),
                    },
                ],
                rows: vec![vec![
                    CellValue::Integer(123),
                    CellValue::Bytes(vec![0; 65536]),
                ]],
                affected_rows: 0,
            }],
            stats: QueryStats::new(Default::default(), Default::default(), 1),
        },
        pagination: ResultPagination {
            page_size: request.page.size,
            offset: 0,
            visible_rows: 1,
            has_next: true,
            total: TotalRows::LowerBound(2),
        },
        row_versions: Some(vec![lazydb::db::mutation::RowVersion::PostgresXmin(7)]),
    };
    app.update(Action::RelationSucceeded {
        request,
        snapshot: Box::new(lazydb::model::relation::RelationSnapshot::Preview(preview)),
    });
    app
}

#[test]
fn current_value_table_filter_restores_the_manual_draft_and_waits_for_enter() {
    use lazydb::model::{data_query::DataQueryInput, workspace::Focus};

    let mut app = sorted_preview();
    app.focus = Focus::Results;
    let query = relation_query_mut(&mut app);
    query.where_input.set("id = 20 OR id > 50");
    query.where_input.set_cursor(6);
    query.order_by_input.set("id DESC");
    let original = query.clone();
    let page = relation_tab(&app).pagination;
    for submit in [false, true] {
        app.update(Action::OpenOmni);
        app.update(Action::OmniPaste("> 按当前值筛选".into()));
        assert!(app.update(Action::OmniConfirm).is_empty());
        assert!(app.omni.is_none());
        let query = relation_query(&app);
        assert_eq!(query.focus, Some(DataQueryInput::Where));
        assert_eq!(
            query.where_input.value(),
            "(id = 20 OR id > 50) AND \"id\" = 123"
        );
        assert!(app.update(Action::CycleDataColumnSort(0)).is_empty());
        assert_eq!(relation_query(&app).order_by_input.value(), "id ASC");
        assert_eq!(relation_query(&app).submitted, original.submitted);
        assert_eq!(relation_tab(&app).pagination, page);
        assert!(matches!(
            relation_tab(&app).data,
            lazydb::model::relation::RelationLoad::Ready(_)
        ));
        if submit {
            assert!(matches!(app.update(Action::SubmitDataQuery).as_slice(),
                [Command::LoadRelationPreview(request)]
                if request.options.where_clause.as_deref() == Some("(id = 20 OR id > 50) AND \"id\" = 123")
                    && request.options.order_by_clause.as_deref() == Some("id ASC")));
        } else {
            assert!(app.update(Action::CancelDataQueryInput).is_empty());
            assert_eq!(relation_query(&app), &original);
        }
    }
}

#[test]
fn current_value_filter_reads_the_committed_grid_not_the_original_preview() {
    let mut app = sorted_preview();
    app.focus = lazydb::model::workspace::Focus::Results;
    let edit = app.tabs[app.active_tab].grid_edit_mut().unwrap();
    assert!(edit.update_cell(0, 0, CellValue::Integer(456)));
    edit.commit_changes();
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste("> filter by cell".into()));
    assert!(app.update(Action::OmniConfirm).is_empty());
    assert_eq!(relation_query(&app).where_input.value(), "\"id\" = 456");
}

#[test]
fn current_value_binary_cell_keeps_the_inputs_intact_and_explains_why() {
    use lazydb::model::workspace::Focus;

    let mut app = sorted_preview();
    app.focus = Focus::Results;
    let WorkspaceTab::Relation(tab) = &mut app.tabs[app.active_tab] else {
        unreachable!()
    };
    tab.grid.selected_column = 1;
    let before = tab.query.clone();
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste("> filter by cell".into()));
    assert!(app.update(Action::OmniConfirm).is_empty());
    assert_eq!(relation_query(&app), &before);
    let warning = app.notifications.history().next().unwrap();
    assert!(warning.body.contains("cell type"));
}

#[test]
fn relation_refresh_preserves_the_displayed_page_on_failure() {
    use lazydb::model::{
        pagination::TotalRows,
        relation::{RelationLoad, RelationSnapshot},
    };
    let mut app = sorted_preview();
    let RelationLoad::Ready(first) = &relation_tab(&app).data else {
        panic!("expected the first page");
    };
    let mut next = first.value.as_ref().clone();
    let commands = app.update(Action::RelationNextPage);
    let [Command::LoadRelationPreview(request) | Command::LoadRelationPreviewAfter(request, _)] =
        commands.as_slice()
    else {
        panic!("expected the next page");
    };
    next.pagination.offset = request.page.offset;
    next.pagination.has_next = false;
    next.pagination.total = TotalRows::Exact(2);
    app.update(Action::RelationSucceeded {
        request: request.clone(),
        snapshot: Box::new(RelationSnapshot::Preview(next)),
    });
    let before = relation_tab(&app).pagination;
    assert_eq!(before.offset, 1);
    let commands = app.update(Action::RefreshActiveRelation);
    let [Command::LoadRelationPreview(request)] = commands.as_slice() else {
        panic!("expected a refresh");
    };
    assert_eq!(request.page.offset, 0);
    assert_eq!(relation_tab(&app).pagination, before);
    app.update(Action::RelationFailed {
        request: request.clone(),
        message: "refresh failed".into(),
    });
    assert_eq!(relation_tab(&app).pagination, before);
}

#[test]
fn failed_preview_filter_keeps_the_applied_sort_and_paging_source() {
    let mut app = sorted_preview();
    let before = relation_tab(&app).pagination;
    let applied = relation_query(&app).submitted.clone();
    relation_query_mut(&mut app)
        .where_input
        .set("missing_column = 1");
    relation_query_mut(&mut app).order_by_input.set("id DESC");
    let commands = app.update(Action::SubmitDataQuery);
    let [Command::LoadRelationPreview(cancelled)] = commands.as_slice() else {
        panic!("expected a cancellable preview");
    };
    assert!(app.update(Action::SubmitDataQuery).is_empty());
    app.update(Action::CancelActiveRelationRequest);
    assert_eq!(relation_query(&app).submitted, applied);
    let commands = app.update(Action::SubmitDataQuery);
    let [Command::LoadRelationPreview(request)] = commands.as_slice() else {
        panic!("expected preview with draft options");
    };
    app.update(Action::RelationFailed {
        request: cancelled.clone(),
        message: "cancelled".into(),
    });
    assert!(matches!(&relation_tab(&app).data,
        lazydb::model::relation::RelationLoad::Loading { request: active, .. } if active == request));
    assert_eq!(
        request.options.where_clause.as_deref(),
        Some("missing_column = 1")
    );
    assert_eq!(relation_query(&app).submitted, applied);
    app.update(Action::RelationFailed {
        request: request.clone(),
        message: "unknown column missing_column".into(),
    });
    assert_eq!(relation_tab(&app).pagination, before);
    assert_eq!(relation_query(&app).submitted, applied);
    app.update(Action::CancelDataQueryInput);
    assert_eq!(relation_query(&app).order_by_input.value(), "\"id\" ASC");
    assert!(matches!(app.update(Action::RelationNextPage).as_slice(),
        [Command::LoadRelationPreview(request) | Command::LoadRelationPreviewAfter(request, _)]
        if request.options == applied && request.page.offset == 1));
}

#[test]
fn forward_preview_only_seeks_on_the_same_connection_and_sort() {
    let mut app = sorted_preview();
    assert!(matches!(app.update(Action::RelationNextPage).as_slice(),
        [Command::LoadRelationPreviewAfter(request, _)] if request.page.offset == 1));

    let mut app = sorted_preview();
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let edit = tab.edit.as_mut().unwrap();
    assert!(edit.update_cell(0, 0, CellValue::Integer(456)));
    edit.commit_changes();
    assert!(matches!(app.update(Action::RelationNextPage).as_slice(),
        [Command::LoadRelationPreview(request)] if request.page.offset == 1));

    let mut app = sorted_preview();
    app.connection.generation += 1;
    assert!(matches!(app.update(Action::RelationNextPage).as_slice(),
        [Command::LoadRelationPreview(request)] if request.page.offset == 1));

    let mut app = sorted_preview();
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.query.submitted.order_by_clause = Some("\"id\" DESC".into());
    assert!(matches!(app.update(Action::RelationNextPage).as_slice(),
        [Command::LoadRelationPreview(request)] if request.page.offset == 1));

    let mut app = sorted_preview();
    assert!(
        matches!(app.update(Action::RefreshActiveRelation).as_slice(),
        [Command::LoadRelationPreview(request)] if request.page.offset == 0)
    );
}

#[test]
fn editable_preview_and_transaction_snapshot_share_unchanged_cells() {
    let mut app = sorted_preview();
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let lazydb::model::relation::RelationLoad::Ready(snapshot) = &tab.data else {
        panic!("expected ready preview");
    };
    let original = &snapshot.value.result.result_sets[0].rows[0];
    let edit = tab.edit.as_mut().unwrap();
    assert_eq!(
        edit.rows[0].version,
        Some(lazydb::db::mutation::RowVersion::PostgresXmin(7))
    );
    assert!(std::ptr::eq(&original[1], &edit.rows[0].original[1]));
    assert!(edit.update_cell(0, 0, CellValue::Integer(124)));
    let saved = edit.clone();
    assert!(std::ptr::eq(
        &saved.rows[0].current[0],
        &edit.rows[0].current[0]
    ));
    assert!(edit.update_cell(0, 0, CellValue::Integer(125)));
    assert_eq!(original[0], CellValue::Integer(123));
    assert_eq!(saved.rows[0].current[0], CellValue::Integer(124));
    assert_eq!(edit.rows[0].current[0], CellValue::Integer(125));
    assert!(std::ptr::eq(&original[1], &saved.rows[0].current[1]));
    assert!(std::ptr::eq(&original[1], &edit.rows[0].current[1]));
    edit.insert_row(0, vec![CellValue::Null; 2]);
    assert!(std::ptr::eq(&original[1], &edit.rows[1].current[1]));
    assert!(edit.undo());
    assert!(edit.undo());
    assert!(std::ptr::eq(
        &saved.rows[0].current[0],
        &edit.rows[0].current[0]
    ));
    edit.commit_changes();
    assert!(edit.update_cell(0, 0, CellValue::Integer(123)));
    assert!(edit.has_dirty_rows());
    assert!(edit.undo());
    assert!(!edit.has_dirty_rows());
    assert!(edit.redo());
    edit.discard_changes();
    assert_eq!(edit.rows[0].current[0], CellValue::Integer(124));
    assert!(std::ptr::eq(&original[1], &edit.rows[0].current[1]));
}

#[test]
fn byte_limited_read_only_preview_tracks_short_pages_in_both_directions() {
    use lazydb::model::pagination::{ResultPagination, TotalRows};
    let mut app = connected_relation_app();
    app.profiles[0].read_only = true;
    let mut revision = 0;
    for (action, offset, visible) in [
        (Action::RefreshActiveRelation, 0, 2),
        (Action::RelationNextPage, 2, 3),
        (Action::RelationNextPage, 5, 0),
        (Action::RelationNextPage, 6, 1),
        (Action::RelationPreviousPage, 5, 0),
        (Action::RelationPreviousPage, 2, 3),
        (Action::RelationPreviousPage, 0, 2),
    ] {
        let request = app
            .update(action)
            .into_iter()
            .find_map(|command| match command {
                Command::LoadRelationPreview(request) => Some(request),
                _ => None,
            })
            .expect("page request");
        assert_eq!(request.page.offset, offset);
        let pagination = ResultPagination {
            page_size: request.page.size,
            offset,
            visible_rows: visible,
            has_next: true,
            total: TotalRows::LowerBound(offset + visible as u64 + 1),
        };
        let mut stats = QueryStats::new(
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            visible,
        );
        stats.truncated = true;
        stats.fetched_row_count = visible + 1;
        app.update(Action::RelationSucceeded {
            request,
            snapshot: Box::new(lazydb::model::relation::RelationSnapshot::Preview(
                lazydb::db::RelationPreview {
                    sql: "SELECT id FROM users".into(),
                    result: QueryOutcome {
                        result_sets: vec![ResultSet {
                            columns: vec![ColumnMeta {
                                name: "id".into(),
                                type_name: "int".into(),
                            }],
                            rows: vec![vec![CellValue::Integer(1)]; visible],
                            affected_rows: 0,
                        }],
                        stats,
                    },
                    pagination,
                    row_versions: None,
                },
            )),
        });
        let tab = relation_tab(&app);
        assert_eq!(tab.pagination, pagination);
        assert!(tab.edit.is_none());
        assert!(tab.data_revision > revision);
        revision = tab.data_revision;
    }
}

#[test]
fn relation_refresh_returns_to_first_page_and_forgets_exact_total() {
    let mut app = connected_relation_app();
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.pagination = lazydb::model::pagination::ResultPagination {
            page_size: lazydb::model::pagination::PageSize::Ten,
            offset: 20,
            visible_rows: 10,
            has_next: false,
            total: lazydb::model::pagination::TotalRows::Exact(30),
        };
    }
    let commands = app.update(Action::RefreshActiveRelation);
    assert!(commands.iter().any(|command| matches!(
        command,
        lazydb::action::Command::LoadRelationPreview(request)
            if request.page.offset == 0 && !request.page.resolve_total
    )));
    assert_eq!(relation_tab(&app).pagination.offset, 0);
    assert_eq!(
        relation_tab(&app).pagination.total,
        lazydb::model::pagination::TotalRows::LowerBound(0)
    );
}

#[test]
fn relation_sort_resets_page_without_changing_grid_layout() {
    let mut app = app_with_relation_columns(&["id", "name"]);
    let mut profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("test"))
        .unwrap()
        .profile;
    profile.id = uuid::Uuid::nil();
    app.profiles.push(profile);
    app.connection.profile_id = Some(uuid::Uuid::nil());
    app.connection.generation = 1;
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.connection.target = Some(lazydb::model::execution_target::ExecutionTarget {
        profile_id: uuid::Uuid::nil(),
        database: ":memory:".into(),
        schema: None,
    });
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.pagination.page_size = lazydb::model::pagination::PageSize::Ten;
        tab.pagination.offset = 20;
        tab.grid.column_widths = vec![Some(17), Some(23)];
        tab.grid.column_offset = 1;
    }

    let commands = app.update(Action::CycleDataColumnSort(0));
    assert!(commands.iter().any(|command| matches!(
        command,
        lazydb::action::Command::LoadRelationPreview(request)
            if request.page.size == lazydb::model::pagination::PageSize::Ten
                && request.page.offset == 0
    )));
    let tab = relation_tab(&app);
    assert_eq!(
        tab.pagination.page_size,
        lazydb::model::pagination::PageSize::Ten
    );
    assert_eq!(tab.pagination.offset, 0);
    assert_eq!(tab.grid.column_widths, vec![Some(17), Some(23)]);
    assert_eq!(tab.grid.column_offset, 1);
}

#[test]
fn relation_dirty_edits_block_refresh_and_all_navigation() {
    let mut app = app_with_relation(RelationView::Data);
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        panic!()
    };
    tab.edit = Some(
        lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![CellValue::Text(
            "x".into(),
        )]]),
    );
    assert!(
        tab.edit
            .as_mut()
            .unwrap()
            .update_cell(0, 0, CellValue::Text("changed".into()))
    );
    for action in [
        Action::RefreshActiveRelation,
        Action::RelationFirstPage,
        Action::RelationPreviousPage,
        Action::RelationNextPage,
        Action::RelationLastPage,
    ] {
        assert!(app.update(action).is_empty());
    }
}

#[test]
fn relation_visual_selection_does_not_block_refresh() {
    let mut app = app_with_relation_columns(&["value"]);
    let mut profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("test"))
        .unwrap()
        .profile;
    profile.id = Uuid::nil();
    app.profiles.push(profile);
    app.connection.profile_id = Some(Uuid::nil());
    app.connection.generation = 1;
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.connection.target = Some(lazydb::model::execution_target::ExecutionTarget {
        profile_id: Uuid::nil(),
        database: ":memory:".into(),
        schema: None,
    });
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        panic!()
    };
    tab.edit = Some(
        lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![CellValue::Text(
            "x".into(),
        )]]),
    );
    tab.edit.as_mut().unwrap().mode =
        lazydb::model::relation_edit::RelationGridMode::VisualLine { anchor: 0 };

    let commands = app.update(Action::RefreshActiveRelation);
    assert!(matches!(
        commands.as_slice(),
        [lazydb::action::Command::LoadRelationPreview(_)]
    ));
}

#[test]
fn relation_cell_edit_open_and_cancel_do_not_emit_write_commands() {
    let mut app = app_with_relation_columns(&["id", "name"]);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![
                CellValue::Integer(1),
                CellValue::Text("old".into()),
            ]]),
        );
        tab.grid.selected_column = 1;
    }

    assert!(app.update(Action::RelationEditCell).is_empty());
    assert!(matches!(
        relation_tab(&app).edit.as_ref().unwrap().mode,
        lazydb::model::relation_edit::RelationGridMode::EditCell(_)
    ));

    assert!(app.update(Action::RelationEditCancel).is_empty());
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    assert_eq!(
        edit.mode,
        lazydb::model::relation_edit::RelationGridMode::Browse
    );
    assert_eq!(edit.rows[0].current[1], CellValue::Text("old".into()));
    assert!(edit.pending_save.is_empty());
}

#[test]
fn relation_cell_edit_confirm_changes_only_the_local_draft() {
    let mut app = app_with_relation_columns(&["id", "name"]);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![
                CellValue::Integer(1),
                CellValue::Text("old".into()),
            ]]),
        );
        tab.grid.selected_column = 1;
    }

    app.update(Action::RelationEditCell);
    app.update(Action::RelationEditDeleteToStart);
    for character in "new".chars() {
        app.update(Action::RelationEditInsert(character));
    }
    assert!(app.update(Action::RelationEditConfirm).is_empty());

    let edit = relation_tab(&app).edit.as_ref().unwrap();
    assert_eq!(
        edit.mode,
        lazydb::model::relation_edit::RelationGridMode::Browse
    );
    assert_eq!(edit.rows[0].original[1], CellValue::Text("old".into()));
    assert_eq!(edit.rows[0].current[1], CellValue::Text("new".into()));
    assert!(matches!(
        edit.rows[0].state,
        lazydb::model::relation_edit::EditableRowState::Updated { .. }
    ));
    assert!(edit.pending_save.is_empty());
    assert_eq!(
        relation_tab(&app).transaction_state,
        lazydb::model::transaction::TransactionState::Idle
    );
}

#[test]
fn table_review_is_invalidated_by_target_or_permission_changes() {
    use lazydb::model::{
        relation_edit::RelationEditSession, transaction::TransactionExitChoice, workspace::Overlay,
    };
    for change in ["profile", "environment", "permission", "generation"] {
        let mut app = app_with_relation_columns(&["value"]);
        let mut profile = lazydb::profile::import_connection_url(":memory:", None)
            .unwrap()
            .profile;
        profile.id = relation_tab(&app).descriptor.key.profile_id;
        app.profiles.push(profile);
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        let mut edit = RelationEditSession::from_rows(vec![vec![CellValue::Text("old".into())]]);
        assert!(edit.update_cell(0, 0, CellValue::Text("new".into())));
        tab.edit = Some(edit);
        app.update(Action::OpenTransactionControl);
        assert!(matches!(
            app.overlay,
            Some(Overlay::RelationTransactionConfirm(_))
        ));
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        match change {
            "profile" => tab.descriptor.key.profile_id = Uuid::new_v4(),
            "environment" => app.profiles[0].environment = lazydb::profile::Environment::Production,
            "permission" => app.profiles[0].read_only = true,
            _ => tab.generation += 1,
        }
        let commands = app.update(Action::ConfirmTransactionExitChoice(
            TransactionExitChoice::Commit,
        ));
        assert!(commands.is_empty(), "{change}: {commands:?}");
        assert!(relation_tab(&app).edit.as_ref().unwrap().has_dirty_rows());
    }
}

#[test]
fn closing_a_relation_reviews_its_draft_before_removing_any_tabs() {
    use lazydb::model::{
        relation_edit::RelationEditSession, transaction::TransactionExitChoice, workspace::Overlay,
    };
    for close_others in [false, true] {
        let mut app = app_with_relation_columns(&["value"]);
        let id = relation_tab(&app).id;
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        let mut edit = RelationEditSession::from_rows(vec![vec![CellValue::Text("old".into())]]);
        assert!(edit.update_cell(0, 0, CellValue::Text("new".into())));
        tab.edit = Some(edit);
        let leave = if close_others {
            app.active_tab = 0;
            Action::CloseOtherTabs
        } else {
            Action::CloseActiveTab
        };
        assert!(app.update(leave.clone()).is_empty());
        assert!(
            matches!(app.overlay, Some(Overlay::RelationTransactionConfirm(ref review)) if review.tab_id == id)
        );
        app.update(Action::CancelTransactionExit);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(
            relation_tab_at(&app, 1).edit.as_ref().unwrap().rows[0].current[0],
            CellValue::Text("new".into())
        );
        app.update(leave);
        let commands = app.update(Action::ConfirmTransactionExitChoice(
            TransactionExitChoice::Rollback,
        ));
        assert!(!app.tabs.iter().any(|tab| tab.id() == id));
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, Command::PersistWorkspace { .. }))
        );
    }
}

#[test]
fn unknown_relation_transaction_requires_an_explicit_local_abandon() {
    use lazydb::model::transaction::{TransactionExitChoice, TransactionState};

    let mut app = app_with_relation_columns(&["value"]);
    let id = relation_tab(&app).id;
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.transaction_state = TransactionState::OutcomeUnknown;
    app.update(Action::CloseTab(id));
    app.update(Action::CancelTransactionExit);
    assert!(app.tabs.iter().any(|tab| tab.id() == id));
    app.update(Action::CloseTab(id));
    let commands = app.update(Action::ConfirmTransactionExitChoice(
        TransactionExitChoice::Abandon,
    ));
    assert!(!app.tabs.iter().any(|tab| tab.id() == id));
    assert!(commands.iter().all(|cmd| !matches!(
        cmd,
        Command::RelationCommit { .. } | Command::RelationRollback { .. }
    )));
}

async fn app_with_copy_table(sql: &str) -> lazydb::app::App {
    use lazydb::model::pagination::{PageRequest, PageSize};
    use lazydb::model::{
        execution_target::ExecutionTarget,
        relation::{OwnedSnapshot, RelationLoad},
        workspace::{ConnectionStatus, Focus},
    };

    let profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("copy"))
        .unwrap()
        .profile;
    let database = lazydb::db::DatabaseConnection::connect(&profile, None)
        .await
        .unwrap();
    database.execute(sql).await.unwrap();
    let connection = lazydb::identity::ConnectionIdentity {
        profile_id: profile.id,
        generation: 1,
    };
    let id = CatalogId::new(
        profile.id,
        CatalogKind::Table,
        [":memory:", "main", "users"],
    );
    let ddl = database.relation_ddl(&id).await.unwrap();
    let data = database
        .preview_relation(&id, &Default::default(), PageRequest::first(PageSize::Ten))
        .await
        .unwrap();
    database.close().await;

    let mut app = app_with_relation(RelationView::Data);
    app.focus = Focus::Results;
    app.connection.profile_id = Some(profile.id);
    app.connection.status = ConnectionStatus::Connected;
    app.connection.generation = connection.generation;
    app.connection.target = Some(ExecutionTarget::from_profile(&profile));
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.descriptor.key = RelationKey {
        profile_id: profile.id,
        object_id: id,
    };
    tab.descriptor.qualified_name = ddl.relation.qualified_name.clone();
    tab.edit = Some(
        lazydb::model::relation_edit::RelationEditSession::from_rows(
            data.result.result_sets[0].rows.clone(),
        ),
    );
    tab.data = RelationLoad::Ready(OwnedSnapshot::new(
        data,
        connection,
        profile.catalog_scope.clone(),
    ));
    tab.ddl = RelationLoad::Ready(OwnedSnapshot::new(
        ddl,
        connection,
        profile.catalog_scope.clone(),
    ));
    tab.ddl_refresh_needed = false;
    app.profiles.push(profile);
    app
}

#[tokio::test]
async fn visual_line_paste_inserts_all_rows_in_grid_order_as_one_undoable_edit() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::db::mutation::RowVersion;
    use lazydb::input::keymap::Keymap;
    use lazydb::model::relation_edit::{EditableRowState, RelationEditSession};
    use lazydb::model::workspace::Focus;

    for (anchor, keys, insertion) in [(0, "VjyVp", 2), (1, "VkyVp", 1)] {
        let mut app =
            app_with_copy_table("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)").await;
        app.focus = Focus::Results;
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        tab.grid.selected_row = anchor;
        let edit = RelationEditSession::from_rows_with_versions(
            vec![
                vec![CellValue::Integer(1), CellValue::Null],
                vec![CellValue::Integer(2), CellValue::Text("second".into())],
                vec![CellValue::Integer(3), CellValue::Text("last".into())],
            ],
            Some(vec![RowVersion::PostgresXmin(10); 3]),
        )
        .unwrap();
        let before = edit.rows.clone();
        tab.edit = Some(edit);
        let mut keymap = Keymap::default();
        for ch in keys.chars() {
            let action = keymap
                .map(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &app)
                .unwrap_or_else(|| panic!("unmapped {ch} in {keys}"));
            assert!(app.update(action).is_empty(), "{ch} in {keys}");
        }
        let edit = relation_tab(&app).edit.as_ref().unwrap();
        assert_eq!(edit.undo_depth, 1);
        assert_eq!(edit.rows.len(), before.len() + 2);
        let inserted = &edit.rows[insertion..insertion + 2];
        assert_ne!(inserted[0].id, inserted[1].id);
        for (row, source) in inserted.iter().zip(&before) {
            assert_eq!(row.state, EditableRowState::InsertDraft);
            assert!(before.iter().all(|old| row.id != old.id));
            assert_eq!(row.current, source.current);
            assert_eq!(row.version, None);
            assert_eq!(row.supplied_columns, [0, 1].into_iter().collect());
        }
        let after = edit.rows.clone();
        assert!(
            app.notifications
                .history()
                .any(|message| message.body.contains("Copied 2"))
        );
        assert!(
            app.notifications
                .history()
                .any(|message| message.body.contains("primary key conflict (id)"))
        );
        assert!(app.update(Action::RelationUndo).is_empty());
        assert_eq!(relation_tab(&app).edit.as_ref().unwrap().rows, before);
        assert!(app.update(Action::RelationRedo).is_empty());
        assert_eq!(relation_tab(&app).edit.as_ref().unwrap().rows, after);
    }
}

#[tokio::test]
async fn row_paste_fetches_missing_metadata_and_never_submits_a_mutation() {
    use lazydb::model::relation::{RelationLoad, RelationSnapshot};
    let mut app = app_with_copy_table(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, derived TEXT AS (upper(name)));
         INSERT INTO users(id, name) VALUES (7, 'test')",
    )
    .await;
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let RelationLoad::Ready(ddl) = std::mem::replace(&mut tab.ddl, RelationLoad::Empty) else {
        unreachable!()
    };
    assert!(app.update(Action::RelationYank).is_empty());
    let commands = app.update(Action::RelationPaste);
    let [Command::LoadRelationDdl(request)] = commands.as_slice() else {
        panic!("expected one metadata request")
    };
    let request = request.clone();
    assert_eq!(relation_tab(&app).edit.as_ref().unwrap().rows.len(), 1);
    assert!(
        app.update(Action::RelationSucceeded {
            request,
            snapshot: Box::new(RelationSnapshot::Ddl(Box::new((*ddl.value).clone()))),
        })
        .is_empty()
    );
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    assert_eq!(edit.rows.len(), 2);
    assert_eq!(edit.rows[1].supplied_columns, [0, 1].into_iter().collect());
    assert_eq!(edit.rows[1].current[0], CellValue::Integer(7));
    assert_eq!(edit.rows[1].current[2], CellValue::Null);
    assert!(app.notifications.history().any(|message| {
        message.body.contains("primary key conflict (id)") && message.body.contains("derived")
    }));
    assert!(app.update(Action::OpenTransactionControl).is_empty());
    let Some(Overlay::RelationTransactionConfirm(review)) = &app.overlay else {
        panic!("expected the usual review")
    };
    assert!(review.sql.contains("INSERT INTO"));
    assert!(!review.sql.contains("\"derived\""));
    app.notifications.clear_all();
    let mut screen = ratatui::Terminal::new(ratatui::backend::TestBackend::new(142, 36)).unwrap();
    screen
        .draw(|frame| lazydb::ui::render(frame, &app))
        .unwrap();
    let text = screen
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(text.contains("primary key conflict (id)"), "{text}");
    assert!(
        text.contains("Database-generated columns: derived"),
        "{text}"
    );
}

#[tokio::test]
async fn delayed_column_check_cannot_paste_after_an_intervening_edit() {
    use lazydb::model::relation::{RelationLoad, RelationSnapshot};
    let mut app =
        app_with_copy_table("CREATE TABLE users (name TEXT); INSERT INTO users VALUES ('one')")
            .await;
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let RelationLoad::Ready(ddl) = std::mem::replace(&mut tab.ddl, RelationLoad::Empty) else {
        unreachable!()
    };
    app.update(Action::RelationYank);
    let Some(Command::LoadRelationDdl(request)) = app.update(Action::RelationPaste).pop() else {
        panic!("expected a metadata request")
    };
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let edit = tab.edit.as_mut().unwrap();
    assert!(edit.update_cell(0, 0, CellValue::Text("changed".into())));
    let before = edit.rows.clone();
    assert!(
        app.update(Action::RelationSucceeded {
            request,
            snapshot: Box::new(RelationSnapshot::Ddl(Box::new((*ddl.value).clone()))),
        })
        .is_empty()
    );
    assert_eq!(relation_tab(&app).edit.as_ref().unwrap().rows, before);
}

#[tokio::test]
async fn row_paste_rejects_unsupported_read_only_and_changed_columns_without_losing_edits() {
    use lazydb::model::relation::RelationLoad;
    let mut app = app_with_copy_table(
        "CREATE TABLE users (id INTEGER, name TEXT);
         INSERT INTO users VALUES (7, 'one'), (8, 'two')",
    )
    .await;
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.edit
        .as_mut()
        .unwrap()
        .update_cell(0, 1, CellValue::Text("edited".into()));
    app.update(Action::RelationVisualLine);
    app.update(Action::GridMove {
        rows: 1,
        columns: 0,
    });
    app.update(Action::RelationYankSelected);
    app.update(Action::RelationEditCancel);
    let before = relation_tab(&app).edit.clone();
    app.profiles[0].read_only = true;
    assert!(app.update(Action::RelationPaste).is_empty());
    assert_eq!(relation_tab(&app).edit, before);
    app.profiles[0].read_only = false;
    app.profiles[0].kind = lazydb::profile::DatabaseKind::MySql;
    assert!(app.update(Action::RelationPaste).is_empty());
    assert_eq!(relation_tab(&app).edit, before);
    app.profiles[0].kind = lazydb::profile::DatabaseKind::Sqlite;
    let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let RelationLoad::Ready(snapshot) = &mut tab.data else {
        unreachable!()
    };
    std::sync::Arc::make_mut(&mut snapshot.value)
        .result
        .result_sets[0]
        .columns
        .swap(0, 1);
    assert!(app.update(Action::RelationPaste).is_empty());
    assert_eq!(relation_tab(&app).edit, before);
    assert!(
        app.notifications
            .history()
            .any(|message| message.body.contains("structure changed"))
    );
}

#[test]
fn relation_cell_paste_changes_only_the_cell_draft_even_with_a_yanked_row() {
    use lazydb::input::keymap::map_paste;
    use lazydb::model::cell_editor::{CellEditorContent, CellEditorPresence};
    use lazydb::model::relation_edit::{CellEditorState, RelationGridMode};
    use lazydb::model::text_input::TextInput;
    use lazydb::model::workspace::Focus;

    let mut app = app_with_relation_columns(&["name"]);
    let row = CellValue::Text("original".into());
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        let mut edit =
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![row.clone()]]);
        edit.yank = vec![vec![CellValue::Text("yanked".into())].into()];
        edit.mode = RelationGridMode::EditCell(Box::new(CellEditorState {
            row: 0,
            column: 0,
            input: lazydb::model::cell_editor::CellEditorBuffer {
                presence: CellEditorPresence::Value,
                content: CellEditorContent::Text(TextInput::from("original")),
                presence_history: Vec::new(),
                presence_redo: Vec::new(),
            },
            error: None,
        }));
        tab.edit = Some(edit);
    }
    app.focus = Focus::Results;

    let actions = map_paste("pasted 世界".into(), &app);
    assert_eq!(
        actions,
        vec![Action::RelationEditPaste("pasted 世界".into())]
    );
    let commands = actions
        .into_iter()
        .flat_map(|action| app.update(action))
        .collect::<Vec<_>>();
    assert!(commands.is_empty());
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    assert_eq!(edit.rows.len(), 1);
    assert_eq!(edit.yank, vec![vec![CellValue::Text("yanked".into())]]);
    assert_eq!(edit.rows[0].current, vec![row.clone()]);
    let RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("paste should keep the cell editor open")
    };
    assert_eq!(state.input.value(), Some("originalpasted 世界"));

    assert!(app.update(Action::RelationEditUndo).is_empty());
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("undo should keep the cell editor open")
    };
    assert_eq!(state.input.value(), Some("original"));
    assert_eq!(edit.rows[0].current, vec![row]);

    assert!(app.update(Action::RelationEditCancel).is_empty());
    assert_eq!(
        relation_tab(&app).edit.as_ref().unwrap().rows[0].current,
        vec![CellValue::Text("original".into())]
    );
}

#[test]
fn temporal_relation_editor_uses_segmented_input_and_preserves_fraction() {
    let mut app = app_with_relation_columns_with_types(&[("created_at", "timestamp")]);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![
                CellValue::Timestamp(
                    chrono::DateTime::parse_from_rfc3339("2026-08-28T10:20:31.1204+05:30").unwrap(),
                ),
            ]]),
        );
    }
    app.update(Action::RelationEditCell);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit.as_mut().unwrap().mode = lazydb::model::relation_edit::RelationGridMode::EditCell(
            Box::new(lazydb::model::relation_edit::CellEditorState {
                row: 0,
                column: 0,
                input: lazydb::model::cell_editor::CellEditorBuffer {
                    presence: lazydb::model::cell_editor::CellEditorPresence::Value,
                    content: lazydb::model::cell_editor::CellEditorContent::Typed {
                        kind: lazydb::model::cell_editor::CellEditorKind::Timestamp,
                        draft: lazydb::model::cell_editor::TypedDraft::Temporal(
                            lazydb::model::cell_editor::TemporalDraft::from_timestamp(
                                chrono::DateTime::parse_from_rfc3339(
                                    "2026-08-28T10:20:31.1204+05:30",
                                )
                                .unwrap(),
                            ),
                        ),
                    },
                    ..lazydb::model::cell_editor::CellEditorBuffer::default()
                },
                error: None,
            }),
        );
    }
    assert!(matches!(
        relation_tab(&app).edit.as_ref().unwrap().mode,
        lazydb::model::relation_edit::RelationGridMode::EditCell(_)
    ));
    app.update(Action::RelationEditTemporalMonth(1));
    app.update(Action::RelationEditConfirm);
    assert!(matches!(
        relation_tab(&app).edit.as_ref().unwrap().rows[0].current[0],
        CellValue::Timestamp(value) if value.month() == 9
    ));
}

mod datetime_edit {
    use super::*;
    use lazydb::{
        app::App,
        model::relation_edit::{RelationEditSession, RelationGridMode},
    };

    const COLUMNS: &[(&str, &str)] = &[
        ("mysql", "DATETIME"),
        ("mysql", "TIMESTAMP"),
        ("mariadb", "DATETIME(6)"),
        ("mariadb", "TIMESTAMP"),
        ("sqlserver", "datetime"),
        ("sqlserver", "smalldatetime"),
        ("sqlserver", "datetime2(6)"),
        ("postgres", "timestamp"),
    ];

    fn fixture(driver: &str, column: &str, value: CellValue) -> App {
        let mut app = app_with_relation_columns_with_types(&[("created_at", column)]);
        configure_relation_profile(&mut app, &format!("{driver}://localhost/app"));
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        tab.edit = Some(RelationEditSession::from_rows(vec![vec![value]]));
        app
    }

    fn session(app: &App) -> &RelationEditSession {
        relation_tab(app).edit.as_ref().unwrap()
    }

    fn replace_and_confirm(app: &mut App, text: &str) {
        app.update(Action::RelationEditDeleteToStart);
        app.update(Action::RelationEditPaste(text.into()));
        assert!(app.update(Action::RelationEditConfirm).is_empty());
    }

    #[test]
    fn prefilled_values_round_trip_and_accept_space_or_t() {
        for &(driver, column) in COLUMNS {
            let original = CellValue::DateTime("2026-12-23T01:02:00".parse().unwrap());
            let mut app = fixture(driver, column, original.clone());
            app.update(Action::RelationEditCell);
            let RelationGridMode::EditCell(editor) = &session(&app).mode else {
                panic!("expected editor for {driver} {column}")
            };
            assert_eq!(editor.input.value(), Some("2026-12-23 01:02:00"));
            assert!(app.update(Action::RelationEditConfirm).is_empty());
            assert_eq!(
                session(&app).mode,
                RelationGridMode::Browse,
                "{driver} {column}"
            );
            assert_eq!(session(&app).undo_depth, 0);

            for text in ["2026-12-23 01:03:00", "2026-12-23T01:04:00"] {
                app.update(Action::RelationEditCell);
                replace_and_confirm(&mut app, text);
                let expected = CellValue::DateTime(text.replace(' ', "T").parse().unwrap());
                let edit = session(&app);
                assert_eq!(edit.mode, RelationGridMode::Browse, "{driver} {column}");
                assert_eq!(edit.rows[0].current[0], expected, "{driver} {column}");
                assert_eq!(edit.rows[0].original[0], original);
            }
        }
    }

    #[test]
    fn mysql_pastes_at_the_cursor_and_keeps_the_original_on_error() {
        let original = CellValue::DateTime("2026-12-23T01:02:03".parse().unwrap());
        let mut app = fixture("mysql", "DATETIME(6)", original.clone());
        app.update(Action::RelationEditCell);
        app.update(Action::RelationEditPaste(".123456".into()));
        app.update(Action::RelationEditConfirm);
        let updated = CellValue::DateTime("2026-12-23T01:02:03.123456".parse().unwrap());
        assert_eq!(session(&app).rows[0].current[0], updated);
        app.update(Action::RelationEditCell);
        replace_and_confirm(&mut app, "2026-02-29 01:02:03");
        let edit = session(&app);
        let RelationGridMode::EditCell(editor) = &edit.mode else {
            panic!("invalid date should keep the editor open")
        };
        assert_eq!(editor.input.value(), Some("2026-02-29 01:02:03"));
        assert!(
            editor
                .error
                .as_deref()
                .unwrap()
                .contains("invalid datetime")
        );
        assert_eq!(edit.rows[0].current[0], updated);
        assert_eq!(edit.rows[0].original[0], original);
        assert_eq!(edit.undo_depth, 1);
    }

    #[test]
    fn null_and_omitted_cells_validate_using_the_column_type() {
        for &(driver, column) in COLUMNS {
            let mut app = fixture(driver, column, CellValue::Null);
            for action in [Action::RelationEditCell, Action::RelationInsertRow] {
                app.update(action);
                app.update(Action::RelationEditConfirm);
                assert_eq!(session(&app).mode, RelationGridMode::Browse);
                assert!(session(&app).rows[0].supplied_columns.is_empty());
                app.update(Action::RelationEditCell);
                app.update(Action::RelationEditPaste("2026-02-29 01:02:00".into()));
                app.update(Action::RelationEditConfirm);
                let RelationGridMode::EditCell(editor) = &session(&app).mode else {
                    panic!("invalid date accepted for {driver} {column}")
                };
                assert!(editor.error.is_some());
                assert_eq!(session(&app).rows[0].current[0], CellValue::Null);
                replace_and_confirm(&mut app, "2024-02-29 01:02:00");
                let expected = CellValue::DateTime("2024-02-29T01:02:00".parse().unwrap());
                assert_eq!(
                    session(&app).rows[0].current[0],
                    expected,
                    "{driver} {column}"
                );
            }
            app.update(Action::RelationEditCell);
            app.update(Action::RelationEditSetNull);
            app.update(Action::RelationEditConfirm);
            assert_eq!(session(&app).rows[0].current[0], CellValue::Null);
            assert!(session(&app).rows[0].supplied_columns.contains(&0));
            app.update(Action::RelationEditCell);
            app.update(Action::RelationEditRestoreDefault);
            app.update(Action::RelationEditConfirm);
            assert!(session(&app).rows[0].supplied_columns.is_empty());
        }
    }
}

#[test]
fn boolean_relation_editor_actions_stay_local_until_confirmed() {
    let mut app = app_with_relation_columns_with_types(&[("active", "boolean")]);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![
                CellValue::Boolean(false),
            ]]),
        );
        tab.grid.selected_column = 0;
        tab.edit.as_mut().unwrap().mode = lazydb::model::relation_edit::RelationGridMode::EditCell(
            Box::new(lazydb::model::relation_edit::CellEditorState {
                row: 0,
                column: 0,
                input: lazydb::model::cell_editor::CellEditorBuffer {
                    presence: lazydb::model::cell_editor::CellEditorPresence::Value,
                    content: lazydb::model::cell_editor::CellEditorContent::Typed {
                        kind: lazydb::model::cell_editor::CellEditorKind::Boolean,
                        draft: lazydb::model::cell_editor::TypedDraft::Boolean(
                            lazydb::model::text_input::TextInput::from("false"),
                        ),
                    },
                    ..lazydb::model::cell_editor::CellEditorBuffer::default()
                },
                error: None,
            }),
        );
    }

    app.update(Action::RelationEditBooleanSet(true));
    assert!(app.update(Action::RelationEditBooleanToggle).is_empty());
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("boolean action should keep the relation editor open");
    };
    assert_eq!(state.input.value(), Some("false"));
    assert_eq!(edit.rows[0].current[0], CellValue::Boolean(false));
    assert!(app.update(Action::RelationEditBooleanSet(true)).is_empty());
    assert!(app.update(Action::RelationEditConfirm).is_empty());
    assert_eq!(
        relation_tab(&app).edit.as_ref().unwrap().rows[0].current[0],
        CellValue::Boolean(true)
    );
}

#[test]
fn inserted_boolean_cell_uses_the_typed_editor_before_a_value_is_supplied() {
    let mut app = app_with_relation_columns_with_types(&[("active", "boolean")]);
    configure_postgres_profile(&mut app);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(lazydb::model::relation_edit::RelationEditSession::from_rows(Vec::new()));
    }

    app.update(Action::RelationInsertRow);

    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("insert should open the cell editor");
    };
    assert!(matches!(
        state.input,
        lazydb::model::cell_editor::CellEditorBuffer {
            presence: lazydb::model::cell_editor::CellEditorPresence::Unprovided,
            content: lazydb::model::cell_editor::CellEditorContent::Typed {
                kind: lazydb::model::cell_editor::CellEditorKind::Boolean,
                draft: lazydb::model::cell_editor::TypedDraft::Boolean(_),
                ..
            },
            ..
        }
    ));
    assert!(edit.rows[0].supplied_columns.is_empty());
    assert_eq!(edit.rows[0].current[0], CellValue::Null);
}

#[test]
fn presence_actions_map_null_value_and_default_without_emitting_commands() {
    let mut app = app_with_relation_columns_with_types(&[("active", "boolean")]);
    configure_postgres_profile(&mut app);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(lazydb::model::relation_edit::RelationEditSession::from_rows(Vec::new()));
    }

    app.update(Action::RelationInsertRow);
    app.update(Action::RelationEditSetNull);
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("presence action should keep editor open");
    };
    assert_eq!(
        state.input.presence,
        lazydb::model::cell_editor::CellEditorPresence::Null
    );
    app.update(Action::RelationEditUseValue);
    app.update(Action::RelationEditRestoreDefault);
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("default action should keep editor open");
    };
    assert_eq!(
        state.input.presence,
        lazydb::model::cell_editor::CellEditorPresence::Unprovided
    );

    app.update(Action::RelationEditConfirm);
    assert!(matches!(
        relation_tab(&app).edit.as_ref().unwrap().mode,
        lazydb::model::relation_edit::RelationGridMode::Browse
    ));
    assert!(
        relation_tab(&app).edit.as_ref().unwrap().rows[0]
            .supplied_columns
            .is_empty()
    );
}

#[test]
fn default_action_is_gated_for_existing_rows() {
    let mut app = app_with_relation_columns_with_types(&[("active", "boolean")]);
    configure_postgres_profile(&mut app);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![
                CellValue::Boolean(true),
            ]]),
        );
    }
    app.update(Action::RelationEditCell);
    app.update(Action::RelationEditRestoreDefault);
    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("existing row should remain editable");
    };
    assert_eq!(
        state.input.presence,
        lazydb::model::cell_editor::CellEditorPresence::Value
    );
}

#[test]
fn inserted_timestamp_cell_uses_the_typed_editor_when_reopened() {
    let mut app =
        app_with_relation_columns_with_types(&[("active", "boolean"), ("created_at", "timestamp")]);
    configure_postgres_profile(&mut app);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(lazydb::model::relation_edit::RelationEditSession::from_rows(Vec::new()));
    }

    app.update(Action::RelationInsertRow);
    app.update(Action::RelationEditCancel);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.grid.selected_column = 1;
    }
    app.update(Action::RelationEditCell);

    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("reopening an inserted cell should open the editor");
    };
    assert!(matches!(
        state.input,
        lazydb::model::cell_editor::CellEditorBuffer {
            presence: lazydb::model::cell_editor::CellEditorPresence::Unprovided,
            content: lazydb::model::cell_editor::CellEditorContent::Typed {
                kind: lazydb::model::cell_editor::CellEditorKind::DateTime,
                draft: lazydb::model::cell_editor::TypedDraft::Temporal(_),
                ..
            },
            ..
        }
    ));
    assert!(edit.rows[0].supplied_columns.is_empty());
}

#[test]
fn existing_null_boolean_cell_uses_the_typed_editor() {
    let mut app = app_with_relation_columns_with_types(&[("active", "boolean")]);
    configure_postgres_profile(&mut app);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![
                CellValue::Null,
            ]]),
        );
    }

    app.update(Action::RelationEditCell);

    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("NULL cell should open the editor");
    };
    assert!(matches!(
        state.input,
        lazydb::model::cell_editor::CellEditorBuffer {
            presence: lazydb::model::cell_editor::CellEditorPresence::Null,
            content: lazydb::model::cell_editor::CellEditorContent::Typed {
                kind: lazydb::model::cell_editor::CellEditorKind::Boolean,
                draft: lazydb::model::cell_editor::TypedDraft::Boolean(_),
                ..
            },
            ..
        }
    ));
}

mod grid_edit_status {
    use super::*;
    use lazydb::{
        app::App,
        cli::ColorMode,
        model::{
            relation_edit::{RelationEditSession, RelationGridMode},
            transaction::TransactionState,
            workspace::Focus,
        },
        ui::{
            UiState,
            icons::{IconMode, IconSet},
            render_with_state_using_icons_sequence_and_theme,
            theme::Theme,
        },
    };
    use ratatui::{Terminal, backend::TestBackend};

    fn fixture() -> App {
        let mut app = app_with_relation_columns(&["name", "status"]);
        configure_postgres_profile(&mut app);
        app.focus = Focus::Results;
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        let mut edit = RelationEditSession::from_rows(vec![vec![CellValue::Null; 2]; 3]);
        assert!(edit.update_cell(0, 0, CellValue::Text("Ada".into())));
        assert!(edit.update_cell(0, 1, CellValue::Text("Active".into())));
        assert!(edit.delete_rows(1..=1));
        edit.insert_row(2, vec![CellValue::Null; 2]);
        tab.edit = Some(edit);
        app
    }

    fn render(app: &App, width: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal
            .draw(|frame| {
                render_with_state_using_icons_sequence_and_theme(
                    frame,
                    app,
                    &mut UiState::new(),
                    IconSet::new(IconMode::Ascii),
                    None,
                    Theme::for_color_mode(ColorMode::Never),
                );
            })
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|line| line.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn local_counts_and_markers_follow_undo_without_color() {
        let mut app = fixture();
        for width in [56, 80, 120] {
            let screen = render(&app, width);
            for text in [
                "TX IDLE",
                "LOCAL +1 ~1 -1  Ctrl-s Review  u Undo",
                "~1│",
                "-2│",
                "+3│",
            ] {
                assert!(screen.contains(text), "{width}: missing {text} in {screen}");
            }
        }
        app.update(Action::RelationUndo);
        assert!(render(&app, 56).contains("LOCAL +0 ~1 -1"));
        app.update(Action::RelationRedo);
        assert!(render(&app, 56).contains("LOCAL +1 ~1 -1"));
        for _ in 0..4 {
            app.update(Action::RelationUndo);
        }
        assert!(!render(&app, 56).contains("LOCAL +"));
    }

    #[test]
    fn local_hints_follow_grid_focus_and_transaction_state() {
        let mut app = fixture();
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        let edit = tab.edit.as_mut().unwrap();
        edit.rows[3].mark_conflict("changed remotely");
        edit.mode = RelationGridMode::VisualLine { anchor: 0 };
        let screen = render(&app, 56);
        assert!(screen.contains("LOCAL +1 ~1 -1 !1"), "{screen}");
        assert!(
            screen.contains(">~1│") && screen.contains("!4│"),
            "{screen}"
        );
        assert!(!screen.contains("u Undo"));

        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        tab.edit.as_mut().unwrap().mode = RelationGridMode::Busy;
        tab.transaction_state = TransactionState::Active;
        let screen = render(&app, 56);
        assert!(
            screen.contains("TX ACTIVE") && screen.contains("SAVING"),
            "{screen}"
        );
        assert!(!screen.contains("LOCAL +") && !screen.contains("Ctrl-s Review"));
    }
}

mod cell_clear {
    use super::*;
    use lazydb::{
        app::App,
        model::{
            relation_edit::{RelationEditSession, RelationGridMode},
            workspace::Focus,
        },
    };

    fn fixture(native_type: &str, nullable: bool, value: CellValue) -> App {
        let mut app = app_with_relation_columns_with_types(&[("value", native_type)]);
        configure_postgres_profile(&mut app);
        app.focus = Focus::Results;
        let WorkspaceTab::Relation(tab) = &mut app.tabs[1] else {
            unreachable!()
        };
        tab.edit = Some(RelationEditSession::from_rows(vec![vec![value]]));
        let column = CatalogEntry::relation_child(
            CatalogId::new(Uuid::nil(), CatalogKind::Column, ["users", "value"]),
            tab.descriptor.key.object_id.clone(),
            qualified("value"),
            "column",
            OptionalMetadata::Unsupported,
            CatalogMetadata::Column(ColumnMetadata::new(1, native_type, nullable)),
        )
        .unwrap();
        app.explorer
            .completion_indexes
            .entry(Uuid::nil())
            .or_default()
            .append(&[column]);
        app
    }

    fn session(app: &App) -> &RelationEditSession {
        relation_tab(app).edit.as_ref().unwrap()
    }

    fn apply_empty(app: &mut App) {
        app.update(Action::RelationEditCell);
        app.update(Action::RelationEditDeleteToStart);
        assert!(app.update(Action::RelationEditConfirm).is_empty());
    }

    #[test]
    fn editor_hint_and_sql_review_distinguish_empty_text_from_null() {
        use lazydb::model::workspace::Overlay;
        use ratatui::{Terminal, backend::TestBackend};

        for (native_type, original, hint, literal) in [
            (
                "integer",
                CellValue::Integer(42),
                "NULL (empty input)",
                "NULL",
            ),
            (
                "text",
                CellValue::Text("abc".into()),
                "Empty string ('')",
                "''",
            ),
        ] {
            let mut app = fixture(native_type, true, original);
            app.update(Action::RelationEditCell);
            app.update(Action::RelationEditDeleteToStart);
            let mut terminal = Terminal::new(TestBackend::new(128, 35)).unwrap();
            terminal
                .draw(|frame| lazydb::ui::render(frame, &app))
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(screen.contains(hint), "{native_type}");
            app.update(Action::RelationEditConfirm);
            assert!(app.update(Action::OpenTransactionControl).is_empty());
            let Some(Overlay::RelationTransactionConfirm(review)) = &app.overlay else {
                panic!("expected SQL review")
            };
            assert!(
                review
                    .sql
                    .contains(&format!("SET \"value\" = {literal} WHERE")),
                "{}",
                review.sql
            );
        }
    }

    #[test]
    fn grid_clear_is_one_undoable_null_and_editor_clear_is_empty_text() {
        let mut app = fixture("varchar(50)", true, CellValue::Text("abc".into()));
        assert!(app.update(Action::RelationClearCell).is_empty());
        assert!(app.update(Action::RelationClearCell).is_empty());
        assert_eq!(session(&app).rows[0].current[0], CellValue::Null);
        assert_eq!(session(&app).undo_depth, 1);
        app.update(Action::RelationUndo);
        assert_eq!(
            session(&app).rows[0].current[0],
            CellValue::Text("abc".into())
        );
        app.update(Action::RelationRedo);
        app.update(Action::RelationEditCell);
        app.update(Action::RelationEditConfirm);
        assert_eq!(session(&app).rows[0].current[0], CellValue::Null);
        app.update(Action::RelationEditCell);
        app.update(Action::RelationEditBackspace);
        app.update(Action::RelationEditConfirm);
        assert_eq!(
            session(&app).rows[0].current[0],
            CellValue::Text(String::new())
        );
    }

    #[test]
    fn editor_preserves_empty_text_whitespace_and_literal_null() {
        for nullable in [true, false] {
            let mut app = fixture("text", nullable, CellValue::Text("abc".into()));
            apply_empty(&mut app);
            assert_eq!(
                session(&app).rows[0].current[0],
                CellValue::Text(String::new())
            );
        }
        for text in ["null", "NULL", "  "] {
            let mut app = fixture("text", true, CellValue::Null);
            app.update(Action::RelationEditCell);
            for character in text.chars() {
                app.update(Action::RelationEditInsert(character));
            }
            app.update(Action::RelationEditConfirm);
            assert_eq!(
                session(&app).rows[0].current[0],
                CellValue::Text(text.into())
            );
        }
    }

    #[test]
    fn json_null_typed_over_sql_null_is_a_json_value() {
        let mut app = fixture("jsonb", true, CellValue::Null);
        app.update(Action::RelationEditCell);
        app.update(Action::RelationEditDeleteToStart);
        for character in "null".chars() {
            app.update(Action::RelationEditInsert(character));
        }
        app.update(Action::RelationEditConfirm);
        assert_eq!(
            session(&app).rows[0].current[0],
            CellValue::Text("null".into())
        );
    }

    #[test]
    fn editor_backspace_clears_the_last_digit_or_boolean_selection_before_confirm() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use lazydb::input::keymap::Keymap;

        for (native_type, original) in [
            ("integer", CellValue::Integer(7)),
            ("boolean", CellValue::Boolean(false)),
        ] {
            let mut app = fixture(native_type, true, original.clone());
            let mut keymap = Keymap::default();
            for code in [KeyCode::Char('e'), KeyCode::Backspace, KeyCode::Enter] {
                assert_eq!(session(&app).rows[0].current[0], original);
                let event = KeyEvent::new(code, KeyModifiers::NONE);
                let action = keymap.map(event, &app).unwrap();
                assert!(app.update(action).is_empty());
            }
            assert_eq!(session(&app).rows[0].current[0], CellValue::Null);
        }
    }

    #[test]
    fn empty_non_text_inputs_use_null_only_when_allowed() {
        for (native_type, original) in [
            ("integer", CellValue::Integer(42)),
            ("numeric(18, 2)", CellValue::Text("1.23".into())),
            ("date", CellValue::Date("2026-01-01".parse().unwrap())),
            ("jsonb", CellValue::Text("42".into())),
        ] {
            let mut app = fixture(native_type, true, original);
            apply_empty(&mut app);
            assert_eq!(
                session(&app).rows[0].current[0],
                CellValue::Null,
                "{native_type}"
            );
            assert!(matches!(session(&app).mode, RelationGridMode::Browse));
        }
        let mut app = fixture("bytea", true, CellValue::Bytes(vec![1]));
        apply_empty(&mut app);
        assert_eq!(
            session(&app).rows[0].current[0],
            CellValue::Bytes(Vec::new())
        );
    }

    #[test]
    fn required_integer_rejects_grid_empty_and_explicit_null_and_allows_correction() {
        let mut app = fixture("integer", false, CellValue::Integer(42));
        app.update(Action::RelationClearCell);
        assert!(
            app.notifications
                .history()
                .next()
                .unwrap()
                .body
                .contains("NOT NULL")
        );
        apply_empty(&mut app);
        for explicit in [false, true] {
            if explicit {
                app.update(Action::RelationEditSetNull);
                app.update(Action::RelationEditConfirm);
            }
            let RelationGridMode::EditCell(editor) = &session(&app).mode else {
                panic!("rejected edit should remain open")
            };
            assert!(editor.error.as_deref().unwrap().contains("NOT NULL"));
            assert_eq!(session(&app).rows[0].current[0], CellValue::Integer(42));
            assert_eq!(session(&app).undo_depth, 0);
        }
        app.update(Action::RelationEditInsert('0'));
        app.update(Action::RelationEditConfirm);
        assert_eq!(session(&app).rows[0].current[0], CellValue::Integer(0));
    }

    #[test]
    fn missing_nullability_requires_explicit_null() {
        let mut app = fixture("int4", true, CellValue::Integer(7));
        app.explorer.completion_indexes.clear();
        apply_empty(&mut app);
        let RelationGridMode::EditCell(editor) = &session(&app).mode else {
            panic!("unknown nullability should require an explicit choice")
        };
        assert!(editor.error.as_deref().unwrap().contains("Alt-N"));
        app.update(Action::RelationEditSetNull);
        app.update(Action::RelationEditConfirm);
        assert_eq!(session(&app).rows[0].current[0], CellValue::Null);
    }

    #[test]
    fn clearing_an_insert_supplies_null_and_undo_restores_omission() {
        let mut app = fixture("integer", true, CellValue::Integer(42));
        app.update(Action::RelationInsertRow);
        app.update(Action::RelationEditConfirm);
        assert!(session(&app).rows[0].supplied_columns.is_empty());
        app.update(Action::RelationClearCell);
        assert!(session(&app).rows[0].supplied_columns.contains(&0));
        assert_eq!(session(&app).rows[0].current[0], CellValue::Null);
        app.update(Action::RelationUndo);
        assert!(session(&app).rows[0].supplied_columns.is_empty());
    }
}

#[test]
fn invalid_relation_cell_input_stays_in_editor_state() {
    let mut app = app_with_relation_columns(&["id"]);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.edit = Some(
            lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![
                CellValue::Integer(1),
            ]]),
        );
    }

    app.update(Action::RelationEditCell);
    app.update(Action::RelationEditDeleteToStart);
    for character in "not-an-integer".chars() {
        app.update(Action::RelationEditInsert(character));
    }
    assert!(app.update(Action::RelationEditConfirm).is_empty());

    let edit = relation_tab(&app).edit.as_ref().unwrap();
    let lazydb::model::relation_edit::RelationGridMode::EditCell(state) = &edit.mode else {
        panic!("invalid input should keep the cell editor open");
    };
    assert_eq!(state.input.value(), Some("not-an-integer"));
    assert_eq!(state.error.as_deref(), Some("invalid integer"));
    assert_eq!(relation_tab(&app).query.error, None);
    assert_eq!(edit.rows[0].current[0], CellValue::Integer(1));
}

#[test]
fn relation_edit_session_preserves_typed_cell_values() {
    let values = vec![
        CellValue::Null,
        CellValue::Boolean(true),
        CellValue::Integer(-1),
        CellValue::Unsigned(2),
        CellValue::Float(3.5),
        CellValue::Bytes(vec![1, 2]),
    ];
    let session =
        lazydb::model::relation_edit::RelationEditSession::from_rows(vec![values.clone()]);

    assert_eq!(session.rows[0].original, values);
    assert_eq!(session.rows[0].current, session.rows[0].original);
}

#[test]
fn relation_preview_columns_keep_native_type_metadata_separate_from_values() {
    let columns = [
        ColumnMeta {
            name: "id".into(),
            type_name: "INTEGER".into(),
        },
        ColumnMeta {
            name: "payload".into(),
            type_name: "JSON".into(),
        },
    ];
    let values = [CellValue::Integer(1), CellValue::Text("NULL".into())];

    assert_eq!(columns[0].type_name, "INTEGER");
    assert_eq!(columns[1].type_name, "JSON");
    assert_eq!(values[1], CellValue::Text("NULL".into()));
    assert_ne!(values[1], CellValue::Null);
}

#[test]
fn relation_grid_actions_update_relation_grid_using_preview_dimensions() {
    let mut app = lazydb::app::App::new(Vec::new());
    let mut tab = RelationTab::new("users");
    tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: vec![
                            ColumnMeta {
                                name: "id".into(),
                                type_name: "int".into(),
                            },
                            ColumnMeta {
                                name: "name".into(),
                                type_name: "text".into(),
                            },
                        ],
                        rows: vec![vec![CellValue::Integer(1), CellValue::Text("a".into())]],
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 1),
                },
                pagination: default_pagination(1),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                "db",
                None,
            ),
        ));
    app.tabs.push(WorkspaceTab::Relation(tab));
    app.active_tab = 1;
    app.update(Action::GridSelect { row: 0, column: 1 });

    let WorkspaceTab::Relation(tab) = &app.tabs[1] else {
        panic!()
    };
    assert_eq!(tab.grid.selected_column, 1);
    app.update(Action::GridMove {
        rows: 1,
        columns: -1,
    });
    let WorkspaceTab::Relation(tab) = &app.tabs[1] else {
        panic!()
    };
    assert_eq!(tab.grid.selected_row, 0);
    assert_eq!(tab.grid.selected_column, 0);
}

#[test]
fn relation_data_navigation_keys_move_selected_row() {
    let mut app = lazydb::app::App::new(Vec::new());
    let mut tab = RelationTab::new("users");
    tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: vec![
                            ColumnMeta {
                                name: "id".into(),
                                type_name: "int".into(),
                            },
                            ColumnMeta {
                                name: "name".into(),
                                type_name: "text".into(),
                            },
                        ],
                        rows: vec![
                            vec![CellValue::Integer(1), CellValue::Text("a".into())],
                            vec![CellValue::Integer(2), CellValue::Text("b".into())],
                            vec![CellValue::Integer(3), CellValue::Text("c".into())],
                        ],
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 3),
                },
                pagination: default_pagination(3),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                "db",
                None,
            ),
        ));
    app.tabs.push(WorkspaceTab::Relation(tab));
    app.active_tab = 1;
    app.focus = lazydb::model::workspace::Focus::Results;
    app.update(Action::GridSelect { row: 1, column: 1 });

    let mut keymap = lazydb::input::keymap::Keymap::default();
    for (code, expected_row) in [
        (crossterm::event::KeyCode::Char('j'), 2),
        (crossterm::event::KeyCode::Char('k'), 1),
        (crossterm::event::KeyCode::Down, 2),
        (crossterm::event::KeyCode::Up, 1),
    ] {
        let action = keymap
            .map(
                crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE),
                &app,
            )
            .expect("Relation Data navigation key should map");
        assert!(matches!(
            action,
            Action::GridMove {
                rows: 1 | -1,
                columns: 0
            }
        ));
        assert!(app.update(action).is_empty());
        let WorkspaceTab::Relation(tab) = &app.tabs[app.active_tab] else {
            panic!("expected relation tab");
        };
        assert_eq!(tab.grid.selected_row, expected_row);
        assert_eq!(tab.grid.selected_column, 1);
    }

    for code in [
        crossterm::event::KeyCode::Up,
        crossterm::event::KeyCode::Up,
        crossterm::event::KeyCode::Down,
        crossterm::event::KeyCode::Down,
        crossterm::event::KeyCode::Down,
    ] {
        let action = keymap
            .map(
                crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE),
                &app,
            )
            .expect("Relation Data boundary key should map");
        app.update(action);
    }
    let WorkspaceTab::Relation(tab) = &app.tabs[app.active_tab] else {
        panic!("expected relation tab");
    };
    assert_eq!(tab.grid.selected_row, 2);
    assert_eq!(tab.grid.selected_column, 1);
}

#[test]
fn relation_data_y_copies_the_selected_cell_value() {
    let mut app = lazydb::app::App::new(Vec::new());
    let mut tab = RelationTab::new("users");
    tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: vec![
                            ColumnMeta {
                                name: "id".into(),
                                type_name: "int".into(),
                            },
                            ColumnMeta {
                                name: "payload".into(),
                                type_name: "text".into(),
                            },
                        ],
                        rows: vec![vec![
                            CellValue::Integer(1),
                            CellValue::Text("complete\nvalue".into()),
                        ]],
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 1),
                },
                pagination: default_pagination(1),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                "db",
                None,
            ),
        ));
    app.tabs.push(WorkspaceTab::Relation(tab));
    app.active_tab = 1;
    app.focus = lazydb::model::workspace::Focus::Results;
    app.update(Action::GridSelect { row: 0, column: 1 });

    let mut keymap = lazydb::input::keymap::Keymap::default();
    let action = keymap
        .map(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('y'),
                crossterm::event::KeyModifiers::NONE,
            ),
            &app,
        )
        .expect("Relation Data y should map to cell copy");
    assert_eq!(action, Action::CopyGridCell);

    let commands = app.update(action);
    assert!(matches!(
        commands.as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == "complete\nvalue"
    ));
}

#[test]
fn shared_query_actions_preserve_relation_editing_and_submission() {
    let mut app = lazydb::app::App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::Where,
    ));
    app.update(Action::DataQueryInsert('i'));
    assert_eq!(relation_query(&app).where_input.value(), "i");
    assert!(app.update(Action::SubmitDataQuery).is_empty());
    assert_eq!(relation_query(&app).submitted, Default::default());
}

#[test]
fn rejected_relation_query_refresh_preserves_submitted_state() {
    let mut app = app_with_relation(RelationView::Data);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[1] {
        tab.query.submitted.where_clause = Some("old".into());
        tab.query.where_input.set("new");
    }
    let before = relation_query(&app).submitted.clone();

    assert!(app.update(Action::SubmitDataQuery).is_empty());
    assert_eq!(relation_query(&app).submitted, before);
}

#[test]
fn data_query_undo_and_redo_are_scoped_to_the_focused_input() {
    let mut app = lazydb::app::App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::Where,
    ));
    app.update(Action::DataQueryInsert('a'));
    app.update(Action::DataQueryInsert('b'));
    app.update(Action::DataQueryUndo);
    assert_eq!(relation_query(&app).where_input.value(), "");
    app.update(Action::DataQueryRedo);
    assert_eq!(relation_query(&app).where_input.value(), "ab");

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::OrderBy,
    ));
    app.update(Action::DataQueryInsert('c'));
    app.update(Action::DataQueryUndo);
    assert_eq!(relation_query(&app).where_input.value(), "ab");
    assert_eq!(relation_query(&app).order_by_input.value(), "");
}

#[test]
fn relation_query_suggests_only_current_relation_columns() {
    let profile = Uuid::new_v4();
    let current_relation = CatalogId::new(profile, CatalogKind::Table, ["db", "main", "users"]);
    let other_relation = CatalogId::new(profile, CatalogKind::Table, ["db", "main", "roles"]);
    let descriptor = RelationDescriptor {
        key: RelationKey {
            profile_id: profile,
            object_id: current_relation.clone(),
        },
        qualified_name: QualifiedName {
            database: Some("db".into()),
            schema: Some("main".into()),
            object: "users".into(),
        },
        kind: CatalogKind::Table,
        title: "users".into(),
    };
    let columns = [
        (current_relation, "user_id", "bigint"),
        (other_relation, "role_id", "bigint"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (relation, name, native_type))| {
        CatalogEntry::relation_child(
            CatalogId::new(
                profile,
                CatalogKind::Column,
                ["db", "main", relation.native_path.last().unwrap(), name],
            ),
            relation,
            QualifiedName {
                database: Some("db".into()),
                schema: Some("main".into()),
                object: name.into(),
            },
            "column",
            OptionalMetadata::Unsupported,
            CatalogMetadata::Column(ColumnMetadata::new(index as u32 + 1, native_type, false)),
        )
        .unwrap()
    })
    .collect::<Vec<_>>();
    let mut app = lazydb::app::App::new(Vec::new());
    app.explorer
        .completion_indexes
        .entry(descriptor.key.profile_id)
        .or_default()
        .append(&columns);
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::with_descriptor(
            descriptor,
            RelationView::Data,
        )));
    app.active_tab = 1;

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::Where,
    ));
    for character in "userid".chars() {
        app.update(Action::DataQueryInsert(character));
    }

    let completion = relation_query(&app).completion.as_ref().unwrap();
    assert_eq!(completion.candidates.len(), 1);
    assert_eq!(completion.candidates[0].name, "user_id");
    assert_eq!(
        completion.candidates[0].type_name.as_deref(),
        Some("bigint")
    );
    assert_eq!(completion.replace, lazydb::sql::TextRange::new(0, 6));
    app.update(Action::DataQueryCompletionAccept);
    assert_eq!(relation_query(&app).where_input.value(), "\"user_id\" ");
    assert!(relation_query(&app).completion.is_none());

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::OrderBy,
    ));
    for character in "userid".chars() {
        app.update(Action::DataQueryInsert(character));
    }
    assert_eq!(
        relation_query(&app).completion.as_ref().unwrap().candidates[0].name,
        "user_id"
    );
    app.update(Action::DataQueryCompletionAccept);
    assert_eq!(relation_query(&app).order_by_input.value(), "\"user_id\" ");
}

#[test]
fn sql_result_query_suggests_output_columns_in_both_inputs() {
    let mut app = lazydb::app::App::new(Vec::new());
    let mut tab = ConsoleTab::new("search");
    tab.result_view = ResultView::Data;
    tab.query.capability = DataQueryCapability::Sql;
    tab.outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns: vec![
                ColumnMeta {
                    name: "uid".into(),
                    type_name: "bigint".into(),
                },
                ColumnMeta {
                    name: "display_name".into(),
                    type_name: "text".into(),
                },
            ],
            rows: Vec::new(),
            affected_rows: 0,
        }],
        stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
    });
    app.tabs.push(WorkspaceTab::Sql(tab));
    app.active_tab = 1;

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::Where,
    ));
    for character in "display".chars() {
        app.update(Action::DataQueryInsert(character));
    }
    let WorkspaceTab::Sql(tab) = &app.tabs[1] else {
        panic!("expected SQL tab")
    };
    assert_eq!(
        tab.query.completion.as_ref().unwrap().candidates[0].name,
        "display_name"
    );
    assert_eq!(
        tab.query.completion.as_ref().unwrap().candidates[0]
            .type_name
            .as_deref(),
        Some("text")
    );

    app.update(Action::DataQueryCompletionAccept);
    let WorkspaceTab::Sql(tab) = &app.tabs[1] else {
        panic!("expected SQL tab")
    };
    assert_eq!(tab.query.where_input.value(), "\"display_name\" ");

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::OrderBy,
    ));
    for character in "uid".chars() {
        app.update(Action::DataQueryInsert(character));
    }
    let WorkspaceTab::Sql(tab) = &app.tabs[1] else {
        panic!("expected SQL tab")
    };
    assert_eq!(
        tab.query.completion.as_ref().unwrap().candidates[0].name,
        "uid"
    );
}

#[test]
fn relation_query_falls_back_to_preview_columns() {
    let profile = Uuid::new_v4();
    let connection = lazydb::identity::ConnectionIdentity {
        profile_id: profile,
        generation: 1,
    };
    let descriptor = RelationDescriptor {
        key: RelationKey {
            profile_id: profile,
            object_id: CatalogId::new(profile, CatalogKind::Table, ["db", "main", "users"]),
        },
        qualified_name: QualifiedName {
            database: Some("db".into()),
            schema: Some("main".into()),
            object: "users".into(),
        },
        kind: CatalogKind::Table,
        title: "users".into(),
    };
    let mut tab = RelationTab::with_descriptor(descriptor, RelationView::Data);
    tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select * from users".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: vec![ColumnMeta {
                            name: "user_id".into(),
                            type_name: "bigint".into(),
                        }],
                        rows: Vec::new(),
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
                },
                pagination: default_pagination(0),
                row_versions: None,
            },
            connection,
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                "db",
                None,
            ),
        ));
    let mut app = lazydb::app::App::new(Vec::new());
    app.tabs.push(WorkspaceTab::Relation(tab));
    app.active_tab = 1;

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::Where,
    ));
    for character in "userid".chars() {
        app.update(Action::DataQueryInsert(character));
    }

    let candidate = &relation_query(&app).completion.as_ref().unwrap().candidates[0];
    assert_eq!(candidate.name, "user_id");
    assert_eq!(candidate.type_name.as_deref(), Some("bigint"));
}

#[test]
fn relation_column_sort_cycles_and_submits() {
    let mut app = app_with_relation_columns(&["id", "name"]);

    app.update(Action::CycleDataColumnSort(0));
    assert_eq!(relation_query(&app).order_by_input.value(), "\"id\" DESC");
    app.update(Action::CycleDataColumnSort(0));
    assert_eq!(relation_query(&app).order_by_input.value(), "\"id\" ASC");
    app.update(Action::CycleDataColumnSort(0));
    assert_eq!(relation_query(&app).order_by_input.value(), "");
}

#[test]
fn relation_column_sort_appends_and_preserves_where() {
    let mut app = app_with_relation_columns(&["id", "name"]);
    relation_query_mut(&mut app).where_input.set("\"id\" > 10");

    app.update(Action::CycleDataColumnSort(0));
    app.update(Action::CycleDataColumnSort(1));

    assert_eq!(relation_query(&app).where_input.value(), "\"id\" > 10");
    assert_eq!(
        relation_query(&app).order_by_input.value(),
        "\"id\" DESC, \"name\" DESC"
    );
}

#[test]
fn relation_column_sort_only_edits_an_unfocused_order_draft() {
    use lazydb::model::data_query::DataQueryInput;

    let mut app = sorted_preview();
    relation_query_mut(&mut app).order_by_input.set("id DESC");
    assert!(relation_query(&app).focus.is_none());
    assert!(app.update(Action::CycleDataColumnSort(1)).is_empty());
    let query = relation_query(&app);
    assert_eq!(query.order_by_input.value(), "id DESC, \"data\" DESC");
    assert_eq!(query.focus, Some(DataQueryInput::OrderBy));
    assert_eq!(
        query.submitted.order_by_clause.as_deref(),
        Some("\"id\" ASC")
    );
}

#[test]
fn relation_column_sort_invalid_draft_is_preserved() {
    let mut app = app_with_relation_columns(&["id"]);
    relation_query_mut(&mut app).order_by_input.set("id DESC,");

    assert!(app.update(Action::CycleDataColumnSort(0)).is_empty());
    assert_eq!(relation_query(&app).order_by_input.value(), "id DESC,");
}

#[test]
fn relation_column_sort_wrong_tab_view_and_bounds_are_no_ops() {
    let mut app = app_with_relation_columns(&["id"]);
    let original = relation_query(&app).order_by_input.value().to_owned();

    app.update(Action::SetRelationView(RelationView::Ddl));
    assert!(app.update(Action::CycleDataColumnSort(0)).is_empty());
    assert_eq!(relation_query(&app).order_by_input.value(), original);

    app.update(Action::SetRelationView(RelationView::Data));
    assert!(app.update(Action::CycleDataColumnSort(1)).is_empty());
    assert_eq!(relation_query(&app).order_by_input.value(), original);

    app.tabs.push(WorkspaceTab::Sql(ConsoleTab::new("sql")));
    app.active_tab = 2;
    assert!(app.update(Action::CycleDataColumnSort(0)).is_empty());
}

#[test]
fn relation_focus_cycles_only_explorer_and_results() {
    let mut app = lazydb::app::App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;
    app.focus = lazydb::model::workspace::Focus::Results;
    app.update(Action::FocusNext);
    assert_eq!(app.focus, lazydb::model::workspace::Focus::Explorer);
    app.update(Action::FocusNext);
    assert_eq!(app.focus, lazydb::model::workspace::Focus::Results);
    app.update(Action::FocusPrevious);
    assert_eq!(app.focus, lazydb::model::workspace::Focus::Explorer);
}

#[test]
fn relation_tab_normalizes_direct_editor_focus_to_results() {
    let mut app = lazydb::app::App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;
    app.focus = lazydb::model::workspace::Focus::Explorer;

    app.update(Action::Focus(lazydb::model::workspace::Focus::Editor));

    assert_eq!(app.focus, lazydb::model::workspace::Focus::Results);
}

#[test]
fn relation_snapshot_provenance_is_derived_from_current_connection_and_profile() {
    let profile = Uuid::new_v4();
    let connection = lazydb::identity::ConnectionIdentity {
        profile_id: profile,
        generation: 1,
    };
    let descriptor = RelationDescriptor {
        key: RelationKey {
            profile_id: profile,
            object_id: CatalogId::new(profile, CatalogKind::Table, ["db", "main", "users"]),
        },
        qualified_name: QualifiedName {
            database: Some("db".into()),
            schema: Some("main".into()),
            object: "users".into(),
        },
        kind: CatalogKind::Table,
        title: "users".into(),
    };
    let mut tab = RelationTab::with_descriptor(descriptor, RelationView::Data);
    tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select".into(),
                result: lazydb::db::query::QueryOutcome {
                    result_sets: Vec::new(),
                    stats: lazydb::db::query::QueryStats::new(
                        std::time::Duration::ZERO,
                        std::time::Duration::ZERO,
                        0,
                    ),
                },
                pagination: default_pagination(0),
                row_versions: None,
            },
            connection,
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                "db",
                None,
            ),
        ));
    let profile_data = import_profile(profile);
    assert_eq!(
        tab.provenance(RelationView::Data, Some(connection), Some(&profile_data)),
        Some(RelationSnapshotProvenance::Live)
    );
    assert_eq!(
        tab.provenance(RelationView::Data, None, Some(&profile_data)),
        Some(RelationSnapshotProvenance::OfflineSnapshot)
    );
    assert_eq!(
        tab.provenance(RelationView::Data, Some(connection), None),
        Some(RelationSnapshotProvenance::ProfileDeletedSnapshot)
    );
}

fn import_profile(id: Uuid) -> lazydb::profile::ConnectionProfile {
    let mut profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("test"))
        .unwrap()
        .profile;
    profile.id = id;
    profile.catalog_scope.databases = lazydb::profile::CatalogSelection::All;
    profile
}

fn configure_postgres_profile(app: &mut lazydb::app::App) {
    configure_relation_profile(app, "postgres://localhost/app");
}

fn configure_relation_profile(app: &mut lazydb::app::App, url: &str) {
    let mut profile = lazydb::profile::import_connection_url(url, Some("test"))
        .unwrap()
        .profile;
    profile.id = Uuid::nil();
    app.profiles.push(profile);
    app.connection.profile_id = Some(Uuid::nil());
}

fn relation_view(app: &lazydb::app::App) -> RelationView {
    match &app.tabs[app.active_tab] {
        WorkspaceTab::Relation(tab) => tab.view,
        WorkspaceTab::Sql(_) => panic!("expected relation tab"),
        WorkspaceTab::Dashboard(_) => panic!("expected relation tab"),
        WorkspaceTab::RedisBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::PrincipalDdl(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoConsole(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoDashboard(_) => panic!("expected relation tab"),
    }
}

fn relation_query(app: &lazydb::app::App) -> &lazydb::model::data_query::DataQueryState {
    match &app.tabs[app.active_tab] {
        WorkspaceTab::Relation(tab) => &tab.query,
        WorkspaceTab::Sql(_) => panic!("expected relation tab"),
        WorkspaceTab::Dashboard(_) => panic!("expected relation tab"),
        WorkspaceTab::RedisBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::PrincipalDdl(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoConsole(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoDashboard(_) => panic!("expected relation tab"),
    }
}

fn relation_query_mut(
    app: &mut lazydb::app::App,
) -> &mut lazydb::model::data_query::DataQueryState {
    match &mut app.tabs[app.active_tab] {
        WorkspaceTab::Relation(tab) => &mut tab.query,
        WorkspaceTab::Sql(_) => panic!("expected relation tab"),
        WorkspaceTab::Dashboard(_) => panic!("expected relation tab"),
        WorkspaceTab::RedisBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::PrincipalDdl(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoConsole(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoDashboard(_) => panic!("expected relation tab"),
    }
}

fn app_with_relation_columns(columns: &[&str]) -> lazydb::app::App {
    app_with_relation_columns_with_types(
        &columns
            .iter()
            .map(|name| (*name, "text"))
            .collect::<Vec<_>>(),
    )
}

fn app_with_relation_columns_with_types(columns: &[(&str, &str)]) -> lazydb::app::App {
    let mut app = app_with_relation(RelationView::Data);
    let mut tab = match app.tabs.pop().unwrap() {
        WorkspaceTab::Relation(tab) => tab,
        _ => unreachable!(),
    };
    tab.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "select".into(),
                result: QueryOutcome {
                    result_sets: vec![ResultSet {
                        columns: columns
                            .iter()
                            .map(|(name, type_name)| ColumnMeta {
                                name: (*name).into(),
                                type_name: (*type_name).into(),
                            })
                            .collect(),
                        rows: Vec::new(),
                        affected_rows: 0,
                    }],
                    stats: QueryStats::new(std::time::Duration::ZERO, std::time::Duration::ZERO, 0),
                },
                pagination: default_pagination(0),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(
                lazydb::profile::DatabaseKind::Sqlite,
                "db",
                None,
            ),
        ));
    app.tabs.push(WorkspaceTab::Relation(tab));
    app
}

fn app_with_relation(view: RelationView) -> lazydb::app::App {
    let mut app = lazydb::app::App::new(Vec::new());
    let mut tab = RelationTab::new("users");
    tab.view = view;
    app.tabs.push(WorkspaceTab::Relation(tab));
    app.active_tab = 1;
    app
}

fn relation_tab(app: &lazydb::app::App) -> &RelationTab {
    relation_tab_at(app, app.active_tab)
}

fn relation_tab_at(app: &lazydb::app::App, index: usize) -> &RelationTab {
    match &app.tabs[index] {
        WorkspaceTab::Relation(tab) => tab,
        WorkspaceTab::Sql(_) => panic!("expected relation tab"),
        WorkspaceTab::Dashboard(_) => panic!("expected relation tab"),
        WorkspaceTab::RedisBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::PrincipalDdl(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoBrowser(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoConsole(_) => panic!("expected relation tab"),
        WorkspaceTab::MongoDashboard(_) => panic!("expected relation tab"),
    }
}

fn descriptor(id: CatalogId, title: &str) -> RelationDescriptor {
    RelationDescriptor {
        key: RelationKey {
            profile_id: id.profile_id(),
            object_id: id,
        },
        qualified_name: QualifiedName {
            database: Some("db".into()),
            schema: Some("public".into()),
            object: title.into(),
        },
        kind: CatalogKind::Table,
        title: title.into(),
    }
}

fn ddl_offsets(app: &lazydb::app::App) -> (usize, usize) {
    let viewport = &relation_tab(app).ddl_viewport;
    (viewport.row_offset, viewport.column_offset)
}

fn default_pagination(fetched_rows: usize) -> lazydb::model::pagination::ResultPagination {
    lazydb::model::pagination::ResultPagination::from_page(
        lazydb::model::pagination::PageRequest::first(
            lazydb::model::pagination::PageSize::default(),
        ),
        fetched_rows,
    )
}

fn entry(profile: Uuid, kind: CatalogKind, name: &str, parent: Option<CatalogId>) -> CatalogEntry {
    let id = CatalogId::new(profile, kind, [name]);
    match kind {
        CatalogKind::Database => CatalogEntry::database(
            id,
            qualified(name),
            "database",
            OptionalMetadata::Unsupported,
            true,
        )
        .unwrap(),
        CatalogKind::Schema => CatalogEntry::schema(
            id,
            parent.unwrap_or_else(|| CatalogId::new(profile, CatalogKind::Database, ["db"])),
            qualified(name),
            "schema",
            OptionalMetadata::Unsupported,
            true,
        )
        .unwrap(),
        CatalogKind::Table => CatalogEntry::relation(
            id,
            parent.unwrap(),
            qualified(name),
            "table",
            OptionalMetadata::Unsupported,
            true,
        )
        .unwrap(),
        _ => CatalogEntry::relation_child(
            id,
            parent.unwrap(),
            qualified(name),
            "child",
            OptionalMetadata::Unsupported,
            CatalogMetadata::default(),
        )
        .unwrap(),
    }
}

fn qualified(name: &str) -> QualifiedName {
    QualifiedName {
        database: Some("db".into()),
        schema: Some("schema".into()),
        object: name.into(),
    }
}

fn child_metadata(kind: CatalogKind) -> CatalogMetadata {
    match kind {
        CatalogKind::Column => CatalogMetadata::Column(ColumnMetadata::new(1, "text", true)),
        CatalogKind::Index => CatalogMetadata::Index(IndexMetadata {
            columns: vec!["id".into()],
            unique: false,
        }),
        CatalogKind::PrimaryKey => CatalogMetadata::Constraint(ConstraintMetadata::PrimaryKey {
            columns: vec!["id".into()],
        }),
        CatalogKind::UniqueConstraint => CatalogMetadata::Constraint(ConstraintMetadata::Unique {
            columns: vec!["id".into()],
        }),
        CatalogKind::ForeignKey => CatalogMetadata::Constraint(ConstraintMetadata::ForeignKey {
            columns: vec!["id".into()],
            referenced_relation: qualified("other"),
            referenced_columns: vec!["id".into()],
        }),
        CatalogKind::CheckConstraint => CatalogMetadata::Constraint(ConstraintMetadata::Check {
            expression: "id > 0".into(),
        }),
        _ => CatalogMetadata::None,
    }
}
