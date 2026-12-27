use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use lazydb::model::profile_group::ProfileGroupOverlay;
use lazydb::{
    action::Action,
    app::App,
    cli::ConfirmationPolicy,
    db::{
        ServerInfo,
        catalog::{
            CatalogCompleteness, CatalogCount, CatalogCursor, CatalogEntry, CatalogId, CatalogKind,
            CatalogMetadata, CatalogPage, CatalogRequestKey, CatalogTarget, ColumnMetadata,
            DdlProvenance, ObjectGroup, OptionalMetadata, QualifiedName, RelationDdl,
        },
        catalog_mutation::{
            CatalogMutationAnchor, CatalogMutationExecutionMode, CatalogMutationMode,
            CatalogMutationRequest, CatalogObjectType, CatalogSelectionHint,
        },
        query::{ColumnMeta, QueryOutcome, QueryStats, ResultSet},
        value::CellValue,
    },
    identity::ConnectionIdentity,
    input::{keymap::Keymap, mouse::map_mouse},
    model::{
        catalog_editor::{
            CatalogEditorOperation, CatalogEditorPage, CatalogEditorState, CatalogMutationOption,
        },
        data_query::{
            DataQueryCandidate, DataQueryCapability, DataQueryCompletion, DataQueryInput,
        },
        execution_target::ExecutionTarget,
        explorer::{
            CatalogGroupState, ExplorerLoadState, ExplorerNodeId, ExplorerOwnerId, ProfilePlacement,
        },
        profile_manager::{
            ProfileField, ProfileInput, ProfileManagerPage, ProfileMessage, ProfileMessageLevel,
            ProfileOperation,
        },
        relation::RelationTab,
        tab::WorkspaceTab,
        tab::{CompletionPopup, ResultView},
        transaction::TransactionMode,
        workspace::{ConnectionStatus, Focus, Overlay, PaneSplit, QueryStatus},
    },
    persistence::secrets::keyring_ref,
    profile::{DatabaseKind, Environment, import_connection_url},
    sql::{CompletionCandidate, CompletionKind, CompletionScore, TextRange},
    ui::theme::Theme,
    ui::{
        self, HitTarget, PaneResizeDrag, ProfileButton, UiState,
        icons::{IconMode, IconSet},
    },
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    style::{Color, Modifier},
};

fn fixture() -> App {
    let profile = import_connection_url("sqlite::memory:", Some("orbital-lab"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.update(Action::NewConsole);
    app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation: 1,
        server: ServerInfo {
            kind: DatabaseKind::Sqlite,
            version: "3.50.0".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    app.update(Action::ReplaceEditor(
        "SELECT id, name, active\nFROM users\nWHERE active = true;".into(),
    ));
    let tab_id = app.active_console().id;
    let generation = app.active_console().generation;
    app.update(Action::QueryFinished {
        tab_id,
        generation,
        connection: app.connection.active_identity().unwrap(),
        outcome: QueryOutcome {
            result_sets: vec![ResultSet {
                columns: vec![
                    ColumnMeta {
                        name: "id".into(),
                        type_name: "INTEGER".into(),
                    },
                    ColumnMeta {
                        name: "name".into(),
                        type_name: "TEXT".into(),
                    },
                    ColumnMeta {
                        name: "active".into(),
                        type_name: "BOOLEAN".into(),
                    },
                ],
                rows: vec![vec![
                    CellValue::Integer(42),
                    CellValue::Text("Ada".into()),
                    CellValue::Boolean(true),
                ]],
                affected_rows: 0,
            }],
            stats: QueryStats::new(Duration::from_millis(24), Duration::from_millis(352), 1),
        },
    });
    app
}

#[test]
fn transaction_menu_renders_state_aware_disabled_reasons() {
    let mut app = App::new(Vec::new());
    app.update(Action::NewConsole);
    app.update(Action::OpenTransactionMenu);
    let output = render(&app, 100, 30);
    assert!(output.contains("TRANSACTION MODE"));
    assert!(output.contains("no active transaction"));

    app.update(Action::CancelTransactionMenu);
    app.active_console_mut().query_status = QueryStatus::Running;
    app.update(Action::OpenTransactionMenu);
    let output = render(&app, 100, 30);
    assert!(output.contains("query running"));
}

#[test]
fn catalog_sync_notifications_are_concise_and_terminal_safe() {
    let mut app = App::new(Vec::new());
    app.notifications.push(
        lazydb::model::notification::NotificationLevel::Info,
        "Catalog",
        "Syncing catalog after SQL change",
        std::time::Instant::now(),
    );
    app.notifications.push(
        lazydb::model::notification::NotificationLevel::Warning,
        "Catalog",
        "SQL succeeded, but catalog synchronization failed; refresh to retry\x1b[31m",
        std::time::Instant::now(),
    );

    let output = render(&app, 100, 30);
    assert!(
        output.contains("Syncing catalog after SQL change"),
        "{output}"
    );
    assert!(
        output.contains("catalog synchronization failed"),
        "{output}"
    );
    assert!(output.contains("<ESC>[31m"), "{output}");
    assert!(!output.contains("relation-children"), "{output}");
}

#[test]
fn transaction_menu_selected_row_uses_readable_selection_style() {
    let mut app = fixture();
    app.update(Action::OpenTransactionMenu);
    let (buffer, _) = render_buffer_with_icons(&app, 100, 30, IconSet::new(IconMode::Ascii));
    let x = find_ascii_cells(&buffer, 12, "Auto").expect("selected transaction mode");
    let cell = &buffer[(x, 12)];
    assert_eq!(cell.bg, Color::Rgb(26, 55, 70));
    assert!(cell.modifier.contains(Modifier::BOLD));
    assert_ne!(cell.fg, Color::Rgb(105, 126, 146));
}

#[test]
fn record_view_renders_the_selected_row_as_ordered_fields() {
    let mut app = fixture();
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);

    let output = render(&app, 100, 30);

    assert!(output.contains("RECORD VIEW"));
    assert!(output.contains("ROW 1 / 1"));
    assert!(output.contains("id"));
    assert!(output.contains("INTEGER"));
    assert!(output.contains("42"));
    assert!(output.contains("name"));
    assert!(output.contains("Ada"));
    assert!(output.contains("active"));
    assert!(output.contains("BOOLEAN"));
}

#[test]
fn dashboard_renders_all_pages_without_database_io() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    app.tabs.push(WorkspaceTab::Dashboard(
        lazydb::model::dashboard::DashboardTab::new(),
    ));
    app.active_tab = 0;
    app.focus = Focus::Results;

    assert!(render(&app, 120, 36).contains("Transactions"));
    app.update(Action::DashboardSetPage(
        lazydb::model::dashboard::DashboardPage::Processes,
    ));
    assert!(render(&app, 120, 36).contains("ProcessList"));
    app.update(Action::DashboardSetPage(
        lazydb::model::dashboard::DashboardPage::Charts,
    ));
    assert!(render(&app, 120, 36).contains("Charts will appear"));
}

#[test]
fn sql_server_dashboard_entry_is_disabled_without_opening_a_tab() {
    let profile = import_connection_url("sqlserver://db.example.test/app", Some("mssql"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.connection.profile_id = Some(profile.id);
    app.connection.server = Some(ServerInfo {
        kind: DatabaseKind::SqlServer,
        version: "16.0".into(),
        database: "app".into(),
        current_user: None,
    });
    app.active_workspace_profile = Some(profile.id);

    assert!(!app.dashboard_supported());
    assert!(app.update(Action::OpenDashboard).is_empty());
    assert!(
        !app.tabs
            .iter()
            .any(|tab| matches!(tab, WorkspaceTab::Dashboard(_)))
    );
    assert!(render(&app, 120, 36).contains("Dashboard"));
}

#[test]
fn dashboard_renders_real_chart_series_after_two_samples() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    let mut dashboard = lazydb::model::dashboard::DashboardTab::new();
    dashboard.page = lazydb::model::dashboard::DashboardPage::Charts;
    dashboard.history.push(
        lazydb::model::dashboard::RawSample::new(1_000, 1)
            .with(lazydb::model::dashboard::MetricKey::Commits, 10.0)
            .with(lazydb::model::dashboard::MetricKey::Selects, 100.0)
            .with(lazydb::model::dashboard::MetricKey::Inserts, 5.0),
    );
    dashboard.history.push(
        lazydb::model::dashboard::RawSample::new(3_000, 1)
            .with(lazydb::model::dashboard::MetricKey::Commits, 16.0)
            .with(lazydb::model::dashboard::MetricKey::Selects, 140.0)
            .with(lazydb::model::dashboard::MetricKey::Inserts, 9.0),
    );
    app.tabs.push(WorkspaceTab::Dashboard(dashboard));
    app.active_tab = 0;
    app.focus = Focus::Results;

    let output = render(&app, 140, 40);
    assert!(output.contains("3 commits/s"), "{output}");
    assert!(output.contains("select 20 activity/s"), "{output}");
    assert!(output.contains("insert 2 activity/s"), "{output}");
    assert!(output.contains("0 ─"), "{output}");
    assert!(output.contains("┬ 00:00:01"), "{output}");
    assert!(output.contains("Transactions and connections"), "{output}");
    assert!(output.contains("Statement activity"), "{output}");
}

#[test]
fn dashboard_overview_uses_remaining_space_for_history() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    let mut dashboard = lazydb::model::dashboard::DashboardTab::new();
    dashboard.history.push(
        lazydb::model::dashboard::RawSample::new(1_000, 1)
            .with(lazydb::model::dashboard::MetricKey::Commits, 10.0),
    );
    dashboard.history.push(
        lazydb::model::dashboard::RawSample::new(3_000, 1)
            .with(lazydb::model::dashboard::MetricKey::Commits, 16.0),
    );
    app.tabs.push(WorkspaceTab::Dashboard(dashboard));
    app.active_tab = 0;
    app.focus = Focus::Results;

    let output = render(&app, 140, 40);
    assert!(output.contains("Transactions"), "{output}");
    assert!(output.contains("commits/s"), "{output}");
    assert!(output.contains("Transactions and connections"), "{output}");
    assert!(output.contains("Statement activity"), "{output}");
}

#[test]
fn dashboard_overview_uses_rates_capacity_percentages_and_metric_icons() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    let mut dashboard = lazydb::model::dashboard::DashboardTab::new();
    dashboard.metadata.max_connections = Some(100);
    dashboard.history.push(
        lazydb::model::dashboard::RawSample::new(1_000, 1)
            .with(lazydb::model::dashboard::MetricKey::Commits, 10.0)
            .with(lazydb::model::dashboard::MetricKey::Rollbacks, 2.0)
            .with(lazydb::model::dashboard::MetricKey::Transactions, 12.0)
            .with(lazydb::model::dashboard::MetricKey::Connections, 40.0)
            .with(lazydb::model::dashboard::MetricKey::BlockHits, 90.0)
            .with(lazydb::model::dashboard::MetricKey::BlockReads, 10.0)
            .with(lazydb::model::dashboard::MetricKey::ServerUptime, 86_401.0),
    );
    dashboard.history.push(
        lazydb::model::dashboard::RawSample::new(3_000, 1)
            .with(lazydb::model::dashboard::MetricKey::Commits, 16.0)
            .with(lazydb::model::dashboard::MetricKey::Rollbacks, 4.0)
            .with(lazydb::model::dashboard::MetricKey::Transactions, 20.0)
            .with(lazydb::model::dashboard::MetricKey::Connections, 42.0)
            .with(lazydb::model::dashboard::MetricKey::BlockHits, 190.0)
            .with(lazydb::model::dashboard::MetricKey::BlockReads, 10.0)
            .with(lazydb::model::dashboard::MetricKey::ServerUptime, 86_403.0),
    );
    dashboard.latest = Some(dashboard.history.samples().last().unwrap().clone());
    app.tabs.push(WorkspaceTab::Dashboard(dashboard));
    app.active_tab = 0;
    app.focus = Focus::Results;

    let output = render(&app, 140, 40);
    assert!(output.contains("Transactions/s"), "{output}");
    assert!(output.contains("4"), "{output}");
    assert!(output.contains("Connections"), "{output}");
    assert!(output.contains("42/100"), "{output}");
    assert!(output.contains("Cache hit rate"), "{output}");
    assert!(output.contains("95.00%"), "{output}");
    assert!(output.contains("Uptime"), "{output}");
    assert!(output.contains("1d 00:00:03"), "{output}");
    assert!(output.contains("󰓡"), "{output}");
}

#[test]
fn readonly_regions_register_help_dashboard_and_relation_detail_targets() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::Help(lazydb::help::HelpState::new(
        lazydb::help::ShortcutContext::EditorNormal,
        lazydb::help::ShortcutCapabilities::default(),
    )));
    let (_, help_state) = render_with_state(&app, 100, 30);
    assert!(
        help_state
            .input_selection_targets
            .iter()
            .any(|(target, _)| {
                *target == lazydb::ui::text_selection::InputSelectionTarget::HelpSearch
            })
    );
    assert!(
        help_state
            .hit_regions
            .iter()
            .any(|region| { matches!(region.target, HitTarget::HelpItem(_)) })
    );

    app.overlay = None;
    app.tabs.clear();
    app.tabs.push(WorkspaceTab::Dashboard(
        lazydb::model::dashboard::DashboardTab::new(),
    ));
    app.active_tab = 0;
    let (_, dashboard_state) = render_with_state(&app, 120, 36);
    assert!(
        dashboard_state
            .hit_regions
            .iter()
            .any(|region| { matches!(region.target, HitTarget::OpenTextDetail(_)) })
    );
}

#[test]
fn footer_does_not_publish_connection_summary_targets() {
    let app = fixture();
    let (_, state) = render_with_state(&app, 120, 36);
    let footer = state
        .hit_regions
        .iter()
        .filter(|region| region.area.y == 35)
        .collect::<Vec<_>>();
    assert!(
        footer
            .iter()
            .all(|region| { !matches!(region.target, HitTarget::OpenTextDetail(_)) })
    );
    assert!(!state.hit_regions.iter().any(|region| {
        matches!(&region.target, HitTarget::OpenTextDetail(request) if request.title == "Connection database")
    }));
}

#[test]
#[allow(dead_code)]
fn catalog_editor_overlay_renders_picker_shell_and_context() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState::new(
        lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        0,
        [
            lazydb::db::catalog::CatalogKind::Table,
            lazydb::db::catalog::CatalogKind::View,
            lazydb::db::catalog::CatalogKind::MaterializedView,
            lazydb::db::catalog::CatalogKind::Sequence,
        ]
        .into_iter()
        .map(
            |kind| lazydb::model::catalog_editor::CatalogMutationOption {
                object_type: lazydb::db::catalog_mutation::CatalogObjectType::Catalog(kind),
                label: lazydb::db::catalog_mutation::CatalogObjectType::Catalog(kind)
                    .display_label()
                    .into(),
            },
        )
        .collect(),
    ));
    app.overlay = Some(Overlay::CatalogEditor);

    let output = render_with_icons(&app, 100, 30, IconSet::new(IconMode::Ascii)).0;

    assert!(output.contains("NEW CATALOG OBJECT"), "{output}");
    assert!(output.contains("TARGET"), "{output}");
    assert!(output.contains("TB Table"), "{output}");
    assert!(output.contains("VW View"), "{output}");
    assert!(output.contains("MV Materialized View"), "{output}");
    assert!(output.contains("SQ Sequence"), "{output}");
    assert!(output.contains("Table"), "{output}");
    assert!(output.contains("View"), "{output}");
    assert!(output.contains("Materialized View"), "{output}");
    assert!(output.contains("Sequence"), "{output}");
}

#[test]
fn catalog_preview_keeps_sql_and_footer_visible_around_sanitized_failure() {
    let connection = ConnectionIdentity {
        profile_id: uuid::Uuid::nil(),
        generation: 1,
    };
    let anchor = CatalogMutationAnchor::Catalog(CatalogId::new(
        uuid::Uuid::nil(),
        CatalogKind::Database,
        ["app\nsecret"],
    ));
    let request = CatalogMutationRequest::new(
        connection,
        9,
        0,
        CatalogMutationMode::Create,
        anchor.clone(),
        CatalogObjectType::Catalog(CatalogKind::Schema),
    )
    .unwrap();
    let plan = lazydb::db::catalog_mutation::CatalogMutationPlan::new(
        request,
        CatalogObjectType::Catalog(CatalogKind::Schema),
        CatalogMutationExecutionMode::Transactional,
        lazydb::db::catalog_mutation::CatalogMutationTarget::database_target(ExecutionTarget {
            profile_id: connection.profile_id,
            database: "app".into(),
            schema: Some("public".into()),
        })
        .unwrap(),
        vec![CatalogTarget::Databases],
        CatalogSelectionHint::Parent(CatalogTarget::Databases),
        None,
        Vec::new(),
        vec!["CREATE SCHEMA events".into()],
    )
    .unwrap();
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor,
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Schema)),
        page: CatalogEditorPage::SqlPreview,
        operation: None,
        catalog_epoch: 0,
        options: vec![CatalogMutationOption {
            object_type: CatalogObjectType::Catalog(CatalogKind::Schema),
            label: "Schema".into(),
        }],
        selected_option: 0,
        draft: None,
        baseline: None,
        plan: Some(plan),
        error: Some("database denied\nsecret".into()),
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let output = render(&app, 100, 20);
    assert!(output.contains("CREATE SCHEMA events"), "{output}");
    assert!(output.contains("SQL PREVIEW"), "{output}");
    assert!(output.contains("target: appsecret"), "{output}");
    assert!(!output.contains("target: app\nsecret"), "{output}");
    assert!(!output.contains("Applying changes..."), "{output}");
    assert!(output.contains("database denied"), "{output}");
    assert!(output.contains("secret"), "{output}");
    assert!(output.contains("Enter apply"), "{output}");
    assert!(output.contains("Esc return to form"), "{output}");
}

#[test]
fn explorer_add_overlay_renders_all_connection_actions() {
    let profile = import_connection_url(":memory:", Some("local"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.focus = Focus::Explorer;
    app.explorer.normalized.selected = Some(ExplorerNodeId::Profile(profile_id));
    app.update(Action::OpenExplorerAdd);

    let output = render(&app, 80, 24);
    assert!(output.contains("ADD TO CONNECTION"), "{output}");
    assert!(output.contains("local"), "{output}");
    assert!(output.contains("Connection"), "{output}");
    assert!(output.contains("Connection Group"), "{output}");
    assert!(output.contains("Database"), "{output}");
    assert!(output.contains("User"), "{output}");
    assert!(output.contains("Role"), "{output}");
    assert!(output.contains("j/k"), "{output}");
    assert!(output.contains("Enter"), "{output}");
    assert!(output.contains("Esc"), "{output}");
    assert!(output.contains("Connect this connection first"), "{output}");
}

#[test]
fn explorer_add_overlay_uses_ascii_icons() {
    let profile = import_connection_url(":memory:", Some("local"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.focus = Focus::Explorer;
    app.explorer.normalized.selected = Some(ExplorerNodeId::Profile(profile_id));
    app.update(Action::OpenExplorerAdd);
    let mut state = UiState::new();
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            ui::render_with_state_using_icons(
                frame,
                &app,
                &mut state,
                IconSet::new(IconMode::Ascii),
            )
        })
        .unwrap();
    let output = terminal.backend().to_string();
    assert!(output.contains("CN"), "{output}");
    assert!(output.contains("GR"), "{output}");
    assert!(output.contains("DB"), "{output}");
    assert!(output.contains("US"), "{output}");
    assert!(output.contains("RL"), "{output}");
}

#[test]
fn empty_explorer_add_overlay_shows_unbound_target_and_disabled_catalog_actions() {
    let mut app = App::new(Vec::new());
    app.focus = Focus::Explorer;
    app.explorer.normalized.selected = Some(ExplorerNodeId::EmptyProfiles);
    app.update(Action::OpenExplorerAdd);

    let output = render(&app, 80, 24);
    assert!(output.contains("ADD TO CONNECTION"), "{output}");
    assert!(output.contains("No connection selected"), "{output}");
    assert!(output.contains("Create a connection first"), "{output}");
}

#[test]
fn catalog_editor_busy_renders_real_cancel_control() {
    let profile = import_connection_url("postgresql://localhost/db", Some("busy"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile]);
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState::new(
        lazydb::db::catalog_mutation::CatalogMutationMode::Edit,
        lazydb::db::catalog_mutation::CatalogMutationAnchor::Catalog(CatalogId::new(
            uuid::Uuid::nil(),
            CatalogKind::Schema,
            ["db", "public"],
        )),
        0,
        vec![],
    ));
    app.catalog_editor.as_mut().unwrap().begin_loading(1);
    app.overlay = Some(Overlay::CatalogEditor);
    let output = render(&app, 100, 30);
    assert!(output.contains("Please wait..."), "{output}");
    assert!(output.contains("Esc cancel"), "{output}");
    app.update(Action::CatalogEditorCancel);
    assert!(app.catalog_editor.is_none());
    assert!(app.overlay.is_none());

    let mut app = App::new(vec![]);
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState::new(
        lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        0,
        vec![],
    ));
    app.catalog_editor.as_mut().unwrap().operation =
        Some(CatalogEditorOperation::Applying { request_id: 1 });
    app.catalog_editor.as_mut().unwrap().page = CatalogEditorPage::Loading;
    app.overlay = Some(Overlay::CatalogEditor);
    let output = render(&app, 100, 30);
    assert!(output.contains("schema mutation is running"), "{output}");
    assert!(output.contains("Esc wait for completion"), "{output}");
}

#[test]
fn role_editor_renders_secret_as_status_only() {
    let mut draft = lazydb::model::catalog_editor::RoleDraft::new(true);
    draft.name = "alice".into();
    draft.set_password("render-secret");
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::LoginRole),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Role(draft)),
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
    });
    app.overlay = Some(Overlay::CatalogEditor);
    let output = render(&app, 100, 30);
    assert!(output.contains("Password"));
    assert!(output.contains("Set"));
    assert!(!output.contains("render-secret"));
}

#[test]
fn catalog_profile_form_footer_matches_text_toggle_and_action_focus() {
    let mut editor = lazydb::model::catalog_editor::CatalogEditorState::new(
        lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        0,
        vec![],
    );
    assert!(
        editor.select_object_type(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Database
        ))
    );
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(editor);
    app.overlay = Some(Overlay::CatalogEditor);

    let output = render(&app, 100, 30);
    assert!(output.contains("Type edit"), "{output}");
    assert!(output.contains("Enter preview"), "{output}");

    let output = render(&app, 100, 30);
    assert!(!output.contains("Read only"), "{output}");

    app.update(Action::CatalogEditorFocusFormField(
        lazydb::model::catalog_editor::CatalogFormFocus::AllowConnections,
    ));
    let output = render(&app, 100, 30);
    assert!(output.contains("Space toggle"), "{output}");
    assert!(output.contains("Enter preview"), "{output}");

    app.update(Action::CatalogEditorFocusFormField(
        lazydb::model::catalog_editor::CatalogFormFocus::Review,
    ));
    let output = render(&app, 100, 30);
    assert!(output.contains("Enter activate"), "{output}");
}

#[test]
fn table_editor_renders_general_and_columns_sections() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Edit,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Table,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(
            lazydb::model::catalog_editor::TableDraft {
                database_kind: lazydb::profile::DatabaseKind::Postgres,
                name: "events".into(),
                schema: "public".into(),
                owner: "postgres".into(),
                comment: "".into(),
                columns: vec![lazydb::model::catalog_editor::ColumnDraft::new_added()],
                selected_column: 0,
                focus: lazydb::model::catalog_editor::TableEditorFocus::Columns,
                column_editor: None,
                constraint_editor: None,
                indexes: vec![],
                constraints: vec![],
                clickhouse_engine: Default::default(),
                clickhouse_order_by: Default::default(),
                clickhouse_partition_by: Default::default(),
                clickhouse_ttl: Default::default(),
                clickhouse_native_ddl: None,
                clickhouse_baseline_fingerprint: None,
                clickhouse_baseline_comment: None,
                clickhouse_baseline_columns: None,
                table_constraints: vec![],
            },
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);
    let output = render(&app, 100, 30);
    assert!(output.contains("GENERAL"), "{output}");
    assert!(output.contains("COLUMNS"), "{output}");
    assert!(!output.contains("COLUMN DETAILS"), "{output}");
    assert!(output.contains("Review SQL"), "{output}");
    assert!(!output.contains("Indexes"), "{output}");
    assert!(!output.contains("Constraints"), "{output}");

    let compact_output = render(&app, 56, 16);
    assert!(
        !compact_output.contains("COLUMN DETAILS"),
        "{compact_output}"
    );
}

#[test]
fn table_constraint_add_actions_are_supported_only_for_new_sqlite_and_duckdb_tables() {
    let supported = table_constraint_ui_app(
        lazydb::profile::DatabaseKind::Sqlite,
        CatalogMutationMode::Create,
        0,
        None,
    );
    let (output, state) = render_with_state(&supported, 80, 20);
    for target in [
        HitTarget::CatalogEditorAddTableConstraintPrimaryKey,
        HitTarget::CatalogEditorAddTableConstraintUnique,
        HitTarget::CatalogEditorAddTableConstraintCheck,
        HitTarget::CatalogEditorAddTableConstraintForeignKey,
    ] {
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| region.target == target),
            "missing {target:?}: {output}"
        );
    }

    for (kind, mode) in [
        (
            lazydb::profile::DatabaseKind::Postgres,
            CatalogMutationMode::Create,
        ),
        (
            lazydb::profile::DatabaseKind::Sqlite,
            CatalogMutationMode::Edit,
        ),
        (
            lazydb::profile::DatabaseKind::DuckDb,
            CatalogMutationMode::Edit,
        ),
    ] {
        let app = table_constraint_ui_app(kind, mode, 0, None);
        let (output, state) = render_with_state(&app, 80, 20);
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| region.target == HitTarget::CatalogEditorAddTableColumn),
            "{kind:?}/{mode:?}: {output}"
        );
        for target in [
            HitTarget::CatalogEditorAddTableConstraintPrimaryKey,
            HitTarget::CatalogEditorAddTableConstraintUnique,
            HitTarget::CatalogEditorAddTableConstraintCheck,
            HitTarget::CatalogEditorAddTableConstraintForeignKey,
        ] {
            assert!(
                !state
                    .hit_regions
                    .iter()
                    .any(|region| region.target == target),
                "{kind:?}/{mode:?} advertised {target:?}: {output}"
            );
        }
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| region.target == HitTarget::CatalogEditorReview)
        );
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| region.target == HitTarget::CatalogEditorCancel)
        );
    }
}

#[test]
fn table_constraint_details_modals_expose_all_fields_and_controls_at_80x20() {
    use lazydb::db::catalog_mutation::ConstraintDefinitionKind;

    for (kind, title, fields) in [
        (
            ConstraintDefinitionKind::PrimaryKey {
                columns: Vec::new(),
            },
            "CONSTRAINT DETAILS // PRIMARY KEY",
            2,
        ),
        (
            ConstraintDefinitionKind::Unique {
                columns: Vec::new(),
            },
            "CONSTRAINT DETAILS // UNIQUE",
            2,
        ),
        (
            ConstraintDefinitionKind::Check {
                expression: String::new(),
                no_inherit: false,
            },
            "CONSTRAINT DETAILS // CHECK",
            2,
        ),
        (
            ConstraintDefinitionKind::ForeignKey {
                columns: Vec::new(),
                referenced_schema: String::new(),
                referenced_relation: String::new(),
                referenced_columns: Vec::new(),
                match_type: "SIMPLE".into(),
                on_update: "NO ACTION".into(),
                on_delete: "NO ACTION".into(),
            },
            "CONSTRAINT DETAILS // FOREIGN KEY",
            7,
        ),
    ] {
        let app = table_constraint_ui_app(
            lazydb::profile::DatabaseKind::Sqlite,
            CatalogMutationMode::Create,
            0,
            Some(kind),
        );
        let (output, state) = render_with_state(&app, 80, 20);
        assert!(output.contains(title), "{title}: {output}");
        assert!(output.contains("[ Confirm ]"), "{title}: {output}");
        assert!(output.contains("[ Cancel ]"), "{title}: {output}");
        for field in 0..fields {
            assert!(
                state
                    .hit_regions
                    .iter()
                    .any(|region| region.target
                        == HitTarget::CatalogEditorConstraintDetailsField(field)),
                "{title} missing field {field}: {output}"
            );
        }
        for target in [
            HitTarget::CatalogEditorConstraintDetailsConfirm,
            HitTarget::CatalogEditorConstraintDetailsCancel,
        ] {
            assert!(
                state
                    .hit_regions
                    .iter()
                    .any(|region| region.target == target),
                "{title} missing {target:?}: {output}"
            );
        }
    }
}

#[test]
fn table_constraint_strip_scrolls_to_the_selected_chip() {
    let mut app = table_constraint_ui_app(
        lazydb::profile::DatabaseKind::Sqlite,
        CatalogMutationMode::Create,
        6,
        None,
    );
    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Action(
            lazydb::model::catalog_editor::TableActionField::Constraint(5),
        );
    }
    let (output, state) = render_with_state(&app, 80, 20);
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorEditTableConstraint(5)),
        "{output}"
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorRemoveTableConstraint(5)),
        "{output}"
    );
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorEditTableConstraint(0)),
        "{output}"
    );
}

#[test]
fn table_constraint_summary_and_window_actions_fit_at_56x16() {
    let app = table_constraint_ui_app(
        lazydb::profile::DatabaseKind::Sqlite,
        CatalogMutationMode::Create,
        2,
        None,
    );
    let (output, state) = render_with_state(&app, 56, 16);
    assert!(output.contains("pending changes"), "{output}");
    assert!(output.contains("[ Review SQL ]"), "{output}");
    assert!(output.contains("[ Cancel ]"), "{output}");
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorReview),
        "{output}"
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorCancel),
        "{output}"
    );
}

#[test]
fn clickhouse_edit_keeps_the_native_baseline_and_change_summary() {
    let definition = lazydb::db::catalog_mutation::ClickHouseTableDefinition {
        database: "analytics".into(),
        name: "events".into(),
        engine: "MergeTree".into(),
        columns: vec![lazydb::db::catalog_mutation::ClickHouseColumnDefinition {
            name: "id".into(),
            ordinal_position: 1,
            native_type: "UInt64".into(),
            default_kind: String::new(),
            default_expression: String::new(),
            comment: OptionalMetadata::Supported(None),
        }],
        canonical_ddl: "CREATE TABLE analytics.events (id UInt64) ENGINE = MergeTree ORDER BY id"
            .into(),
        baseline_fingerprint: "sha256:test".into(),
        comment: OptionalMetadata::Supported(None),
    };
    let mut draft =
        lazydb::model::catalog_editor::TableDraft::from_clickhouse_definition(&definition);
    draft.name = "events_v2".into();
    let mut app = table_constraint_ui_app(
        lazydb::profile::DatabaseKind::ClickHouse,
        CatalogMutationMode::Edit,
        0,
        None,
    );
    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(table)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        *table = draft;
    }
    app.catalog_editor.as_mut().unwrap().baseline =
        Some(lazydb::db::catalog_mutation::CatalogObjectDefinition::ClickHouseTable(definition));

    let (output, _) = render_with_state(&app, 100, 30);
    assert!(output.contains("Native baseline:"), "{output}");
    assert!(output.contains("1 pending changes"), "{output}");
}

fn table_constraint_ui_app(
    database_kind: lazydb::profile::DatabaseKind,
    mode: CatalogMutationMode,
    accepted: usize,
    open: Option<lazydb::db::catalog_mutation::ConstraintDefinitionKind>,
) -> App {
    use lazydb::db::catalog_mutation::ConstraintDefinitionKind;

    let mut draft =
        lazydb::model::catalog_editor::TableDraft::new_for_database("main", database_kind);
    draft.name = "items".into();
    draft.columns[0].name = "id".into();
    draft.columns[0].native_type = "INTEGER".into();
    for index in 0..accepted {
        let kind = match index % 4 {
            0 => ConstraintDefinitionKind::PrimaryKey {
                columns: Vec::new(),
            },
            1 => ConstraintDefinitionKind::Unique {
                columns: Vec::new(),
            },
            2 => ConstraintDefinitionKind::Check {
                expression: String::new(),
                no_inherit: false,
            },
            _ => ConstraintDefinitionKind::ForeignKey {
                columns: Vec::new(),
                referenced_schema: String::new(),
                referenced_relation: String::new(),
                referenced_columns: Vec::new(),
                match_type: "SIMPLE".into(),
                on_update: "NO ACTION".into(),
                on_delete: "NO ACTION".into(),
            },
        };
        draft
            .table_constraints
            .push(lazydb::model::catalog_editor::ConstraintDraft::new(
                kind, "main", "items",
            ));
    }
    if let Some(kind) = open {
        assert!(draft.begin_new_table_constraint(kind).is_ok());
    }
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: Some(database_kind),
        mode,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);
    app
}

#[test]
fn table_editor_highlights_modified_column_cells_without_highlighting_the_row() {
    let definition = lazydb::db::catalog_mutation::TableDefinition {
        database: "app".into(),
        schema: "public".into(),
        name: "events".into(),
        owner: "postgres".into(),
        comment: OptionalMetadata::Supported(None),
        columns: vec![
            lazydb::db::catalog_mutation::ColumnDefinition {
                name: "id".into(),
                ordinal_position: 1,
                native_type: "integer".into(),
                nullable: false,
                default_expression: OptionalMetadata::Supported(None),
                identity: OptionalMetadata::Supported(Some(false)),
                generated_expression: OptionalMetadata::Supported(None),
                collation: OptionalMetadata::Supported(None),
                comment: OptionalMetadata::Supported(None),
            },
            lazydb::db::catalog_mutation::ColumnDefinition {
                name: "name".into(),
                ordinal_position: 2,
                native_type: "text".into(),
                nullable: true,
                default_expression: OptionalMetadata::Supported(None),
                identity: OptionalMetadata::Supported(Some(false)),
                generated_expression: OptionalMetadata::Supported(None),
                collation: OptionalMetadata::Supported(None),
                comment: OptionalMetadata::Supported(Some("display name".into())),
            },
        ],
        indexes: vec![],
        constraints: vec![],
        structured_constraints: vec![],
        baseline_fingerprint: "baseline".into(),
    };
    let mut draft = lazydb::model::catalog_editor::TableDraft::from_definition(&definition);
    draft.columns[1].name = "renamed".into();
    draft.columns[1].comment = "changed comment".into();
    draft.selected_column = 0;
    draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;

    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: Some(DatabaseKind::Postgres),
        mode: CatalogMutationMode::Edit,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: Some(lazydb::db::catalog_mutation::CatalogObjectDefinition::Table(definition)),
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (buffer, state) = render_buffer_with_icons(&app, 100, 30, IconSet::default());
    let row = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorTableColumn(1))
        .expect("modified column row");
    let name_x = find_ascii_cells(&buffer, row.area.y, "renamed").expect("renamed cell");
    let comment_x = find_ascii_cells(&buffer, row.area.y, "changed comment").expect("comment cell");
    assert_eq!(
        buffer[(name_x, row.area.y)].bg,
        Theme::deep_space().row_updated
    );
    assert_eq!(
        buffer[(comment_x + 1, row.area.y)].bg,
        Theme::deep_space().row_updated
    );
    let unchanged_row = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorTableColumn(0))
        .expect("unchanged column row");
    let id_x = find_ascii_cells(&buffer, unchanged_row.area.y, "id").expect("unchanged id cell");
    assert_ne!(
        buffer[(id_x, unchanged_row.area.y)].bg,
        Theme::deep_space().row_updated
    );
}

#[test]
fn table_editor_baseline_hit_regions_stay_inside_the_rendered_window() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(
            lazydb::model::catalog_editor::TableDraft::new("public"),
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    for (width, height) in [(56, 16), (80, 24), (100, 30)] {
        let (buffer, state) = render_buffer_with_icons(&app, width, height, IconSet::default());
        let window = buffer.area;
        assert!(state.hit_regions.iter().all(|region| {
            region.area.x >= window.x
                && region.area.y >= window.y
                && region.area.right() <= window.right()
                && region.area.bottom() <= window.bottom()
        }));
    }
}

#[test]
fn table_editor_baseline_column_rows_are_disjoint_and_selectable() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.columns = (0..4)
        .map(|index| {
            let mut column = lazydb::model::catalog_editor::ColumnDraft::new_added();
            column.name = format!("column_{index}").into();
            column
        })
        .collect();
    draft.selected_column = 2;
    draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (buffer, state) = render_buffer_with_icons(&app, 100, 30, IconSet::default());
    let rows = state
        .hit_regions
        .iter()
        .filter_map(|region| match region.target {
            HitTarget::CatalogEditorTableColumn(_) => Some(region.area),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 4);
    assert!(rows.windows(2).all(|pair| pair[0].bottom() <= pair[1].y));
    assert!(rows.iter().all(|row| {
        row.x >= buffer.area.x
            && row.y >= buffer.area.y
            && row.right() <= buffer.area.right()
            && row.bottom() <= buffer.area.bottom()
    }));
}

#[test]
fn table_editor_discard_confirmation_renders_both_choices_and_hit_regions() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditorDiscardConfirm {
        focus: lazydb::model::workspace::CatalogEditorDiscardFocus::KeepEditing,
    });

    let (buffer, state) = render_buffer_with_icons(&app, 80, 24, IconSet::default());
    let mut output = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            output.push_str(buffer[(x, y)].symbol());
        }
        output.push('\n');
    }
    assert!(output.contains("Discard unsaved table changes?"));
    assert!(output.contains("DISCARD TABLE CHANGES"));
    assert!(output.contains("Your draft changes will be lost."));
    assert!(output.contains("The database will remain unchanged."));
    assert!(output.contains("[ > Keep Editing ]"));
    assert!(output.contains("Keep Editing"));
    assert!(output.contains("Discard Changes"));
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| { region.target == HitTarget::CatalogEditorDiscardKeepEditing })
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| { region.target == HitTarget::CatalogEditorDiscardChanges })
    );
    let keep = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorDiscardKeepEditing)
        .expect("keep editing hit region");
    let discard = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorDiscardChanges)
        .expect("discard changes hit region");
    assert_eq!(keep.area.y, discard.area.y);
    assert!(keep.area.right() < discard.area.x);
}

#[test]
fn table_editor_discard_confirmation_switches_to_vertical_actions_when_narrow() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditorDiscardConfirm {
        focus: lazydb::model::workspace::CatalogEditorDiscardFocus::KeepEditing,
    });

    let (buffer, state) = render_buffer_with_icons(&app, 56, 16, IconSet::default());
    let mut output = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            output.push_str(buffer[(x, y)].symbol());
        }
    }
    assert!(output.contains("Keep Editing"));
    assert!(output.contains("Discard Changes"));
    let keep = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorDiscardKeepEditing)
        .expect("keep editing hit region");
    let discard = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorDiscardChanges)
        .expect("discard changes hit region");
    assert!(discard.area.y > keep.area.y);
}

#[test]
fn table_editor_discard_confirmation_is_safe_at_tiny_sizes() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditorDiscardConfirm {
        focus: lazydb::model::workspace::CatalogEditorDiscardFocus::KeepEditing,
    });

    for (width, height) in [(20, 6), (10, 4), (1, 1), (0, 0)] {
        let _ = render_buffer_with_icons(&app, width, height, IconSet::default());
    }
}

#[test]
fn table_editor_discard_buttons_map_to_actions_and_ignore_the_gap() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditorDiscardConfirm {
        focus: lazydb::model::workspace::CatalogEditorDiscardFocus::KeepEditing,
    });
    let (_, state) = render_buffer_with_icons(&app, 80, 24, IconSet::default());
    let keep = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorDiscardKeepEditing)
        .expect("keep editing hit region");
    let discard = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorDiscardChanges)
        .expect("discard changes hit region");
    let click = |column: u16, row: u16| {
        map_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &state,
            &app,
        )
    };
    assert_eq!(
        click(keep.area.x, keep.area.y),
        Some(Action::CatalogEditorDiscardKeepEditing)
    );
    assert_eq!(
        click(discard.area.x, discard.area.y),
        Some(Action::CatalogEditorDiscardChanges)
    );
    assert_eq!(
        click(keep.area.right(), keep.area.y),
        None,
        "the gap after the first button must not activate it"
    );
}

#[test]
fn table_editor_marks_removed_columns_and_exposes_restore_action() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.columns[0].name = "id".into();
    draft.columns[0].state = lazydb::model::catalog_editor::DraftRowState::Removed {
        id: CatalogId::new(uuid::Uuid::nil(), CatalogKind::Column, ["id"]),
    };
    draft.columns.push({
        let mut column = lazydb::model::catalog_editor::ColumnDraft::new_added();
        column.name = "name".into();
        column
    });
    draft.selected_column = 0;
    draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (buffer, state) = render_buffer_with_icons(&app, 100, 30, IconSet::default());
    let mut output = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            output.push_str(buffer[(x, y)].symbol());
        }
    }
    assert!(output.contains("REMOVED"), "{output}");
    assert!(output.contains("↶"), "{output}");
    let removed_row = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorTableColumn(0))
        .expect("removed column hit region");
    let added_row = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::CatalogEditorTableColumn(1))
        .expect("added column hit region");
    assert_eq!(
        buffer[(removed_row.area.x + 4, removed_row.area.y)].bg,
        Theme::deep_space().row_deleted_background
    );
    assert_eq!(
        buffer[(added_row.area.x + 4, added_row.area.y)].bg,
        Theme::deep_space().row_inserted
    );
    assert!(state.hit_regions.iter().any(|region| {
        matches!(
            region.target,
            HitTarget::CatalogEditorRestoreTableColumnRow(_)
        )
    }));
}

#[test]
fn table_editor_column_list_has_headers_and_bounds_wide_values() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.name = "events".into();
    draft.columns[0].name = "用户活动记录名称非常长".into();
    draft.columns[0].native_type = "character varying(4096) with custom metadata".into();
    draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (buffer, _) = render_buffer_with_icons(&app, 100, 30, IconSet::default());
    let mut output = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            output.push_str(buffer[(x, y)].symbol());
        }
    }
    assert!(output.contains("NAME"), "{output}");
    assert!(output.contains("TYPE"), "{output}");
    assert!(output.contains("NULLABLE"), "{output}");
    assert!(output.contains("…"), "{output}");
}

#[test]
fn table_editor_focus_drives_sections_details_actions_and_context_hints() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Table,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(
            lazydb::model::catalog_editor::TableDraft {
                database_kind: lazydb::profile::DatabaseKind::Postgres,
                name: "events".into(),
                schema: "public".into(),
                owner: "postgres".into(),
                comment: "audit".into(),
                columns: vec![lazydb::model::catalog_editor::ColumnDraft::new_added()],
                selected_column: 0,
                focus: lazydb::model::catalog_editor::TableEditorFocus::General(
                    lazydb::model::catalog_editor::TableGeneralField::Name,
                ),
                column_editor: None,
                constraint_editor: None,
                indexes: vec![],
                constraints: vec![],
                clickhouse_engine: Default::default(),
                clickhouse_order_by: Default::default(),
                clickhouse_partition_by: Default::default(),
                clickhouse_ttl: Default::default(),
                clickhouse_native_ddl: None,
                clickhouse_baseline_fingerprint: None,
                clickhouse_baseline_comment: None,
                clickhouse_baseline_columns: None,
                table_constraints: vec![],
            },
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (general, general_state) = render_with_state(&app, 100, 30);
    assert!(general.contains("GENERAL"), "{general}");
    assert!(general.contains("COLUMNS"), "{general}");
    assert!(general.contains("events"), "{general}");
    assert!(general.contains("[ Review SQL ]"), "{general}");
    assert!(
        general.contains("Tab/Shift-Tab/Up/Down move focus"),
        "{general}"
    );
    assert!(general_state.hit_regions.iter().any(|region| {
        region.target
            == HitTarget::CatalogEditorTableField(
                lazydb::model::catalog_editor::TableEditorFocus::General(
                    lazydb::model::catalog_editor::TableGeneralField::Name,
                ),
            )
    }));

    let (compact, compact_state) = render_with_state(&app, 56, 16);
    assert!(compact.contains("events"), "{compact}");
    assert!(compact.contains("[ Review SQL ]"), "{compact}");
    assert!(compact_state.hit_regions.iter().any(|region| {
        region.target
            == HitTarget::CatalogEditorTableField(
                lazydb::model::catalog_editor::TableEditorFocus::General(
                    lazydb::model::catalog_editor::TableGeneralField::Name,
                ),
            )
    }));

    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.columns[0].comment = "primary key note".into();
        draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;
    }
    let (columns, _) = render_with_state(&app, 100, 30);
    assert!(columns.contains("COMMENT"), "{columns}");
    assert!(columns.contains("primary key note"), "{columns}");
    assert!(columns.contains("j/k · Up/Down move row"), "{columns}");
    assert!(columns.contains("... (+"), "{columns}");

    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.begin_edit_selected_column();
        draft.focus = lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
            lazydb::model::catalog_editor::TableColumnField::Nullable,
        );
    }
    let (details, _) = render_with_state(&app, 100, 30);
    assert!(details.contains("COLUMN DETAILS"), "{details}");
    assert!(details.contains("Nullable"), "{details}");
    assert!(details.contains("Enter confirm"), "{details}");

    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.focus = lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
            lazydb::model::catalog_editor::TableColumnField::Name,
        );
    }
    let text_details = render(&app, 100, 30);
    assert!(text_details.contains("COLUMN DETAILS"), "{text_details}");
    assert!(
        text_details.contains("Tab/Shift-Tab/Up/Down move field"),
        "{text_details}"
    );
    assert!(text_details.contains("Enter confirm"), "{text_details}");

    for field in [
        lazydb::model::catalog_editor::TableColumnField::Default,
        lazydb::model::catalog_editor::TableColumnField::Comment,
    ] {
        if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = app
            .catalog_editor
            .as_mut()
            .and_then(|editor| editor.draft.as_mut())
        {
            draft.focus = lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(field);
        }
        let output = render(&app, 100, 30);
        assert!(output.contains("COLUMN DETAILS"), "{output}");
        assert!(output.contains("Enter confirm"), "{output}");
    }

    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.cancel_column_details();
        draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Action(
            lazydb::model::catalog_editor::TableActionField::Review,
        );
    }
    let (actions, _) = render_with_state(&app, 100, 30);
    assert!(actions.contains("Review SQL"), "{actions}");
    assert!(actions.contains("Enter activate"), "{actions}");
}

#[test]
fn compact_table_editor_hides_inline_details_and_keeps_actions_reachable() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Group {
            schema: CatalogId::new(uuid::Uuid::nil(), CatalogKind::Schema, ["app", "public"]),
            group: ObjectGroup::Tables,
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Table,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(
            lazydb::model::catalog_editor::TableDraft::new("public"),
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (_, state) = render_with_state(&app, 56, 16);
    let output = render(&app, 56, 16);
    assert!(output.contains("app / public / Tables"), "{output}");
    assert!(output.contains("Esc"), "{output}");
    let action_rows: Vec<_> = state
        .hit_regions
        .iter()
        .filter(|region| {
            matches!(
                region.target,
                HitTarget::CatalogEditorAddTableColumn
                    | HitTarget::CatalogEditorRemoveTableColumn
                    | HitTarget::CatalogEditorReview
                    | HitTarget::CatalogEditorCancel
            )
        })
        .map(|region| region.area.y)
        .collect();
    assert!(!action_rows.is_empty());
    assert!(action_rows.iter().all(|row| *row < 16));
    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::CatalogEditorTableField(
            lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(_)
        )
    )));
}

#[test]
fn very_small_table_editor_keeps_selected_column_reachable() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.columns[0].name = "selected_column".into();
    draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Table,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (output, state) = render_with_state(&app, 56, 16);

    assert!(output.contains("selected_col"), "{output}");
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| { region.target == HitTarget::CatalogEditorTableColumn(0) })
    );
}

#[test]
fn table_column_details_modal_renders_all_fields_and_controls_at_compact_size() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.begin_edit_selected_column();
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Table,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (output, state) = render_with_state(&app, 56, 16);
    assert!(output.contains("COLUMN DETAILS"), "{output}");
    for label in ["Name", "Type", "Default", "Comment", "Nullable", "Identity"] {
        assert!(output.contains(label), "missing {label}: {output}");
    }
    assert!(output.contains("[ Confirm ]"), "{output}");
    assert!(output.contains("[ Cancel ]"), "{output}");
    for field in [
        lazydb::model::catalog_editor::TableColumnField::Name,
        lazydb::model::catalog_editor::TableColumnField::Type,
        lazydb::model::catalog_editor::TableColumnField::Default,
        lazydb::model::catalog_editor::TableColumnField::Comment,
        lazydb::model::catalog_editor::TableColumnField::Nullable,
        lazydb::model::catalog_editor::TableColumnField::Identity,
    ] {
        assert!(state.hit_regions.iter().any(|region| {
            region.target
                == HitTarget::CatalogEditorTableField(
                    lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(field),
                )
        }));
    }
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorColumnDetailsConfirm)
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorColumnDetailsCancel)
    );
}

#[test]
fn table_column_details_modal_keeps_validation_error_above_controls() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.begin_edit_selected_column();
    draft.column_editor.as_mut().unwrap().error = Some("column type is required".into());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (buffer, _) = render_buffer_with_icons(&app, 80, 24, IconSet::default());
    let mut rows = Vec::new();
    for y in 0..buffer.area.height {
        let line = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>();
        if line.contains("column type is required") || line.contains("Confirm") {
            rows.push((y, line));
        }
    }
    assert_eq!(rows.len(), 2);
    assert!(rows[0].0 < rows[1].0);
}

#[test]
fn table_editor_scrolls_selected_column_into_the_rendered_window() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.columns = (0..8)
        .map(|index| {
            let mut column = lazydb::model::catalog_editor::ColumnDraft::new_added();
            column.name = format!("column_{index}").into();
            column
        })
        .collect();
    draft.selected_column = 7;
    draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Table,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (output, state) = render_with_state(&app, 100, 30);
    assert!(output.contains("column_7"), "{output}");
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorTableColumn(0))
    );
}

#[test]
fn table_editor_hides_details_for_last_column_at_list_capacity() {
    let mut app = App::new(Vec::new());
    let mut draft = lazydb::model::catalog_editor::TableDraft::new("public");
    draft.columns = (0..18)
        .map(|index| {
            let mut column = lazydb::model::catalog_editor::ColumnDraft::new_added();
            column.name = format!("column_{index}").into();
            column
        })
        .collect();
    draft.selected_column = draft.columns.len() - 1;
    draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Columns;
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Table)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)),
    });
    app.overlay = Some(Overlay::CatalogEditor);

    let (output, state) = render_with_state(&app, 100, 36);

    assert!(output.contains("column_17"), "{output}");
    assert!(!output.contains("COLUMN DETAILS"), "{output}");
    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::CatalogEditorTableField(
            lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(_)
        )
    )));
}

#[test]
fn constraint_editor_renders_typed_fields() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::CheckConstraint,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Constraint(
            lazydb::model::catalog_editor::ConstraintDraft::new(
                lazydb::db::catalog_mutation::ConstraintDefinitionKind::Check {
                    expression: "price > 0".into(),
                    no_inherit: false,
                },
                "public",
                "items",
            ),
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);
    let output = render(&app, 100, 30);
    assert!(output.contains("Expression: price > 0"), "{output}");
    assert!(output.contains("Check"), "{output}");
}

#[test]
fn view_editor_renders_query_and_output_columns() {
    let mut app = view_editor_fixture();
    app.overlay = Some(Overlay::CatalogEditor);
    let (output, state) = render_with_state(&app, 100, 30);
    for label in [
        "GENERAL",
        "DEFINITION",
        "OPTIONS",
        "Name",
        "Schema",
        "Owner",
        "Comment",
        "Output columns",
        "Query",
        "Security barrier",
        "Security invoker",
        "Check option",
    ] {
        assert!(output.contains(label), "missing {label}: {output}");
    }
    assert!(output.contains("Query"), "{output}");
    assert!(output.contains("SELECT id FROM items"), "{output}");
    assert!(output.contains("Output columns"), "{output}");
    assert!(output.contains("On"), "{output}");
    assert!(output.contains("Off"), "{output}");
    assert!(output.contains("Cascaded"), "{output}");
    assert!(output.contains("[ Review SQL ]"), "{output}");
    assert!(output.contains("[ Cancel ]"), "{output}");
    for field in [
        lazydb::model::catalog_editor::CatalogFormFocus::Name,
        lazydb::model::catalog_editor::CatalogFormFocus::Schema,
        lazydb::model::catalog_editor::CatalogFormFocus::Owner,
        lazydb::model::catalog_editor::CatalogFormFocus::Comment,
        lazydb::model::catalog_editor::CatalogFormFocus::OutputColumns,
        lazydb::model::catalog_editor::CatalogFormFocus::Query,
        lazydb::model::catalog_editor::CatalogFormFocus::SecurityBarrier,
        lazydb::model::catalog_editor::CatalogFormFocus::SecurityInvoker,
        lazydb::model::catalog_editor::CatalogFormFocus::CheckOption,
    ] {
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| { region.target == HitTarget::CatalogEditorFormField(field) }),
            "missing target for {field:?}"
        );
    }

    let compact = render(&app, 56, 16);
    assert!(compact.contains("GENERAL"), "{compact}");
    assert!(compact.contains("DEFINITION"), "{compact}");
    assert!(compact.contains("Query"), "{compact}");
    assert!(compact.contains("OPTIONS"), "{compact}");
    assert!(compact.contains("[ SQL ]"), "{compact}");
    assert!(compact.contains("[ Cancel ]"), "{compact}");

    if let Some(lazydb::model::catalog_editor::CatalogDraft::View(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.security_barrier = lazydb::db::catalog_mutation::ViewOption::available(None);
        draft.security_invoker =
            lazydb::db::catalog_mutation::ViewOption::unavailable("not tested");
        draft.check_option =
            lazydb::db::catalog_mutation::ViewOption::available(Some("LOCAL".into()));
    }
    let states = render(&app, 100, 30);
    assert!(states.contains("Default"), "{states}");
    assert!(states.contains("Local"), "{states}");
    assert!(states.contains("DISABLED"), "{states}");
}

#[test]
fn compact_view_editor_keeps_focused_output_columns_visible() {
    let mut app = view_editor_fixture();
    if let Some(lazydb::model::catalog_editor::CatalogDraft::View(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.focus = lazydb::model::catalog_editor::CatalogFormFocus::OutputColumns;
    }

    let output = render(&app, 56, 16);
    assert!(output.contains("Output columns"), "{output}");
    assert!(output.contains("id"), "{output}");
    assert!(output.contains("[ SQL ]"), "{output}");
    assert!(output.contains("[ Cancel ]"), "{output}");
}

#[test]
fn compact_view_editor_keeps_focused_security_invoker_visible() {
    let mut app = view_editor_fixture();
    if let Some(lazydb::model::catalog_editor::CatalogDraft::View(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.focus = lazydb::model::catalog_editor::CatalogFormFocus::SecurityInvoker;
    }

    let output = render(&app, 56, 16);
    assert!(output.contains("Security invoker"), "{output}");
    assert!(output.contains("On"), "{output}");
    assert!(output.contains("[ SQL ]"), "{output}");
    assert!(output.contains("[ Cancel ]"), "{output}");
}

#[test]
fn catalog_form_footer_hints_follow_focus_kind_without_moving_actions() {
    let mut app = view_editor_fixture();
    for (focus, hint) in [
        (
            lazydb::model::catalog_editor::CatalogFormFocus::Name,
            "Type edit",
        ),
        (
            lazydb::model::catalog_editor::CatalogFormFocus::SecurityBarrier,
            "Left/Right change",
        ),
        (
            lazydb::model::catalog_editor::CatalogFormFocus::Review,
            "Enter activate",
        ),
    ] {
        if let Some(lazydb::model::catalog_editor::CatalogDraft::View(draft)) = app
            .catalog_editor
            .as_mut()
            .and_then(|editor| editor.draft.as_mut())
        {
            draft.focus = focus;
        }
        let (output, state) = render_with_state(&app, 100, 30);
        assert!(output.contains(hint), "{output}");
        let action_rows: Vec<_> = state
            .hit_regions
            .iter()
            .filter(|region| {
                matches!(
                    region.target,
                    HitTarget::CatalogEditorReview | HitTarget::CatalogEditorCancel
                )
            })
            .map(|region| region.area.y)
            .collect();
        assert_eq!(action_rows.len(), 2, "{output}");
        assert!(
            action_rows.windows(2).all(|rows| rows[0] == rows[1]),
            "{output}"
        );
    }
}

#[test]
fn materialized_view_footer_does_not_advertise_space_globally() {
    let mut app = view_editor_fixture();
    app.catalog_editor.as_mut().unwrap().object_type =
        Some(CatalogObjectType::Catalog(CatalogKind::MaterializedView));
    app.catalog_editor.as_mut().unwrap().draft = Some(
        lazydb::model::catalog_editor::CatalogDraft::MaterializedView(
            lazydb::model::catalog_editor::MaterializedViewDraft {
                name: "mv".into(),
                schema: "public".into(),
                owner: "postgres".into(),
                comment: "".into(),
                query: "SELECT 1".into(),
                tablespace: "fast".into(),
                with_data: true,
                focus: lazydb::model::catalog_editor::CatalogFormFocus::Tablespace,
                query_editable: true,
                clickhouse_native: None,
            },
        ),
    );
    let output = render(&app, 100, 30);
    assert!(!output.contains("Space toggle data"), "{output}");
    assert!(output.contains("Type edit"), "{output}");
}

#[test]
fn redesigned_object_forms_have_no_debug_output_at_any_supported_size() {
    for (name, app) in [
        ("view", view_editor_fixture()),
        ("materialized view", materialized_view_fixture()),
        ("sequence", sequence_editor_fixture()),
    ] {
        for (width, height) in [(120, 36), (100, 30), (80, 24), (56, 16)] {
            let output = render(&app, width, height);
            for forbidden in [
                "ViewOption {",
                "availability:",
                "value:",
                "Unset",
                "NoLimit",
                "Value(\"",
            ] {
                assert!(
                    !output.contains(forbidden),
                    "{name} at {width}x{height} leaked {forbidden}: {output}"
                );
            }
        }
    }
}

#[test]
fn redesigned_object_forms_keep_active_field_actions_and_footer_in_render_matrix() {
    let cases = [
        (
            "view",
            view_editor_fixture(),
            [
                lazydb::model::catalog_editor::CatalogFormFocus::Name,
                lazydb::model::catalog_editor::CatalogFormFocus::Query,
                lazydb::model::catalog_editor::CatalogFormFocus::CheckOption,
            ],
        ),
        (
            "materialized view",
            materialized_view_fixture(),
            [
                lazydb::model::catalog_editor::CatalogFormFocus::Name,
                lazydb::model::catalog_editor::CatalogFormFocus::Query,
                lazydb::model::catalog_editor::CatalogFormFocus::WithData,
            ],
        ),
        (
            "sequence",
            sequence_editor_fixture(),
            [
                lazydb::model::catalog_editor::CatalogFormFocus::Name,
                lazydb::model::catalog_editor::CatalogFormFocus::MinValue,
                lazydb::model::catalog_editor::CatalogFormFocus::OwnedBy,
            ],
        ),
    ];

    for (name, mut app, focuses) in cases {
        for (width, height) in [(120, 36), (100, 30), (80, 24), (56, 16)] {
            for focus in focuses {
                set_catalog_form_focus(&mut app, focus);
                let (output, state) = render_with_state(&app, width, height);
                assert!(
                    state.hit_regions.iter().any(|region| {
                        region.target == HitTarget::CatalogEditorFormField(focus)
                    }),
                    "{name} at {width}x{height} lost active field {focus:?}: {output}"
                );
                assert!(
                    state
                        .hit_regions
                        .iter()
                        .any(|region| region.target == HitTarget::CatalogEditorReview),
                    "{name} at {width}x{height} lost Review: {output}"
                );
                assert!(
                    state
                        .hit_regions
                        .iter()
                        .any(|region| region.target == HitTarget::CatalogEditorCancel),
                    "{name} at {width}x{height} lost Cancel: {output}"
                );
                assert!(output.contains("Tab next field"), "{name}: {output}");
            }
        }
    }
}

fn materialized_view_fixture() -> App {
    let mut app = view_editor_fixture();
    app.catalog_editor.as_mut().unwrap().object_type =
        Some(CatalogObjectType::Catalog(CatalogKind::MaterializedView));
    app.catalog_editor.as_mut().unwrap().draft = Some(
        lazydb::model::catalog_editor::CatalogDraft::MaterializedView(
            lazydb::model::catalog_editor::MaterializedViewDraft {
                name: "mv".into(),
                schema: "public".into(),
                owner: "postgres".into(),
                comment: "note".into(),
                query: "SELECT id FROM items".into(),
                tablespace: "fast".into(),
                with_data: true,
                focus: lazydb::model::catalog_editor::CatalogFormFocus::Name,
                query_editable: true,
                clickhouse_native: None,
            },
        ),
    );
    app
}

fn sequence_editor_fixture() -> App {
    let mut app = view_editor_fixture();
    app.catalog_editor.as_mut().unwrap().object_type =
        Some(CatalogObjectType::Catalog(CatalogKind::Sequence));
    app.catalog_editor.as_mut().unwrap().draft =
        Some(lazydb::model::catalog_editor::CatalogDraft::Sequence(
            lazydb::model::catalog_editor::SequenceDraft {
                name: "orders".into(),
                schema: "public".into(),
                owner: "postgres".into(),
                comment: "ids".into(),
                data_type: "bigint".into(),
                increment: "1".into(),
                min_value: lazydb::model::catalog_editor::SequenceBound::Unset.into(),
                max_value: lazydb::model::catalog_editor::SequenceBound::Unset.into(),
                start_value: "1".into(),
                restart_value: "".into(),
                cache: "1".into(),
                cycle: false,
                owned_by: "NONE".into(),
                focus: lazydb::model::catalog_editor::CatalogFormFocus::Name,
            },
        ));
    app
}

fn set_catalog_form_focus(app: &mut App, focus: lazydb::model::catalog_editor::CatalogFormFocus) {
    match app.catalog_editor.as_mut().unwrap().draft.as_mut().unwrap() {
        lazydb::model::catalog_editor::CatalogDraft::View(draft) => draft.focus = focus,
        lazydb::model::catalog_editor::CatalogDraft::MaterializedView(draft) => draft.focus = focus,
        lazydb::model::catalog_editor::CatalogDraft::Sequence(draft) => draft.focus = focus,
        _ => panic!("unexpected catalog form fixture"),
    }
}

fn view_editor_fixture() -> App {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::View,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::View(
            lazydb::model::catalog_editor::ViewDraft {
                name: "v".into(),
                schema: "public".into(),
                owner: "postgres".into(),
                comment: "note".into(),
                query: "SELECT id FROM items".into(),
                output_columns: "id".into(),
                security_barrier: lazydb::db::catalog_mutation::ViewOption::available(Some(false)),
                security_invoker: lazydb::db::catalog_mutation::ViewOption::available(Some(true)),
                check_option: lazydb::db::catalog_mutation::ViewOption::available(Some(
                    "CASCADED".into(),
                )),
                focus: lazydb::model::catalog_editor::CatalogFormFocus::Name,
                clickhouse_native: None,
            },
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);
    app
}

#[test]
fn index_editor_renders_typed_fields() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Create,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::Index,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Index(
            lazydb::model::catalog_editor::IndexDraft {
                name: "idx".into(),
                schema: "public".into(),
                relation: "events".into(),
                unique: true,
                access_method: "btree".into(),
                columns: vec![lazydb::model::catalog_editor::IndexColumnDraft {
                    expression: "name".into(),
                    descending: false,
                    nulls_first: false,
                    is_expression: false,
                }],
                include_columns: "id".into(),
                predicate: "active".into(),
                tablespace: "fast".into(),
            },
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);
    let output = render(&app, 100, 30);
    assert!(output.contains("INCLUDE: id"));
    assert!(output.contains("Predicate: active"));
}

#[test]
fn materialized_view_editor_renders_data_state_and_read_only_query() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: lazydb::db::catalog_mutation::CatalogMutationMode::Edit,
        anchor: lazydb::db::catalog_mutation::CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(lazydb::db::catalog_mutation::CatalogObjectType::Catalog(
            CatalogKind::MaterializedView,
        )),
        page: lazydb::model::catalog_editor::CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(
            lazydb::model::catalog_editor::CatalogDraft::MaterializedView(
                lazydb::model::catalog_editor::MaterializedViewDraft {
                    name: "mv".into(),
                    schema: "public".into(),
                    owner: "postgres".into(),
                    comment: "note".into(),
                    query: "SELECT id FROM items".into(),
                    tablespace: "fast".into(),
                    with_data: false,
                    focus: lazydb::model::catalog_editor::CatalogFormFocus::Name,
                    query_editable: false,
                    clickhouse_native: None,
                },
            ),
        ),
    });
    app.overlay = Some(Overlay::CatalogEditor);
    let output = render(&app, 100, 30);
    for label in [
        "GENERAL",
        "DEFINITION",
        "STORAGE",
        "Name",
        "Schema",
        "Owner",
        "Comment",
        "Query",
        "Tablespace",
        "With data",
    ] {
        assert!(output.contains(label), "missing {label}: {output}");
    }
    assert!(output.contains("WITH NO DATA"), "{output}");
    assert!(output.contains("READ ONLY"), "{output}");
    assert!(output.contains("[ Review SQL ]"), "{output}");
    assert!(output.contains("[ Cancel ]"), "{output}");
    let (_, state) = render_with_state(&app, 100, 30);
    for field in [
        lazydb::model::catalog_editor::CatalogFormFocus::Name,
        lazydb::model::catalog_editor::CatalogFormFocus::Schema,
        lazydb::model::catalog_editor::CatalogFormFocus::Owner,
        lazydb::model::catalog_editor::CatalogFormFocus::Comment,
        lazydb::model::catalog_editor::CatalogFormFocus::Tablespace,
    ] {
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| { region.target == HitTarget::CatalogEditorFormField(field) }),
            "missing target for {field:?}"
        );
    }
    if let Some(lazydb::model::catalog_editor::CatalogDraft::MaterializedView(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.focus = lazydb::model::catalog_editor::CatalogFormFocus::Query;
    }
    let compact = render(&app, 56, 16);
    assert!(compact.contains("Query"), "{compact}");
    assert!(compact.contains("[ SQL ]"), "{compact}");
    assert!(compact.contains("[ Cancel ]"), "{compact}");
}

#[test]
fn sequence_editor_renders_sections_bounds_and_all_fields() {
    let mut app = App::new(Vec::new());
    app.catalog_editor = Some(lazydb::model::catalog_editor::CatalogEditorState {
        database_kind: None,
        mode: CatalogMutationMode::Create,
        anchor: CatalogMutationAnchor::Profile {
            profile_id: uuid::Uuid::nil(),
        },
        object_type: Some(CatalogObjectType::Catalog(CatalogKind::Sequence)),
        page: CatalogEditorPage::Form,
        operation: None,
        catalog_epoch: 0,
        options: vec![],
        selected_option: 0,
        baseline: None,
        plan: None,
        error: None,
        owner_picker: Default::default(),
        preview_scroll: 0,
        outcome_unknown: false,
        draft: Some(lazydb::model::catalog_editor::CatalogDraft::Sequence(
            lazydb::model::catalog_editor::SequenceDraft {
                name: "orders".into(),
                schema: "public".into(),
                owner: "postgres".into(),
                comment: "ids".into(),
                data_type: "bigint".into(),
                increment: "1".into(),
                min_value: lazydb::model::catalog_editor::SequenceBoundDraft {
                    kind: lazydb::model::catalog_editor::SequenceBoundKind::Custom,
                    value: "10".into(),
                },
                max_value: lazydb::model::catalog_editor::SequenceBoundDraft {
                    kind: lazydb::model::catalog_editor::SequenceBoundKind::Default,
                    value: "".into(),
                },
                start_value: "10".into(),
                restart_value: "".into(),
                cache: "1".into(),
                cycle: true,
                owned_by: "public.orders.id".into(),
                focus: lazydb::model::catalog_editor::CatalogFormFocus::MinValue,
            },
        )),
    });
    app.overlay = Some(Overlay::CatalogEditor);
    let (output, state) = render_with_state(&app, 100, 30);
    for label in [
        "GENERAL",
        "VALUES",
        "OWNERSHIP",
        "Name",
        "Schema",
        "Owner",
        "Comment",
        "Data type",
        "Increment",
        "Minimum",
        "Maximum",
        "Start",
        "Restart",
        "Cache",
        "Cycle",
        "Owned by",
        "Default",
        "Custom",
        "10",
    ] {
        assert!(output.contains(label), "missing {label}: {output}");
    }
    assert!(state.input_selection_targets.iter().any(|(target, _)| {
        matches!(
            target,
            lazydb::ui::text_selection::InputSelectionTarget::Catalog(
                lazydb::action::CatalogEditorCursorTarget::FormField(
                    lazydb::model::catalog_editor::CatalogFormFocus::MinValue
                )
            )
        )
    }));
    assert!(output.contains("[x] On"), "{output}");
    if let Some(lazydb::model::catalog_editor::CatalogDraft::Sequence(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.min_value.kind = lazydb::model::catalog_editor::SequenceBoundKind::NoLimit;
        draft.max_value.kind = lazydb::model::catalog_editor::SequenceBoundKind::NoLimit;
    }
    let bounds = render(&app, 100, 30);
    assert!(bounds.contains("No min value"), "{bounds}");
    assert!(bounds.contains("No max value"), "{bounds}");
    for field in [
        lazydb::model::catalog_editor::CatalogFormFocus::Name,
        lazydb::model::catalog_editor::CatalogFormFocus::Schema,
        lazydb::model::catalog_editor::CatalogFormFocus::Owner,
        lazydb::model::catalog_editor::CatalogFormFocus::Comment,
        lazydb::model::catalog_editor::CatalogFormFocus::DataType,
        lazydb::model::catalog_editor::CatalogFormFocus::Increment,
        lazydb::model::catalog_editor::CatalogFormFocus::MinValue,
        lazydb::model::catalog_editor::CatalogFormFocus::MaxValue,
        lazydb::model::catalog_editor::CatalogFormFocus::StartValue,
        lazydb::model::catalog_editor::CatalogFormFocus::RestartValue,
        lazydb::model::catalog_editor::CatalogFormFocus::Cache,
        lazydb::model::catalog_editor::CatalogFormFocus::Cycle,
        lazydb::model::catalog_editor::CatalogFormFocus::OwnedBy,
    ] {
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| { region.target == HitTarget::CatalogEditorFormField(field) }),
            "missing target for {field:?}"
        );
    }
    let compact = render(&app, 56, 16);
    assert!(compact.contains("Minimum"), "{compact}");
    assert!(compact.contains("[ SQL ]"), "{compact}");
    assert!(compact.contains("[ Cancel ]"), "{compact}");
}

#[test]
fn overflowing_workspace_tabs_keep_the_active_tab_visible() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    for name in ["alpha-tab", "bravo-tab", "charlie-tab", "delta-active"] {
        app.tabs
            .push(WorkspaceTab::Sql(lazydb::model::tab::ConsoleTab::new(name)));
    }
    app.active_tab = 3;

    let (output, state) = render_with_icons(&app, 56, 20, IconSet::new(IconMode::Unicode));

    assert!(output.contains("delta-active"), "{output}");
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Tab(app.active_tab))
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::TabScrollLeft(_)))
    );
}

#[test]
fn console_tabs_render_profile_suffix_without_mutating_persisted_name() {
    let profile = import_connection_url("sqlite::memory:", Some("warehouse"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.connection.profile_id = Some(profile.id);
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.update(Action::NewConsole);
    let target = ExecutionTarget::from_profile(&profile);
    let console = app.active_console_mut();
    console.name = "analysis".into();
    console.execution_target = Some(target);

    let output = render(&app, 120, 20);

    assert!(output.contains("analysis @warehouse"), "{output}");
    assert_eq!(app.active_console().name, "analysis");
}

#[test]
fn console_tab_hitbox_matches_the_rendered_truncated_unicode_label() {
    let profile = import_connection_url("sqlite::memory:", Some("warehouse"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.connection.profile_id = Some(profile.id);
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.update(Action::NewConsole);
    app.active_console_mut().name = "分析与结果".into();
    app.active_console_mut().execution_target = Some(ExecutionTarget::from_profile(&profile));

    let _ = render_buffer_with_icons(&app, 42, 20, IconSet::new(IconMode::Ascii));
}

#[test]
fn console_manager_renders_profile_and_connection_state_and_searches_all_target_parts() {
    let profile = import_connection_url("sqlite::memory:", Some("warehouse"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.connection.profile_id = Some(profile.id);
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.update(Action::NewConsole);
    let id = app.active_console().id;
    app.active_console_mut().name = "analysis".into();
    app.active_console_mut().execution_target = Some(ExecutionTarget {
        profile_id: profile.id,
        database: "analytics_db".into(),
        schema: Some("reporting".into()),
    });
    let target = app.active_console().execution_target.clone();
    let console_id = app.active_console().id;
    app.sql_editors
        .iter_mut()
        .find(|record| record.id == console_id)
        .map(|record| {
            record.name = "analysis".into();
            record.execution_target = target;
        })
        .unwrap();
    app.update(Action::OpenSqlEditorList);

    let output = render(&app, 120, 30);

    assert!(output.contains("analytics_db"), "{output}");
    assert!(output.contains("●"), "{output}");
    assert!(!output.contains("OPEN"), "{output}");
    assert!(!output.contains("已连接"), "{output}");
    assert!(!output.contains("未连接"), "{output}");
    assert!(output.contains("warehouse"), "{output}");
    assert!(!output.contains("default"), "{output}");
    assert!(app.sql_editors.iter().any(|record| record.id == id));

    app.update(Action::SqlEditorListSearchStart);
    for character in "reporting".chars() {
        app.update(Action::SqlEditorListInputInsert(character));
    }
    let output = render(&app, 120, 30);
    assert!(output.contains("analysis"), "{output}");
}

#[test]
fn console_manager_uses_ascii_open_markers_without_connection_status_text() {
    let app = console_manager_fixture();
    let output = render_with_icons(&app, 100, 30, IconSet::new(IconMode::Ascii)).0;

    assert!(output.contains('*'), "{output}");
    assert!(output.contains('o'), "{output}");
    assert!(!output.contains('●'), "{output}");
    assert!(!output.contains('○'), "{output}");
    assert!(!output.contains("已连接"), "{output}");
    assert!(!output.contains("未连接"), "{output}");
}

#[test]
fn narrow_console_manager_keeps_names_distinct_for_duplicate_long_targets() {
    let mut app = console_manager_fixture();
    for (index, record) in app.sql_editors.iter_mut().take(2).enumerate() {
        let mut profile = import_connection_url(
            "postgres://localhost/billing_archive_migrations_2025_west",
            Some("shared_reporting_warehouse_production"),
        )
        .unwrap()
        .profile;
        profile.id = uuid::Uuid::from_u128(index as u128 + 1);
        record.execution_target = Some(ExecutionTarget::from_profile(&profile));
        app.profiles.push(profile);
    }
    let text = render_with_icons(&app, 56, 20, IconSet::new(IconMode::Ascii)).0;
    for (record, label) in [("charlie", "#00000000-1"), ("Beta", "#00000000-2")] {
        assert!(
            text.lines().any(|row| {
                row.contains(record)
                    && row.contains(label)
                    && row.contains("…")
                    && row.contains("west")
            }),
            "{text}"
        );
    }
}

#[test]
fn console_manager_marks_invalid_bound_target_without_changing_open_marker() {
    let mut app = console_manager_fixture();
    let profile = import_connection_url("sqlite::memory:", Some("warehouse"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    app.profiles.push(profile);
    let record = app
        .sql_editors
        .iter_mut()
        .find(|record| record.open)
        .unwrap();
    record.execution_target = Some(ExecutionTarget {
        profile_id,
        database: "other".into(),
        schema: None,
    });
    let output = render(&app, 100, 30);

    assert!(
        output.contains("失 效") || output.contains("Invalid target"),
        "{output}"
    );
    assert!(output.contains("●"), "{output}");
}

#[test]
fn workspace_tab_arrows_are_hidden_when_all_tabs_fit() {
    let mut app = App::new(Vec::new());
    app.update(Action::CloseActiveTab);
    app.tabs
        .push(WorkspaceTab::Sql(lazydb::model::tab::ConsoleTab::new(
            "alpha",
        )));
    app.tabs
        .push(WorkspaceTab::Sql(lazydb::model::tab::ConsoleTab::new(
            "bravo",
        )));

    let (_output, state) = render_with_icons(&app, 120, 20, IconSet::new(IconMode::Ascii));

    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::TabScrollLeft(_) | HitTarget::TabScrollRight(_)
    )));
}

#[test]
fn workspace_tab_viewport_follows_tab_changes_and_wraparound() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    for name in ["alpha-tab", "bravo-tab", "charlie-tab", "delta-active"] {
        app.tabs
            .push(WorkspaceTab::Sql(lazydb::model::tab::ConsoleTab::new(name)));
    }
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(56, 20)).unwrap();

    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    app.update(Action::PreviousTab);
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    assert_eq!(app.active_tab, 3);
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Tab(app.active_tab))
    );
    app.update(Action::NextTab);
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    assert_eq!(app.active_tab, 0);
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Tab(app.active_tab))
    );
}

#[test]
fn workspace_tab_viewport_recalculates_after_resize() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    for name in ["alpha-tab", "bravo-tab", "charlie-tab", "delta-active"] {
        app.tabs
            .push(WorkspaceTab::Sql(lazydb::model::tab::ConsoleTab::new(name)));
    }
    app.active_tab = 3;
    let mut state = UiState::new();
    let mut narrow = Terminal::new(TestBackend::new(56, 20)).unwrap();
    narrow
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Tab(app.active_tab))
    );

    let mut wide = Terminal::new(TestBackend::new(200, 20)).unwrap();
    wide.draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Tab(app.active_tab))
    );
    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::TabScrollLeft(_) | HitTarget::TabScrollRight(_)
    )));
}

#[test]
fn pane_maximize_hides_other_pane_hit_targets_and_restores_them() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    let mut terminal = Terminal::new(TestBackend::new(160, 40)).unwrap();
    let mut state = UiState::new();

    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Explorer))
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Editor))
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Results))
    );

    app.update(Action::TogglePaneMaximized);
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Explorer))
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Editor))
    );
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Results))
    );

    app.update(Action::TogglePaneMaximized);
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Explorer))
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Results))
    );
}

#[test]
fn dashboard_maximize_hides_explorer_when_results_are_focused() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    app.tabs.push(WorkspaceTab::Dashboard(
        lazydb::model::dashboard::DashboardTab::new(),
    ));
    app.active_tab = 0;
    app.focus = Focus::Results;

    let (_, normal) = render_with_state(&app, 160, 40);
    assert!(
        normal
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Explorer))
    );

    app.update(Action::TogglePaneMaximized);
    let (_, maximized) = render_with_state(&app, 160, 40);
    assert!(
        !maximized
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Explorer))
    );
    assert!(
        maximized
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Results))
    );
}

#[test]
fn offline_profiles_render_as_collapsed_even_when_expansion_is_pending() {
    let profile = import_connection_url(":memory:", Some("offline-profile"))
        .unwrap()
        .profile;
    let app = App::new(vec![profile]);
    let output = render(&app, 120, 36);

    assert!(output.contains("offline-profile"), "{output}");
    assert!(!output.contains("▾"), "{output}");
    assert!(output.contains("▸"), "{output}");
}

#[test]
fn record_view_highlight_follows_the_selected_field() {
    let mut app = fixture();
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);

    let selected = record_view_field_background(&app, "id");
    let unselected = record_view_field_background(&app, "name");
    assert_ne!(selected, unselected);

    app.update(Action::RecordViewViewportChanged {
        tab_id: app.active_console().id,
        visible_fields: 18,
    });
    app.update(Action::RecordViewMoveFields(1));

    assert_eq!(record_view_field_background(&app, "id"), unselected);
    assert_eq!(record_view_field_background(&app, "name"), selected);
}

#[test]
fn record_view_navigation_changes_record_and_closes_without_database_io() {
    let mut app = fixture();
    let tab_id = app.active_console().id;
    let generation = app.active_console().generation;
    let connection = app.connection.active_identity().unwrap();
    app.update(Action::QueryFinished {
        tab_id,
        generation,
        connection,
        outcome: QueryOutcome {
            result_sets: vec![ResultSet {
                columns: vec![ColumnMeta {
                    name: "id".into(),
                    type_name: "INTEGER".into(),
                }],
                rows: vec![vec![CellValue::Integer(1)], vec![CellValue::Integer(2)]],
                affected_rows: 0,
            }],
            stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 2),
        },
    });
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);
    app.update(Action::RecordViewMoveRow(1));

    assert!(matches!(app.overlay, Some(Overlay::RecordView(_))));
    assert_eq!(app.active_console().grid.selected_row, 1);
    assert!(render(&app, 100, 30).contains("ROW 2 / 2"));
    assert!(app.update(Action::CloseRecordView).is_empty());
    assert!(app.overlay.is_none());
}

#[test]
fn batch_results_switch_without_rerunning_and_keep_copy_and_record_view_in_sync() {
    use lazydb::action::Command;
    let mut app = fixture();
    let tab_id = app.active_console().id;
    let connection = app.connection.active_identity().unwrap();
    app.update(Action::ReplaceEditor(
        "UPDATE t SET id = 5; SELECT id FROM t; SELECT name FROM t; SELECT id FROM t WHERE FALSE;"
            .into(),
    ));
    app.update(Action::RunAllSql);
    app.update(Action::ToggleExecutionConfirmationFocus);
    let commands = app.update(Action::ConfirmExecution);
    assert!(matches!(commands.as_slice(), [Command::RunQuery { .. }]));
    let generation = app.active_console().generation;
    let set = |name: &str, values: &[&str]| ResultSet {
        columns: vec![ColumnMeta {
            name: name.into(),
            type_name: "TEXT".into(),
        }],
        rows: values
            .iter()
            .map(|v| vec![CellValue::Text((*v).into())])
            .collect(),
        affected_rows: 0,
    };
    app.update(Action::QueryFinished {
        tab_id,
        generation,
        connection,
        outcome: QueryOutcome {
            result_sets: vec![
                ResultSet {
                    affected_rows: 3,
                    ..ResultSet::default()
                },
                set("id", &["5"]),
                set("name", &["Grace Hopper", "Ada"]),
                set("id", &[]),
            ],
            stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 3),
        },
    });
    app.focus = Focus::Results;
    let mut keys = Keymap::default();
    let key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
    let (text, state) = render_with_state(&app, 140, 36);
    assert!(text.contains("Set 2/4  ·  1 row"), "{text}");
    assert!(text.contains("N Prev set  n Next set"), "{text}");
    assert!(!state.hit_regions.iter().any(|hit| matches!(
        hit.target,
        HitTarget::GridColumnSort(_) | HitTarget::ResultPageSize | HitTarget::DataQueryInput(_)
    )));
    assert!(app.active_console().result_edit.is_none());
    assert!(
        app.update(Action::SetResultPageSize(
            lazydb::model::pagination::PageSize::Ten
        ))
        .is_empty()
    );
    assert_eq!(keys.map(key('P'), &app), None);
    assert_eq!(keys.map(key('n'), &app), Some(Action::MoveResultSet(1)));
    let next = state
        .hit_regions
        .iter()
        .find(|hit| hit.target == HitTarget::MoveResultSet(1))
        .unwrap()
        .area;
    let clicked = map_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: next.x,
            row: next.y,
            modifiers: KeyModifiers::NONE,
        },
        &state,
        &app,
    );
    assert_eq!(clicked, Some(Action::MoveResultSet(1)));
    assert!(app.update(clicked.unwrap()).is_empty());
    assert!(matches!(app.update(Action::CopyGridCell).as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == "Grace Hopper"));
    app.update(Action::OpenRecordView);
    assert!(render(&app, 140, 36).contains("Grace Hopper"));
    app.update(Action::CloseRecordView);
    app.update(Action::GridSelect { row: 1, column: 0 });
    assert!(app.update(Action::MoveResultSet(1)).is_empty());
    assert_eq!(app.active_console().grid.selected_row, 0);
    assert!(render(&app, 140, 36).contains("Set 4/4  ·  0 rows"));
    assert!(app.update(Action::CopyGridCell).is_empty());
    assert!(app.update(Action::MoveResultSet(1)).is_empty());
    assert!(render(&app, 140, 36).contains("Set 1/4  ·  3 affected"));
    let previous = keys.map(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT), &app);
    assert_eq!(previous, Some(Action::MoveResultSet(-1)));
    assert!(app.update(previous.unwrap()).is_empty());
    assert!(render(&app, 140, 36).contains("Set 4/4"));
    assert_eq!(app.active_console().generation, generation);
}

#[test]
fn batch_results_do_not_infer_writes_from_empty_selects_or_returning_rows() {
    let mut app = fixture();
    app.update(Action::ReplaceEditor(
        "SELECT 1 WHERE FALSE; UPDATE t SET x = 2 RETURNING id; DELETE FROM u;".into(),
    ));
    app.update(Action::RunAllSql);
    app.update(Action::ToggleExecutionConfirmationFocus);
    assert!(matches!(
        app.update(Action::ConfirmExecution).as_slice(),
        [lazydb::action::Command::RunQuery { .. }]
    ));
    app.update(Action::QueryFinished {
        tab_id: app.active_console().id,
        generation: app.active_console().generation,
        connection: app.connection.active_identity().unwrap(),
        outcome: QueryOutcome {
            result_sets: vec![
                // PostgreSQL and SQLite can omit column metadata for empty results.
                ResultSet::default(),
                ResultSet {
                    columns: vec![ColumnMeta {
                        name: "id".into(),
                        type_name: "INTEGER".into(),
                    }],
                    rows: vec![vec![CellValue::Integer(1)]],
                    affected_rows: 1,
                },
                ResultSet {
                    affected_rows: 3,
                    ..ResultSet::default()
                },
            ],
            stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
        },
    });
    let summary = &app.active_console().output.last().unwrap().message;
    assert!(summary.contains("3 result sets"), "{summary}");
    assert!(!summary.contains("affected"), "{summary}");
    assert!(render(&app, 140, 36).contains("Set 2/3  ·  1 row"));
    assert!(app.update(Action::MoveResultSet(-1)).is_empty());
    let empty = render(&app, 140, 36);
    assert!(empty.contains("Set 1/3  ·  0 rows"), "{empty}");
    assert!(!empty.contains("affected"), "{empty}");
    assert!(app.update(Action::MoveResultSet(-1)).is_empty());
    assert!(render(&app, 140, 36).contains("Set 3/3  ·  3 affected"));
}

#[test]
fn batch_results_with_only_affected_counts_open_in_output() {
    let mut app = fixture();
    app.update(Action::ReplaceEditor(
        "UPDATE t SET x = 2; DELETE FROM u;".into(),
    ));
    app.update(Action::RunAllSql);
    app.update(Action::ToggleExecutionConfirmationFocus);
    app.update(Action::ConfirmExecution);
    app.update(Action::QueryFinished {
        tab_id: app.active_console().id,
        generation: app.active_console().generation,
        connection: app.connection.active_identity().unwrap(),
        outcome: QueryOutcome {
            result_sets: [2, 3]
                .map(|affected_rows| ResultSet {
                    affected_rows,
                    ..ResultSet::default()
                })
                .into(),
            stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 0),
        },
    });
    let tab = app.active_console();
    assert_eq!(tab.result_view, ResultView::Output);
    let summary = &tab.output.last().unwrap().message;
    assert!(summary.contains("5 row(s) affected"), "{summary}");
    app.update(Action::ToggleResultView);
    assert!(render(&app, 140, 36).contains("Set 1/2  ·  2 affected"));
    app.update(Action::MoveResultSet(1));
    assert!(render(&app, 140, 36).contains("Set 2/2  ·  3 affected"));
}

#[test]
fn record_view_copy_uses_selected_field_instead_of_grid_column() {
    let mut app = fixture();
    app.focus = Focus::Results;
    app.active_console_mut().grid.selected_column = 0;
    app.update(Action::OpenRecordView);
    app.update(Action::RecordViewViewportChanged {
        tab_id: app.active_console().id,
        visible_fields: 18,
    });
    app.update(Action::RecordViewMoveFields(1));

    let commands = app.update(Action::CopyRecordViewCell);
    assert!(matches!(
        commands.as_slice(),
        [lazydb::action::Command::WriteClipboard(payload)] if payload.text == "Ada"
    ));
}

#[test]
fn record_view_creates_json_session_lazily_and_releases_it() {
    let mut app = fixture();
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);
    assert!(
        matches!(
            app.overlay.as_ref(),
            Some(Overlay::RecordView(view))
                if view.mode == lazydb::config::RecordViewMode::Fields && view.json.is_none()
        ),
        "Fields mode must not allocate a JSON session"
    );

    let commands = app.update(Action::ToggleRecordViewMode);
    assert!(
        matches!(
            commands.as_slice(),
            [lazydb::action::Command::PersistRecordViewMode(
                lazydb::config::RecordViewMode::Json
            )]
        ),
        "unexpected commands: {commands:?}"
    );
    let session_id = match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => {
            assert_eq!(view.mode, lazydb::config::RecordViewMode::Json);
            let preview = view.json.as_ref().expect("JSON session after toggle");
            assert!(preview.formatted);
            preview.session_id
        }
        _ => panic!("Record View did not switch to JSON"),
    };
    assert!(app.editor_text(session_id).unwrap().contains("\"id\": 42"));
    let output = render(&app, 120, 36);
    assert!(output.contains("RECORD VIEW"), "{output}");
    assert!(output.contains("Tab -> Fields"), "{output}");
    assert!(output.contains("READ ONLY  JSON  NORMAL"), "{output}");

    app.update(Action::CloseRecordView);
    assert!(app.overlay.is_none());
    assert!(app.editor_text(session_id).is_err());
}

#[test]
fn record_view_json_preference_opens_directly_in_json_mode() {
    let mut app = fixture();
    app.set_record_view_mode(lazydb::config::RecordViewMode::Json);
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);

    let session_id = match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => {
            assert_eq!(view.mode, lazydb::config::RecordViewMode::Json);
            let preview = view.json.as_ref().expect("JSON session opened directly");
            assert!(preview.formatted);
            preview.session_id
        }
        _ => panic!("Record View did not open"),
    };
    assert!(
        app.editor_text(session_id)
            .unwrap()
            .contains("\"name\": \"Ada\"")
    );
    let output = render(&app, 120, 36);
    assert!(output.contains("RECORD VIEW"), "{output}");
    assert!(output.contains("Tab -> Fields"), "{output}");
    assert!(output.contains("READ ONLY  JSON  NORMAL"), "{output}");

    app.update(Action::CloseRecordView);
    assert!(app.editor_text(session_id).is_err());
}

#[test]
fn record_view_style_toggle_preserves_json_scroll_and_record_switch_resets_it() {
    let mut app = fixture();
    let columns = (0..30)
        .map(|index| ColumnMeta {
            name: format!("field_{index:02}"),
            type_name: "TEXT".into(),
        })
        .collect::<Vec<_>>();
    let rows = (1..=2)
        .map(|row| {
            (0..30)
                .map(|index| CellValue::Text(format!("row-{row}-{index:02}")))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    app.active_console_mut().outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns,
            rows,
            affected_rows: 0,
        }],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 2),
    });
    app.set_record_view_mode(lazydb::config::RecordViewMode::Json);
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);

    let first_session = match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => view.json.as_ref().unwrap().session_id,
        _ => panic!("Record View did not open"),
    };
    let mut keymap = Keymap::default();
    let end = keymap
        .map(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE), &app)
        .expect("G moves to the end in the JSON viewer");
    app.update(end);
    app.update(Action::EditorSetScrollAxis {
        session_id: first_session,
        vertical: true,
        offset: 16,
    });
    let scrolled = render(&app, 100, 24);
    assert!(scrolled.contains("row-1-29"), "{scrolled}");
    assert!(!scrolled.contains("row-1-00"), "{scrolled}");
    let scrolled_status = scrolled
        .lines()
        .find(|line| line.contains("READ ONLY  JSON  NORMAL"))
        .expect("JSON status line")
        .to_owned();

    app.update(Action::ToggleRecordViewMode);
    match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => {
            assert_eq!(view.mode, lazydb::config::RecordViewMode::Fields);
            assert_eq!(view.json.as_ref().unwrap().session_id, first_session);
        }
        _ => panic!("Record View closed"),
    }
    app.update(Action::ToggleRecordViewMode);
    match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => {
            assert_eq!(view.mode, lazydb::config::RecordViewMode::Json);
            assert_eq!(view.json.as_ref().unwrap().session_id, first_session);
        }
        _ => panic!("Record View closed"),
    }
    let restored = render(&app, 100, 24);
    assert!(restored.contains("row-1-29"), "{restored}");
    assert!(!restored.contains("row-1-00"), "{restored}");
    assert_eq!(
        restored
            .lines()
            .find(|line| line.contains("READ ONLY  JSON  NORMAL"))
            .expect("JSON status line")
            .trim(),
        scrolled_status.trim()
    );

    app.update(Action::RecordViewMoveRow(1));
    let second_session = match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => {
            let preview = view.json.as_ref().expect("second record JSON session");
            assert_ne!(preview.session_id, first_session);
            assert!(app.editor_text(first_session).is_err());
            preview.session_id
        }
        _ => panic!("Record View closed"),
    };
    let second_text = app.editor_text(second_session).unwrap();
    assert!(second_text.contains("row-2-00"), "{second_text}");
    assert!(!second_text.contains("row-1-"), "{second_text}");
    let reset = render(&app, 100, 24);
    assert!(reset.contains("row-2-00"), "{reset}");
    assert!(!reset.contains("row-2-29"), "{reset}");
}

#[test]
fn grid_json_row_is_temporary_and_fields_json_shortcut_persists_once() {
    let mut app = fixture();
    app.focus = Focus::Results;
    app.active_console_mut().grid.selected_column = 0;

    let commands = app.update(Action::ViewJsonRow);
    assert!(commands.is_empty());
    assert_eq!(
        app.record_view_mode(),
        lazydb::config::RecordViewMode::Fields
    );
    assert!(matches!(
        app.overlay.as_ref(),
        Some(Overlay::RecordView(view))
            if view.mode == lazydb::config::RecordViewMode::Json && view.json.is_some()
    ));
    app.update(Action::CloseRecordView);

    app.update(Action::OpenRecordView);
    assert!(matches!(
        app.overlay.as_ref(),
        Some(Overlay::RecordView(view))
            if view.mode == lazydb::config::RecordViewMode::Fields && view.json.is_none()
    ));
    let commands = app.update(Action::ViewJsonRow);
    assert!(
        matches!(
            commands.as_slice(),
            [lazydb::action::Command::PersistRecordViewMode(
                lazydb::config::RecordViewMode::Json
            )]
        ),
        "unexpected commands: {commands:?}"
    );
    assert_eq!(app.record_view_mode(), lazydb::config::RecordViewMode::Json);
    assert!(app.update(Action::ViewJsonRow).is_empty());

    app.update(Action::CloseRecordView);
    app.set_record_view_mode(lazydb::config::RecordViewMode::Fields);
    assert!(app.update(Action::ViewJsonRow).is_empty());
    assert_eq!(
        app.record_view_mode(),
        lazydb::config::RecordViewMode::Fields
    );
    assert!(app.update(Action::ToggleRecordViewMode).is_empty());
    assert_eq!(
        app.record_view_mode(),
        lazydb::config::RecordViewMode::Fields
    );
    assert!(matches!(
        app.overlay.as_ref(),
        Some(Overlay::RecordView(view)) if view.mode == lazydb::config::RecordViewMode::Fields
    ));
}

#[test]
fn record_view_settings_write_failure_warns_without_changing_mode() {
    let mut app = fixture();
    app.set_record_view_mode(lazydb::config::RecordViewMode::Json);
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);

    let commands = app.update(Action::RecordViewSettingsWriteFailed(
        "permission denied".into(),
    ));
    assert!(commands.is_empty());
    assert_eq!(app.record_view_mode(), lazydb::config::RecordViewMode::Json);
    assert!(matches!(
        app.overlay.as_ref(),
        Some(Overlay::RecordView(view)) if view.mode == lazydb::config::RecordViewMode::Json
    ));
    let notification = app
        .notifications
        .history()
        .next()
        .expect("write failure warning");
    assert_eq!(
        notification.level,
        lazydb::model::notification::NotificationLevel::Warning
    );
    assert_eq!(notification.title, "Settings");
    assert!(
        notification
            .body
            .contains("Could not save Record View preference")
    );
    assert!(notification.body.contains("permission denied"));
}

#[test]
fn record_view_value_detail_displays_complete_value_without_query_io() {
    let mut app = fixture();
    let long_value = "0123456789".repeat(20);
    app.active_console_mut().outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns: vec![ColumnMeta {
                name: "payload".into(),
                type_name: "TEXT".into(),
            }],
            rows: vec![vec![CellValue::Text(long_value.clone())]],
            affected_rows: 0,
        }],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
    });
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);
    let generation = app.active_console().generation;

    assert!(app.update(Action::ViewRecordViewValue).is_empty());
    let Some(Overlay::TextDetail(detail)) = app.overlay.as_ref() else {
        panic!("value detail did not open");
    };
    assert_eq!(app.editor_text(detail.session_id).unwrap(), long_value);
    assert_eq!(detail.copy_text, long_value);
    assert_eq!(app.active_console().generation, generation);
}

#[test]
fn record_view_value_detail_supports_read_only_vim_and_returns_to_the_selected_field() {
    use lazydb::{action::Command, input::keymap::Keymap};

    let mut app = fixture();
    let text = "first\nquick\nq? match\nlast line";
    let outcome = app.active_console_mut().outcome.as_mut().unwrap();
    outcome.result_sets[0].rows[0][1] = CellValue::Text(text.into());
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);
    app.update(Action::RecordViewViewportChanged {
        tab_id: app.active_console().id,
        visible_fields: 1,
    });
    let mut keymap = Keymap::default();
    let mut press = |app: &mut App, code| {
        keymap
            .map(KeyEvent::new(code, KeyModifiers::NONE), app)
            .map(|action| app.update(action))
            .unwrap_or_default()
    };
    press(&mut app, KeyCode::Char('j'));
    let record = app.overlay.clone();
    press(&mut app, KeyCode::Enter);
    let Some(Overlay::TextDetail(detail)) = &app.overlay else {
        panic!("expected a value preview");
    };
    let session_id = detail.session_id;
    assert_eq!(app.editor_text(session_id).unwrap(), text);

    for c in "iXGve".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    assert!(matches!(
        press(&mut app, KeyCode::Char('y')).as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == "last"
    ));
    for c in "gg/q?".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('v'));
    press(&mut app, KeyCode::Char('l'));
    assert!(matches!(
        press(&mut app, KeyCode::Char('y')).as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == "q?"
    ));

    for c in ['/', 'V'] {
        press(&mut app, KeyCode::Char(c));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.overlay, Some(Overlay::TextDetail(_))));
    }
    assert_eq!(app.editor_text(session_id).unwrap(), text);
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.overlay, record);
    assert!(app.editor_text(session_id).is_err());
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('q'));
    assert_eq!(app.overlay, record);
}

#[test]
fn grid_value_detail_uses_complete_value_without_query_io() {
    let mut app = fixture();
    let long_value = "grid-value-".repeat(20);
    app.active_console_mut().outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns: vec![ColumnMeta {
                name: "payload".into(),
                type_name: "TEXT".into(),
            }],
            rows: vec![vec![CellValue::Text(long_value.clone())]],
            affected_rows: 0,
        }],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
    });
    app.focus = Focus::Results;
    let generation = app.active_console().generation;

    app.update(Action::ViewGridCell);
    let Some(Overlay::TextDetail(detail)) = app.overlay.as_ref() else {
        panic!("grid value detail did not open");
    };
    assert_eq!(app.editor_text(detail.session_id).unwrap(), long_value);
    assert_eq!(detail.copy_text, long_value);
    assert_eq!(app.active_console().generation, generation);
}

#[test]
fn grid_json_cell_and_row_details_format_values_without_query_io() {
    use lazydb::{input::keymap::Keymap, model::editor_language::EditorLanguage};

    let mut app = fixture();
    let raw = r#"{"name":"Ada","tags":[1,2]}"#;
    app.active_console_mut().outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns: vec![
                ColumnMeta {
                    name: "id".into(),
                    type_name: "INTEGER".into(),
                },
                ColumnMeta {
                    name: "payload".into(),
                    type_name: "TEXT".into(),
                },
                ColumnMeta {
                    name: "active".into(),
                    type_name: "BOOLEAN".into(),
                },
            ],
            rows: vec![vec![
                CellValue::Integer(7),
                CellValue::Text(raw.into()),
                CellValue::Boolean(true),
            ]],
            affected_rows: 0,
        }],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
    });
    app.active_console_mut().grid.selected_column = 1;
    app.focus = Focus::Results;
    let generation = app.active_console().generation;
    let mut keymap = Keymap::default();

    let cell_action = keymap
        .map(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), &app)
        .expect("f opens JSON cell detail");
    assert_eq!(cell_action, Action::ViewJsonCell);
    assert!(app.update(cell_action).is_empty());
    let Some(Overlay::TextDetail(detail)) = app.overlay.as_ref() else {
        panic!("JSON cell detail did not open");
    };
    assert_eq!(detail.title, "payload · JSON");
    assert_eq!(detail.language, EditorLanguage::Json);
    assert_eq!(detail.copy_text, raw);
    let formatted = app.editor_text(detail.session_id).unwrap();
    assert!(formatted.contains('\n'));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&formatted).unwrap(),
        serde_json::json!({"name": "Ada", "tags": [1, 2]})
    );
    let output = render(&app, 120, 36);
    assert!(output.contains("payload · JSON"), "{output}");
    assert!(output.contains("READ ONLY  JSON  NORMAL"), "{output}");
    assert!(output.contains("\"name\": \"Ada\""), "{output}");
    assert_eq!(app.active_console().generation, generation);

    app.update(Action::CloseTextDetail);
    assert!(app.overlay.is_none());

    let row_action = keymap
        .map(KeyEvent::new(KeyCode::Char('J'), KeyModifiers::SHIFT), &app)
        .expect("J opens Record View JSON");
    assert_eq!(row_action, Action::ViewJsonRow);
    assert!(app.update(row_action).is_empty());
    assert_eq!(
        app.record_view_mode(),
        lazydb::config::RecordViewMode::Fields
    );
    let Some(Overlay::RecordView(view)) = app.overlay.as_ref() else {
        panic!("Record View JSON did not open");
    };
    assert_eq!(view.mode, lazydb::config::RecordViewMode::Json);
    let preview = view.json.as_ref().expect("JSON preview session");
    assert!(preview.formatted);
    let formatted_row = app.editor_text(preview.session_id).unwrap();
    assert_eq!(preview.copy_text, formatted_row);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&formatted_row).unwrap(),
        serde_json::json!({
            "id": 7,
            "payload": {"name": "Ada", "tags": [1, 2]},
            "active": true,
        })
    );
    let output = render(&app, 120, 36);
    assert!(output.contains("RECORD VIEW"), "{output}");
    assert!(output.contains("Tab -> Fields"), "{output}");
    assert!(output.contains("READ ONLY  JSON  NORMAL"), "{output}");
    assert!(output.contains("\"id\": 7"), "{output}");
    assert_eq!(app.active_console().generation, generation);
}

#[test]
fn grid_json_cell_falls_back_to_raw_text_with_plain_language() {
    use lazydb::model::editor_language::EditorLanguage;

    let mut app = fixture();
    let raw = "not-json\nsecond line";
    app.active_console_mut().outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns: vec![ColumnMeta {
                name: "payload".into(),
                type_name: "TEXT".into(),
            }],
            rows: vec![vec![CellValue::Text(raw.into())]],
            affected_rows: 0,
        }],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
    });
    app.focus = Focus::Results;
    let generation = app.active_console().generation;

    app.update(Action::ViewJsonCell);

    let Some(Overlay::TextDetail(detail)) = app.overlay.as_ref() else {
        panic!("raw JSON cell detail did not open");
    };
    assert_eq!(detail.title, "payload · JSON (raw)");
    assert_eq!(detail.language, EditorLanguage::Plain);
    assert_eq!(app.editor_text(detail.session_id).unwrap(), raw);
    assert_eq!(detail.copy_text, raw);
    let output = render(&app, 120, 36);
    assert!(output.contains("payload · JSON (raw)"), "{output}");
    assert!(!output.contains("READ ONLY  JSON"), "{output}");
    assert_eq!(app.active_console().generation, generation);
}

#[test]
fn record_view_json_uses_selected_field_and_restores_record_view() {
    use lazydb::{input::keymap::Keymap, model::editor_language::EditorLanguage};

    let mut app = fixture();
    let raw = r#"{"name":"Ada","active":true}"#;
    app.active_console_mut().outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns: vec![
                ColumnMeta {
                    name: "id".into(),
                    type_name: "INTEGER".into(),
                },
                ColumnMeta {
                    name: "payload".into(),
                    type_name: "TEXT".into(),
                },
                ColumnMeta {
                    name: "active".into(),
                    type_name: "BOOLEAN".into(),
                },
            ],
            rows: vec![vec![
                CellValue::Integer(7),
                CellValue::Text(raw.into()),
                CellValue::Boolean(true),
            ]],
            affected_rows: 0,
        }],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
    });
    app.active_console_mut().grid.selected_column = 0;
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);
    app.update(Action::RecordViewViewportChanged {
        tab_id: app.active_console().id,
        visible_fields: 18,
    });
    app.update(Action::RecordViewMoveFields(1));
    let record = app.overlay.clone();
    let generation = app.active_console().generation;
    let mut keymap = Keymap::default();

    let output = render(&app, 120, 36);
    assert!(output.contains("f JSON"), "{output}");
    assert!(output.contains("J row JSON"), "{output}");

    let cell_action = keymap
        .map(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), &app)
        .expect("f opens JSON field detail from Record View");
    assert_eq!(cell_action, Action::ViewJsonCell);
    app.update(cell_action);
    let Some(Overlay::TextDetail(detail)) = app.overlay.as_ref() else {
        panic!("JSON field detail did not open");
    };
    assert_eq!(detail.title, "payload · JSON");
    assert_eq!(detail.language, EditorLanguage::Json);
    assert_eq!(detail.copy_text, raw);
    assert_eq!(detail.return_overlay.as_deref(), record.as_ref());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&app.editor_text(detail.session_id).unwrap())
            .unwrap(),
        serde_json::json!({"name": "Ada", "active": true})
    );
    app.update(Action::CloseTextDetail);
    assert_eq!(app.overlay, record);

    let row_action = keymap
        .map(KeyEvent::new(KeyCode::Char('J'), KeyModifiers::SHIFT), &app)
        .expect("J switches Record View to JSON");
    assert_eq!(row_action, Action::ViewJsonRow);
    let commands = app.update(row_action);
    assert!(
        matches!(
            commands.as_slice(),
            [lazydb::action::Command::PersistRecordViewMode(
                lazydb::config::RecordViewMode::Json
            )]
        ),
        "unexpected commands: {commands:?}"
    );
    assert_eq!(app.record_view_mode(), lazydb::config::RecordViewMode::Json);
    let Some(Overlay::RecordView(view)) = app.overlay.as_ref() else {
        panic!("Record View did not switch to JSON");
    };
    assert_eq!(view.mode, lazydb::config::RecordViewMode::Json);
    assert_eq!(view.selected_field, 1);
    let preview = view.json.as_ref().expect("JSON preview session");
    assert!(preview.formatted);
    let formatted_row = app.editor_text(preview.session_id).unwrap();
    assert_eq!(preview.copy_text, formatted_row);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&formatted_row).unwrap(),
        serde_json::json!({"id": 7, "payload": {"name": "Ada", "active": true}, "active": true})
    );
    let output = render(&app, 120, 36);
    assert!(output.contains("RECORD VIEW"), "{output}");
    assert!(output.contains("Tab -> Fields"), "{output}");
    assert!(output.contains("READ ONLY  JSON  NORMAL"), "{output}");
    assert!(output.contains("\"id\": 7"), "{output}");
    assert_eq!(app.active_console().generation, generation);
}

#[test]
fn record_view_help_json_shortcut_uses_the_selected_field() {
    use lazydb::{help::HelpShortcutId, model::editor_language::EditorLanguage};

    let mut app = fixture();
    app.active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets[0]
        .rows[0][1] = CellValue::Text(r#"{"name":"Ada"}"#.into());
    app.active_console_mut().grid.selected_column = 0;
    app.focus = Focus::Results;
    app.update(Action::OpenRecordView);
    app.update(Action::RecordViewViewportChanged {
        tab_id: app.active_console().id,
        visible_fields: 18,
    });
    app.update(Action::RecordViewMoveFields(1));
    let record = app.overlay.clone();

    app.update(Action::ShowHelp);
    app.update(Action::HelpPaste("view selected value as JSON".into()));
    assert_eq!(
        app.help_selected_id(),
        Some(HelpShortcutId::ResultsJsonCell)
    );
    app.update(Action::ExecuteHelpShortcut(HelpShortcutId::ResultsJsonCell));

    let Some(Overlay::TextDetail(detail)) = app.overlay.as_ref() else {
        panic!("JSON field detail did not open from Record View Help");
    };
    assert_eq!(detail.title, "name · JSON");
    assert_eq!(detail.language, EditorLanguage::Json);
    assert_eq!(detail.return_overlay.as_deref(), record.as_ref());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&app.editor_text(detail.session_id).unwrap())
            .unwrap(),
        serde_json::json!({"name": "Ada"})
    );
}

#[test]
fn relation_pending_edits_are_visible_in_json_cell_and_row_details() {
    use lazydb::model::{
        relation::{OwnedSnapshot, RelationLoad},
        relation_edit::RelationEditSession,
    };

    let mut app = fixture();
    let generation = app.active_console().generation;
    let mut outcome = app.active_console().outcome.clone().unwrap();
    outcome.result_sets[0].rows[0][1] = CellValue::Text(r#"{"name":"Ada"}"#.into());
    let mut relation = RelationTab::new("users");
    relation.data = RelationLoad::Ready(OwnedSnapshot::new(
        lazydb::db::RelationPreview {
            sql: "SELECT id, name, active FROM users".into(),
            result: outcome,
            pagination: lazydb::model::pagination::ResultPagination::from_page(
                lazydb::model::pagination::PageRequest::first(
                    lazydb::model::pagination::PageSize::default(),
                ),
                0,
            ),
            row_versions: None,
        },
        lazydb::identity::ConnectionIdentity {
            profile_id: uuid::Uuid::nil(),
            generation: 0,
        },
        lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
    ));
    let pending = r#"{"name":"Grace","pending":true}"#;
    let edit = RelationEditSession::from_rows(vec![vec![
        CellValue::Integer(42),
        CellValue::Text(r#"{"name":"Ada"}"#.into()),
        CellValue::Boolean(true),
    ]]);
    relation.edit = Some(edit);
    relation.edit.as_mut().unwrap().rows[0].current = vec![
        CellValue::Integer(42),
        CellValue::Text(pending.into()),
        CellValue::Boolean(true),
    ]
    .into();
    relation.grid.selected_column = 1;
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = app.tabs.len() - 1;
    app.focus = Focus::Results;

    app.update(Action::ViewJsonCell);
    let Some(Overlay::TextDetail(detail)) = app.overlay.as_ref() else {
        panic!("relation JSON cell detail did not open");
    };
    assert_eq!(detail.title, "name · JSON");
    assert_eq!(detail.copy_text, pending);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&app.editor_text(detail.session_id).unwrap())
            .unwrap(),
        serde_json::json!({"name": "Grace", "pending": true})
    );
    app.update(Action::CloseTextDetail);

    app.update(Action::ViewJsonRow);
    assert_eq!(
        app.record_view_mode(),
        lazydb::config::RecordViewMode::Fields
    );
    let tab_id = app.tabs[app.active_tab].id();
    let old_session = match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => {
            assert_eq!(view.mode, lazydb::config::RecordViewMode::Json);
            let preview = view.json.as_ref().expect("relation JSON preview session");
            assert!(preview.formatted);
            let formatted = app.editor_text(preview.session_id).unwrap();
            assert_eq!(preview.copy_text, formatted);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&formatted).unwrap(),
                serde_json::json!({
                    "id": 42,
                    "name": {"name": "Grace", "pending": true},
                    "active": true,
                })
            );
            preview.session_id
        }
        _ => panic!("relation Record View JSON did not open"),
    };
    let output = render(&app, 120, 36);
    assert!(output.contains("RECORD VIEW"), "{output}");
    assert!(output.contains("Tab -> Fields"), "{output}");
    assert!(output.contains("\"pending\": true"), "{output}");
    assert_eq!(app.tabs[0].as_console().unwrap().generation, generation);

    let updated = r#"{"name":"Lin","pending":false}"#;
    if let WorkspaceTab::Relation(relation) = &mut app.tabs[app.active_tab] {
        relation.edit.as_mut().unwrap().rows[0].current = vec![
            CellValue::Integer(42),
            CellValue::Text(updated.into()),
            CellValue::Boolean(true),
        ]
        .into();
    }
    app.update(Action::RecordViewViewportChanged {
        tab_id,
        visible_fields: 18,
    });
    let new_session = match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => {
            let preview = view.json.as_ref().expect("refreshed JSON preview session");
            assert_ne!(preview.session_id, old_session);
            assert!(app.editor_text(old_session).is_err());
            let formatted = app.editor_text(preview.session_id).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&formatted).unwrap(),
                serde_json::json!({
                    "id": 42,
                    "name": {"name": "Lin", "pending": false},
                    "active": true,
                })
            );
            preview.session_id
        }
        _ => panic!("relation Record View JSON closed unexpectedly"),
    };
    assert_ne!(new_session, old_session);
    assert_eq!(app.tabs[0].as_console().unwrap().generation, generation);
}

#[test]
fn value_details_fit_a_two_megabyte_thread_stack() {
    std::thread::Builder::new()
        .name("value-details-default-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            grid_value_detail_uses_complete_value_without_query_io();
            record_view_value_detail_displays_complete_value_without_query_io();
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn sql_editor_marks_only_the_statement_at_the_cursor() {
    let mut app = fixture();
    app.update(Action::ReplaceEditor("SELECT 1;\nSELECT 2;".into()));
    let snapshot = app
        .active_editor_render_snapshot(lazydb::model::editor::EditorViewport {
            width: 120,
            height: 10,
        })
        .unwrap();
    assert!(
        snapshot.lines[0]
            .spans
            .iter()
            .any(|span| span.current_statement)
    );
    assert!(
        snapshot.lines[1]
            .spans
            .iter()
            .all(|span| !span.current_statement)
    );
}

#[test]
fn explorer_search_renders_inline_empty_and_loading_states_at_compact_size() {
    let mut app = fixture();
    app.focus = Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);
    let empty = render(&app, 80, 24);
    assert!(empty.contains("/ "));
    assert!(empty.contains("Type to search all objects"));

    app.update(Action::ExplorerSearchInsert('u'));
    let loading = render(&app, 80, 24);
    assert!(loading.contains("/ u"));
    assert!(loading.contains("Indexing catalog..."));
    assert!(!loading.contains("No objects match"));
}

#[test]
fn frontend_search_shows_no_match_state_without_server_loading() {
    let mut app = fixture();
    app.focus = Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);
    assert!(app.update(Action::ExplorerSearchInsert('u')).is_empty());
    assert!(render(&app, 100, 24).contains("Indexing catalog..."));

    // Finish the initial catalog request without editing the search query again.
    let id = app.profiles[0].id;
    let request =
        &app.explorer.normalized.profiles[&id].pending_requests[&ExplorerOwnerId::Profile(id)];
    let page = CatalogPage::new(request, vec![], CatalogCount::Exact(0), None).unwrap();
    app.update(Action::CatalogPageLoaded(page));

    let output = render(&app, 100, 24);
    assert!(output.contains("No objects match \"u\""));
    assert!(!output.contains("Indexing catalog..."));
}

#[test]
fn explorer_search_highlights_matches_across_identifier_separators() {
    let profile = import_connection_url(":memory:", Some("search-highlight"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.focus = Focus::Explorer;
    app.connection.profile_id = Some(profile.id);
    app.connection.generation = 1;
    app.connection.status = ConnectionStatus::Connected;

    let database = CatalogEntry::database(
        CatalogId::new(profile.id, CatalogKind::Database, ["app"]),
        QualifiedName {
            database: Some("app".into()),
            schema: None,
            object: "app".into(),
        },
        "database",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let schema = CatalogEntry::schema(
        CatalogId::new(profile.id, CatalogKind::Schema, ["app", "main"]),
        database.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("main".into()),
            object: "main".into(),
        },
        "schema",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let table = CatalogEntry::relation(
        CatalogId::new(profile.id, CatalogKind::Table, ["app", "main", "sys_user"]),
        schema.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("main".into()),
            object: "sys_user".into(),
        },
        "table",
        OptionalMetadata::Supported(None),
        false,
    )
    .unwrap();
    let profile_state = app
        .explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap();
    profile_state
        .catalog
        .insert_subtree(vec![database, schema.clone(), table])
        .unwrap();
    profile_state
        .catalog
        .set_group_state(
            &schema.id,
            ObjectGroup::Tables,
            CatalogGroupState {
                count: CatalogCount::Exact(1),
                completeness: CatalogCompleteness::Complete,
            },
        )
        .unwrap();

    app.update(Action::ExplorerSearchOpen);
    for character in "sysuser".chars() {
        app.update(Action::ExplorerSearchInsert(character));
    }
    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (x, y) = find_text_cell(&buffer, "sys_user").expect("search result");

    assert_eq!(buffer[(x, y)].fg, buffer[(x + 4, y)].fg);
    assert_ne!(buffer[(x, y)].fg, buffer[(x + 3, y)].fg);
}

#[test]
fn sql_editor_marks_statement_when_cursor_is_on_internal_space() {
    let mut app = fixture();
    app.update(Action::ReplaceEditor("SELECT 1;\nSELECT 2;".into()));
    for _ in 0.."SELECT".len() {
        app.update(Action::EditorKey(KeyEvent::new(
            KeyCode::Char('l'),
            KeyModifiers::NONE,
        )));
    }

    let snapshot = app
        .active_editor_render_snapshot(lazydb::model::editor::EditorViewport {
            width: 120,
            height: 10,
        })
        .unwrap();

    assert!(
        snapshot.lines[0]
            .spans
            .iter()
            .any(|span| span.current_statement)
    );
    assert!(
        snapshot.lines[1]
            .spans
            .iter()
            .all(|span| !span.current_statement)
    );
}

#[test]
fn sql_editor_visual_char_highlights_only_selected_cells() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.update(Action::ReplaceEditor("abcdef".into()));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('0'),
        KeyModifiers::NONE,
    )));
    for key in ['v', 'l', 'l'] {
        app.update(Action::EditorKey(KeyEvent::new(
            KeyCode::Char(key),
            KeyModifiers::NONE,
        )));
    }

    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (start, y) = find_text_cell(&buffer, "abcdef").expect("editor text");

    for offset in 0..3 {
        assert_eq!(buffer[(start + offset, y)].bg, Color::Rgb(26, 55, 70));
    }
    for offset in 3..6 {
        assert_eq!(buffer[(start + offset, y)].bg, Color::Rgb(12, 19, 30));
    }
    assert_eq!(buffer[(start + 6, y)].bg, Color::Rgb(12, 19, 30));
}

#[test]
fn sql_editor_visual_block_does_not_fill_unselected_row_cells() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.update(Action::ReplaceEditor("abcdef\nghijkl".into()));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('g'),
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('g'),
        KeyModifiers::NONE,
    )));
    for key in ['v', 'l', 'j'] {
        let event = if key == 'v' {
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)
        } else {
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)
        };
        app.update(Action::EditorKey(event));
    }

    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (first, first_y) = find_text_cell(&buffer, "abcdef").expect("first editor line");
    let (second, second_y) = find_text_cell(&buffer, "ghijkl").expect("second editor line");
    assert_eq!(buffer[(first, first_y)].bg, Color::Rgb(26, 55, 70));
    assert_eq!(buffer[(first + 2, first_y)].bg, Color::Rgb(12, 19, 30));
    assert_eq!(buffer[(second, second_y)].bg, Color::Rgb(26, 55, 70));
    assert_eq!(buffer[(second + 2, second_y)].bg, Color::Rgb(12, 19, 30));
}

#[test]
fn sql_editor_current_line_is_identified_by_the_line_number() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.update(Action::ReplaceEditor("SELECT 1;\nSELECT 2;".into()));

    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (text_x, first_y) = find_text_cell(&buffer, "SELECT 1;").expect("first editor line");
    let (second_x, second_y) = find_text_cell(&buffer, "SELECT 2;").expect("second editor line");
    let first_number_x = (0..text_x)
        .find(|x| buffer[(*x, first_y)].symbol() == "1")
        .expect("current line number");
    let second_number_x = (0..second_x)
        .find(|x| buffer[(*x, second_y)].symbol() == "2")
        .expect("second line number");

    assert_eq!(
        buffer[(first_number_x, first_y)].fg,
        Color::Rgb(99, 230, 216)
    );
    assert!(
        buffer[(first_number_x, first_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert_eq!(
        buffer[(second_number_x, second_y)].fg,
        Color::Rgb(43, 66, 86)
    );
    assert!(
        !buffer[(second_number_x, second_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn sql_editor_statement_indicator_preserves_text_style() {
    let mut app = fixture();
    app.update(Action::ReplaceEditor(
        "SELECT user_name;\nSELECT other_name;".into(),
    ));
    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (select_x, select_y) = find_text_cell(&buffer, "SELECT").expect("first statement");
    let (other_x, other_y) = find_text_cell(&buffer, "other_name").expect("second statement");

    assert!(
        !buffer[(select_x, select_y)]
            .modifier
            .contains(Modifier::UNDERLINED)
    );
    assert!(
        !buffer[(select_x, select_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert_eq!(buffer[(select_x, select_y)].bg, Color::Rgb(12, 19, 30));
    assert!(
        !buffer[(other_x, other_y)]
            .modifier
            .contains(Modifier::UNDERLINED)
    );
    assert_eq!(buffer[(other_x, other_y)].bg, Color::Rgb(12, 19, 30));

    let gutter_separator_x = (0..select_x)
        .find(|x| buffer[(*x, select_y)].symbol() == "┃")
        .expect("current statement gutter marker");
    assert_eq!(buffer[(gutter_separator_x, select_y)].symbol(), "┃");
    assert_eq!(buffer[(gutter_separator_x, other_y)].symbol(), "│");
}

#[test]
fn sql_editor_highlights_only_the_current_statement_on_shared_line() {
    let mut app = fixture();
    app.update(Action::ReplaceEditor("SELECT 1;SELECT 2;".into()));
    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (first_x, y) = find_text_cell(&buffer, "SELECT").expect("first statement");
    let second_x = first_x + "SELECT 1;".len() as u16;

    assert_eq!(buffer[(first_x, y)].bg, Color::Rgb(17, 28, 43));
    assert_eq!(buffer[(second_x, y)].symbol(), "S");
    assert_eq!(buffer[(second_x, y)].bg, Color::Rgb(12, 19, 30));
}

#[test]
fn catalog_drop_dialog_highlights_sql_and_exposes_safe_buttons() {
    use lazydb::db::catalog_drop::{CatalogDropPlan, CatalogDropRequest};
    let mut app = fixture();
    let connection = app.connection.active_identity().unwrap();
    let entry = CatalogEntry::relation(
        CatalogId::new(connection.profile_id, CatalogKind::Table, ["users"]),
        CatalogId::new(connection.profile_id, CatalogKind::Schema, ["main"]),
        QualifiedName {
            database: None,
            schema: Some("main".into()),
            object: "users".into(),
        },
        "table",
        OptionalMetadata::Unsupported,
        true,
    )
    .unwrap();
    let plan = CatalogDropPlan::new(
        CatalogDropRequest::new(connection, entry.id.clone(), 1),
        &entry,
        "DROP TABLE users",
    )
    .unwrap();
    app.update(Action::CatalogDropPlanReady(plan));
    for (width, height) in [(120, 36), (60, 20)] {
        let (text, state) = render_with_state(&app, width, height);
        assert!(text.contains("DROP TABLE"));
        assert!(!text.contains("CATALOG DROP CONFIRMATION"));
        assert!(!text.contains("lowercase y"));
        assert!(text.contains("[ > Cancel ]"));
        for (target, expected) in [
            (HitTarget::CatalogDropCancel, Action::CatalogDropCancel),
            (HitTarget::CatalogDropConfirm, Action::ActivateCatalogDrop),
        ] {
            let region = state
                .hit_regions
                .iter()
                .find(|region| region.target == target)
                .unwrap();
            assert_eq!(
                map_mouse(
                    MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: region.area.x,
                        row: region.area.y,
                        modifiers: KeyModifiers::NONE,
                    },
                    &state,
                    &app
                ),
                Some(expected)
            );
        }
        let (buffer, _) = render_buffer_with_state(
            &app,
            width,
            height,
            UiState::with_motion(lazydb::cli::MotionMode::Off),
        );
        let (x, y) = (0..height)
            .find_map(|y| find_ascii_cells(&buffer, y, "DROP TABLE users").map(|x| (x, y)))
            .unwrap();
        assert_ne!(buffer[(x, y)].fg, buffer[(x + 11, y)].fg);
    }
    app.update(Action::ToggleCatalogDropFocus);
    assert!(render(&app, 120, 36).contains("[ > Drop ]"));
    if let Some(Overlay::CatalogDropConfirm { busy, .. }) = &mut app.overlay {
        *busy = true;
    }
    let (text, state) = render_with_state(&app, 120, 36);
    assert!(text.contains("Dropping..."));
    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::CatalogDropCancel | HitTarget::CatalogDropConfirm
    )));
}

#[test]
fn catalog_drop_cascade_dialog_shows_irreversible_cross_schema_risk() {
    let mut app = fixture();
    let profile = import_connection_url("postgres://localhost/app", Some("postgres-test"))
        .unwrap()
        .profile;
    app.profiles.push(profile.clone());
    app.explorer.normalized.add_profile(profile.id);
    let generation = match app.update(Action::RequestConnect(profile.id)).as_slice() {
        [lazydb::action::Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected connect commands: {commands:?}"),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation,
        server: ServerInfo {
            kind: DatabaseKind::Postgres,
            version: "16".into(),
            database: "app".into(),
            current_user: Some("test".into()),
        },
        mutation_capabilities: Default::default(),
    });
    let connection = app.connection.active_identity().unwrap();
    let schema = CatalogEntry::schema(
        CatalogId::new(profile.id, CatalogKind::Schema, ["app", "public"]),
        CatalogId::new(profile.id, CatalogKind::Database, ["app"]),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "public".into(),
        },
        "schema",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let mut request =
        lazydb::db::catalog_drop::CatalogDropRequest::new(connection, schema.id.clone(), 99)
            .with_entry(schema.clone());
    request.catalog_epoch = 0;
    let plan =
        lazydb::db::postgres::PostgresAdapter::plan_catalog_drop_cascade(request, &schema).unwrap();
    app.overlay = Some(Overlay::CatalogDropConfirm {
        plan: Box::new(plan),
        maintenance_database: None,
        delete_selected: false,
        busy: false,
        error: None,
    });

    for (width, height) in [(120, 36), (80, 24), (60, 24)] {
        let (text, _) = render_with_state(&app, width, height);
        let compact = text.lines().map(str::trim).collect::<Vec<_>>().join(" ");
        for required in [
            "DROP SCHEMA CASCADE",
            "This schema contains other objects.",
            "objects and data in this",
            "schema.",
            "Dependent objects in other schemas may also be",
            "deleted.",
            "This action cannot be undone.",
            "DROP SCHEMA \"public\" CASCADE",
            "[ > Cancel ]",
        ] {
            assert!(
                compact.contains(required),
                "missing {required:?} at {width}x{height}: {text}"
            );
        }
    }
}

fn render(app: &App, width: u16, height: u16) -> String {
    render_with_state(app, width, height).0
}

fn console_manager_fixture() -> App {
    let mut app = App::new(Vec::new());
    app.sql_editors = vec![
        lazydb::model::tab::ConsoleRecord {
            temporary: false,
            id: uuid::Uuid::from_u128(1),
            name: "charlie".into(),
            execution_target: None,
            transaction_mode: TransactionMode::Auto,
            open: false,
        },
        lazydb::model::tab::ConsoleRecord {
            temporary: false,
            id: uuid::Uuid::from_u128(2),
            name: "Beta".into(),
            execution_target: None,
            transaction_mode: TransactionMode::Auto,
            open: true,
        },
        lazydb::model::tab::ConsoleRecord {
            temporary: false,
            id: uuid::Uuid::from_u128(3),
            name: "console".into(),
            execution_target: None,
            transaction_mode: TransactionMode::Auto,
            open: true,
        },
        lazydb::model::tab::ConsoleRecord {
            temporary: false,
            id: uuid::Uuid::from_u128(4),
            name: "alpha".into(),
            execution_target: None,
            transaction_mode: TransactionMode::Auto,
            open: true,
        },
    ];
    app.sql_editor_list.selected_id = Some(uuid::Uuid::from_u128(3));
    app.overlay = Some(Overlay::SqlEditorList(app.sql_editor_list.clone()));
    app
}

fn assert_order(output: &str, names: &[&str]) {
    let mut previous = 0;
    for name in names {
        let position = output[previous..]
            .find(name)
            .unwrap_or_else(|| panic!("missing {name:?} in {output}"));
        previous += position;
    }
}

#[test]
fn console_manager_renders_sorted_open_and_closed_consoles() {
    let app = console_manager_fixture();
    let output = render(&app, 100, 30);

    assert_order(&output, &["alpha", "Beta", "charlie", "console"]);
    assert!(output.contains("●"), "{output}");
    assert!(output.contains("○"), "{output}");
    assert!(!output.contains("OPEN"), "{output}");
    assert!(!output.contains("CLOSED"), "{output}");
    assert!(output.contains("a new"), "{output}");
    assert!(output.contains("d delete"), "{output}");
    assert!(output.contains("r rename"), "{output}");
    assert!(output.contains("/ search"), "{output}");
}

#[test]
fn console_manager_renders_empty_search_rename_and_delete_modes() {
    let mut app = console_manager_fixture();
    app.sql_editor_list.query.set("missing");
    app.overlay = Some(Overlay::SqlEditorList(app.sql_editor_list.clone()));
    assert!(render(&app, 80, 24).contains("No matching consoles"));

    app.sql_editor_list.mode = lazydb::model::sql_editor_list::SqlEditorListMode::Search;
    app.sql_editor_list.query.set("alp");
    app.overlay = Some(Overlay::SqlEditorList(app.sql_editor_list.clone()));
    let (search, search_state) = render_with_state(&app, 80, 24);
    assert!(search.contains("/alp"), "{search}");
    assert!(search_state.cursor.is_some(), "{search}");
    assert!(
        search_state
            .input_selection_targets
            .iter()
            .any(|(target, _)| {
                *target == lazydb::ui::text_selection::InputSelectionTarget::ConsoleManagerSearch
            })
    );

    app.sql_editor_list.mode = lazydb::model::sql_editor_list::SqlEditorListMode::Rename {
        console_id: uuid::Uuid::from_u128(4),
        input: lazydb::model::text_input::TextInput::default(),
        error: Some("Name is already in use".into()),
    };
    app.overlay = Some(Overlay::SqlEditorList(app.sql_editor_list.clone()));
    let (rename, rename_state) = render_with_state(&app, 80, 24);
    assert!(rename.contains("Rename alpha"), "{rename}");
    assert!(rename.contains("Name is already in use"), "{rename}");
    assert!(rename_state.cursor.is_some(), "{rename}");
    assert!(
        rename_state
            .input_selection_targets
            .iter()
            .any(|(target, _)| {
                *target == lazydb::ui::text_selection::InputSelectionTarget::ConsoleManagerRename
            })
    );

    app.sql_editor_list.mode = lazydb::model::sql_editor_list::SqlEditorListMode::DeleteConfirm {
        console_id: uuid::Uuid::from_u128(4),
    };
    app.overlay = Some(Overlay::SqlEditorList(app.sql_editor_list.clone()));
    let (delete, delete_state) = render_with_state(&app, 80, 24);
    assert!(delete.contains("Permanently delete 'alpha'"), "{delete}");
    assert!(delete.contains("[ > Cancel ]"), "{delete}");
    assert!(delete.contains("[   Delete console ]"), "{delete}");
    assert!(delete.contains("Enter activate"), "{delete}");
    assert!(delete_state.cursor.is_none(), "{delete}");
}

#[test]
fn rendered_input_targets_have_mouse_hit_regions() {
    let mut app = console_manager_fixture();
    for mode in [
        lazydb::model::sql_editor_list::SqlEditorListMode::Search,
        lazydb::model::sql_editor_list::SqlEditorListMode::Rename {
            console_id: uuid::Uuid::from_u128(3),
            input: lazydb::model::text_input::TextInput::from("renamed"),
            error: None,
        },
    ] {
        app.sql_editor_list.mode = mode.clone();
        app.overlay = Some(Overlay::SqlEditorList(app.sql_editor_list.clone()));
        let (_, state) = render_with_state(&app, 120, 36);
        assert!(state.input_selection_targets.iter().any(|(target, _)| {
            matches!(
                target,
                lazydb::ui::text_selection::InputSelectionTarget::ConsoleManagerSearch
            ) && matches!(
                mode,
                lazydb::model::sql_editor_list::SqlEditorListMode::Search
            ) || matches!(
                target,
                lazydb::ui::text_selection::InputSelectionTarget::ConsoleManagerRename
            ) && matches!(
                mode,
                lazydb::model::sql_editor_list::SqlEditorListMode::Rename { .. }
            )
        }));
        assert!(state.hit_regions.iter().any(|region| {
            matches!(region.target, HitTarget::SqlEditorListSearch)
                && matches!(
                    mode,
                    lazydb::model::sql_editor_list::SqlEditorListMode::Search
                )
                || matches!(region.target, HitTarget::SqlEditorListRename)
                    && matches!(
                        mode,
                        lazydb::model::sql_editor_list::SqlEditorListMode::Rename { .. }
                    )
        }));
    }
}

#[test]
fn console_manager_compact_popup_keeps_border_and_footer() {
    let app = console_manager_fixture();
    let output = render(&app, 80, 16);
    assert!(output.contains("CONSOLES"), "{output}");
    assert!(output.contains("t temp"), "{output}");
    assert!(output.contains("Esc close"), "{output}");
    assert!(output.lines().any(|line| line.contains("╭")), "{output}");
    let footer_line = output
        .lines()
        .position(|line| line.contains("Esc close"))
        .expect("console footer should be rendered");
    assert!(
        output
            .lines()
            .nth(footer_line + 1)
            .is_some_and(|line| line.contains("╰")),
        "footer should be immediately above the popup bottom border:\n{output}"
    );
}

#[test]
fn profile_group_overlay_renders_options_and_editor_content() {
    let mut app = App::new(Vec::new());
    app.connection_groups.push(
        lazydb::profile::ConnectionGroup::new(uuid::Uuid::from_u128(1), "Production").unwrap(),
    );
    app.overlay = Some(Overlay::ProfileGroup(ProfileGroupOverlay::Picker {
        profile_id: uuid::Uuid::from_u128(2),
        selected: 0,
        busy: false,
    }));
    let (picker, picker_state) = render_with_state(&app, 80, 30);
    assert!(picker.contains("Ungrouped"));
    assert!(picker.contains("Production"));
    assert!(picker.contains("Create group"));
    assert!(
        picker_state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::ProfileGroupOption(_)))
    );
    app.overlay = Some(Overlay::ProfileGroup(ProfileGroupOverlay::Edit {
        group_id: None,
        name: "Production".into(),
        error: Some("duplicate".into()),
        busy: false,
    }));
    let (editor, editor_state) = render_with_state(&app, 80, 30);
    assert!(editor.contains("NEW CONNECTION GROUP"), "{editor}");
    assert!(editor.contains("GROUP DETAILS"), "{editor}");
    assert!(editor.contains("Production"));
    assert!(editor.contains("duplicate"));
    assert!(editor.contains("[ Save group ]"), "{editor}");
    assert!(editor.contains("[ Cancel ]"), "{editor}");
    assert!(editor_state.cursor.is_some(), "{editor}");
    assert!(
        editor_state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::ProfileGroupConfirm)
    );
    assert!(
        editor_state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::ProfileGroupCancel)
    );
}

#[test]
fn busy_profile_group_editor_disables_actions_and_cursor() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::ProfileGroup(ProfileGroupOverlay::Edit {
        group_id: Some(uuid::Uuid::from_u128(1)),
        name: "Production".into(),
        error: None,
        busy: true,
    }));

    let (editor, state) = render_with_state(&app, 80, 24);

    assert!(editor.contains("EDIT CONNECTION GROUP"), "{editor}");
    assert!(editor.contains("BUSY // SAVING GROUP"), "{editor}");
    assert!(editor.contains("[ Saving... ]"), "{editor}");
    assert!(state.cursor.is_none(), "{editor}");
    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::ProfileGroupConfirm | HitTarget::ProfileGroupCancel
    )));
}

fn empty_query_outcome() -> QueryOutcome {
    QueryOutcome {
        result_sets: vec![],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
    }
}

fn append_output_via_public_actions(app: &mut App, count: usize) {
    let tab_id = app.active_console().id;
    let generation = app.active_console().generation;
    let connection = app.connection.active_identity().unwrap();
    for _ in 0..count {
        app.update(Action::QueryFinished {
            tab_id,
            generation,
            connection,
            outcome: empty_query_outcome(),
        });
    }
}

#[test]
fn output_log_follows_tail_on_first_draw_with_editor_focus() {
    let mut app = fixture();
    app.active_console_mut().result_view = ResultView::Output;
    app.focus = Focus::Editor;
    append_output_via_public_actions(&mut app, 14);
    app.update(Action::QueryFailed {
        tab_id: app.active_console().id,
        generation: app.active_console().generation,
        connection: app.connection.active_identity().unwrap(),
        message: "TAIL-MARKER-42".into(),
    });

    let (buffer, state) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    assert!(
        find_text_cell(&buffer, "TAIL-MARKER-42").is_some(),
        "latest log must be visible on the first draw"
    );
    let (session_id, viewport) = state
        .output_viewport
        .expect("output viewport was not reported");
    assert_eq!(session_id, app.active_console().output_editor_id);
    assert_ne!(
        state.editor_viewport,
        Some(viewport),
        "output viewport must not reuse the sql editor viewport"
    );

    app.update(Action::OutputViewportChanged {
        session_id,
        viewport,
    });
    let (after, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    assert!(find_text_cell(&after, "TAIL-MARKER-42").is_some());
}

#[test]
fn output_log_uses_muted_timestamps_and_error_foreground() {
    let mut app = fixture();
    app.active_console_mut().result_view = ResultView::Output;
    app.focus = Focus::Results;
    app.update(Action::QueryFailed {
        tab_id: app.active_console().id,
        generation: app.active_console().generation,
        connection: app.connection.active_identity().unwrap(),
        message: "[42P01] ERROR: relation \"sdfsdf\" does not exist\nPosition: 15".into(),
    });

    let (buffer, _) = render_buffer_with_icons(&app, 120, 30, IconSet::new(IconMode::Ascii));
    let timestamp = find_text_cell(&buffer, "]").expect("timestamp marker");
    let error = find_text_cell(&buffer, "ERROR").expect("error marker");

    assert_eq!(buffer[timestamp].fg, Color::Rgb(105, 126, 146));
    assert_eq!(buffer[error].fg, Color::Rgb(255, 107, 122));
}

#[test]
fn output_log_manual_scroll_survives_redraw_until_next_execution() {
    let mut app = fixture();
    app.active_console_mut().result_view = ResultView::Output;
    app.focus = Focus::Editor;
    append_output_via_public_actions(&mut app, 14);
    app.update(Action::QueryFailed {
        tab_id: app.active_console().id,
        generation: app.active_console().generation,
        connection: app.connection.active_identity().unwrap(),
        message: "TAIL-MARKER-42".into(),
    });

    let (_, state) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (session_id, viewport) = state.output_viewport.expect("output viewport");
    app.update(Action::OutputViewportChanged {
        session_id,
        viewport,
    });

    let scroll_rows = -(viewport.height as isize + 2);
    app.update(Action::EditorScrollBy {
        session_id,
        rows: scroll_rows,
        columns: 0,
    });
    let (scrolled, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    assert!(
        find_text_cell(&scrolled, "TAIL-MARKER-42").is_none(),
        "marker must leave the viewport after manual scroll"
    );
    let (redrawn, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    assert!(
        find_text_cell(&redrawn, "TAIL-MARKER-42").is_none(),
        "redraw without a new log must not yank back to the tail"
    );

    app.update(Action::QueryFailed {
        tab_id: app.active_console().id,
        generation: app.active_console().generation,
        connection: app.connection.active_identity().unwrap(),
        message: "FINAL-MARKER-7".into(),
    });
    let (fresh, state2) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    assert!(
        find_text_cell(&fresh, "FINAL-MARKER-7").is_some(),
        "a new log must show the tail on the next draw"
    );
    let (session_id2, viewport2) = state2.output_viewport.expect("output viewport");
    assert_eq!(session_id2, session_id);
    app.update(Action::OutputViewportChanged {
        session_id: session_id2,
        viewport: viewport2,
    });
    let (settled, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    assert!(find_text_cell(&settled, "FINAL-MARKER-7").is_some());
}

fn record_view_field_background(app: &App, field: &str) -> Color {
    let width = 100;
    let height = 30;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, app, &mut state))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let mut in_record_view = false;
    for y in 0..height {
        let line = (0..width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>();
        in_record_view |= line.contains("RECORD VIEW");
        if in_record_view && let Some(x) = line.find(field) {
            return buffer[(x as u16, y)].bg;
        }
    }
    panic!("field {field:?} was not rendered");
}

fn render_with_state(app: &App, width: u16, height: u16) -> (String, UiState) {
    render_with_icons(app, width, height, IconSet::default())
}

fn render_with_icons(app: &App, width: u16, height: u16, icons: IconSet) -> (String, UiState) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state_using_icons(frame, app, &mut state, icons))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let mut output = String::new();
    for y in 0..height {
        for x in 0..width {
            output.push_str(buffer[(x, y)].symbol());
        }
        output.push('\n');
    }
    (output, state)
}

fn render_buffer(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state_using_icons(frame, app, &mut state, IconSet::default()))
        .unwrap();
    terminal.backend().buffer().clone()
}

#[test]
fn other_profiles_group_is_rendered_as_muted_secondary_content_without_an_icon() {
    let current = import_connection_url("sqlite::memory:", Some("current"))
        .unwrap()
        .profile;
    let other = import_connection_url("sqlite::memory:", Some("other"))
        .unwrap()
        .profile;
    let other_id = other.id;
    let mut app = App::new(vec![current, other]);
    app.explorer
        .normalized
        .profiles
        .get_mut(&other_id)
        .unwrap()
        .placement = ProfilePlacement::OtherProject;
    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (x, y) = find_text_cell(&buffer, "others").expect("others group");
    let line = (0..100)
        .map(|column| buffer[(column, y)].symbol())
        .collect::<String>();

    assert!(!line.contains("OTHERS"));
    assert!(!line.contains("· others"));
    assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));
    assert!(!buffer[(x, y)].modifier.contains(Modifier::BOLD));
}

#[test]
fn startup_selection_is_visible_on_the_first_explorer_row() {
    let hidden = import_connection_url("sqlite::memory:", Some("hidden"))
        .unwrap()
        .profile;
    let first = import_connection_url("sqlite::memory:", Some("first"))
        .unwrap()
        .profile;
    let second = import_connection_url("sqlite::memory:", Some("second"))
        .unwrap()
        .profile;
    let hidden_id = hidden.id;
    let first_id = first.id;
    let mut app = App::new(vec![hidden, first, second]);
    app.explorer
        .normalized
        .profiles
        .get_mut(&hidden_id)
        .unwrap()
        .placement = ProfilePlacement::OtherProject;
    app.reveal_startup_profile(None);

    let (buffer, _) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));
    let (first_x, first_y) = find_text_cell(&buffer, "first").expect("first profile");
    let (second_x, second_y) = find_text_cell(&buffer, "second").expect("second profile");

    assert_eq!(
        app.explorer.selected_id(),
        Some(&ExplorerNodeId::Profile(first_id))
    );
    assert!(buffer[(first_x, first_y)].modifier.contains(Modifier::BOLD));
    assert!(
        !buffer[(second_x, second_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert_ne!(first_y, second_y);
}

#[test]
fn empty_startup_row_remains_selected_and_clickable() {
    let mut app = App::new(Vec::new());
    app.reveal_startup_profile(None);
    let (_, state) = render_buffer_with_icons(&app, 100, 24, IconSet::new(IconMode::Ascii));

    assert_eq!(
        app.explorer.selected_id(),
        Some(&ExplorerNodeId::EmptyProfiles)
    );
    assert!(
        state.hit_regions.iter().any(|region| {
            region.target == HitTarget::ExplorerRow(ExplorerNodeId::EmptyProfiles)
        })
    );
}

#[test]
fn pending_prefix_opens_floating_shortcut_window() {
    let mut app = fixture();
    app.focus = Focus::Explorer;
    let mut keymap = lazydb::input::keymap::Keymap::default();
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &app),
        None
    );
    let now = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let sequence = keymap.sequence_state(&app, now).unwrap();
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| {
            ui::render_with_state_using_icons_and_sequence(
                frame,
                &app,
                &mut state,
                IconSet::default(),
                Some(&sequence),
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let output = (0..36)
        .flat_map(|y| (0..120).map(move |x| buffer[(x, y)].symbol()))
        .collect::<String>();
    assert!(output.contains("Space  Arrows select  Enter run  Esc/Ctrl-C cancel"));
    assert!(output.contains("focus Explorer"));
}

#[test]
fn counted_pending_prefix_keeps_count_in_footer_label() {
    let mut app = fixture();
    app.focus = Focus::Results;
    let mut keymap = lazydb::input::keymap::Keymap::default();
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE), &app),
        None
    );
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE), &app),
        None
    );
    assert_eq!(
        keymap.map(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            &app
        ),
        None
    );
    let sequence = keymap
        .sequence_state(&app, std::time::Instant::now())
        .unwrap();
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| {
            ui::render_with_state_using_icons_and_sequence(
                frame,
                &app,
                &mut state,
                IconSet::default(),
                Some(&sequence),
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let output = (0..36)
        .flat_map(|y| (0..120).map(move |x| buffer[(x, y)].symbol()))
        .collect::<String>();
    assert!(output.contains("10 Ctrl-w"));
    assert!(output.contains("Arrows select"));
    assert!(output.contains("Enter run"));
}

#[test]
fn configured_pane_prefix_renders_its_candidate() {
    let mut app = App::new(Vec::new());
    app.focus = Focus::Explorer;
    let mut config = lazydb::config::AppConfig::default();
    config
        .keybindings
        .panes
        .insert("focus-pane-right".into(), vec!["Alt+x h".into()]);
    let bindings = config.keybindings.key_bindings().unwrap();
    let mut keymap = lazydb::input::keymap::Keymap::with_sequence_timeout_and_bindings(
        std::time::Duration::from_millis(750),
        bindings,
    );
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT), &app),
        None
    );
    let sequence = keymap
        .sequence_state(&app, std::time::Instant::now())
        .unwrap();
    assert!(
        sequence
            .candidates
            .iter()
            .any(|(command, suffix)| { command == "focus-pane-right" && suffix == "h" })
    );
}

#[test]
fn profile_group_delete_highlight_follows_keyboard_focus() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::ProfileGroup(ProfileGroupOverlay::DeleteConfirm {
        group_id: uuid::Uuid::from_u128(99),
        member_count: 0,
        cancel_selected: false,
        busy: false,
    }));
    let (before, state) = render_buffer_with_state(&app, 100, 30, UiState::new());
    let confirm = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::ProfileGroupConfirm)
        .unwrap()
        .area;
    let cancel = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::ProfileGroupCancel)
        .unwrap()
        .area;
    let selected_background = before[(confirm.x, confirm.y)].bg;
    assert_ne!(selected_background, before[(cancel.x, cancel.y)].bg);

    app.update(Action::ToggleProfileGroupDeleteFocus);
    let (after, _) = render_buffer_with_state(&app, 100, 30, UiState::new());
    assert_eq!(selected_background, after[(cancel.x, cancel.y)].bg);
    assert_ne!(selected_background, after[(confirm.x, confirm.y)].bg);
}

/// Manual measurement only; run with `--release --ignored --nocapture`.
#[test]
#[ignore = "performance measurement, not a CI gate"]
fn explorer_redraw_timing_for_expanded_tables() {
    use std::time::{Duration, Instant};

    fn percentile(samples: &[Duration], percentile: usize) -> Duration {
        let mut sorted = samples.to_vec();
        sorted.sort();
        sorted[(sorted.len() * percentile / 100).min(sorted.len() - 1)]
    }

    let profile = import_connection_url(":memory:", Some("catalog-perf-ui"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.focus = Focus::Explorer;
    app.connection.profile_id = Some(profile.id);
    app.connection.generation = 1;
    app.connection.status = ConnectionStatus::Connected;

    let database = CatalogEntry::database(
        CatalogId::new(profile.id, CatalogKind::Database, ["app"]),
        QualifiedName {
            database: Some("app".into()),
            schema: None,
            object: "app".into(),
        },
        "database",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let schema = CatalogEntry::schema(
        CatalogId::new(profile.id, CatalogKind::Schema, ["app", "public"]),
        database.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "public".into(),
        },
        "schema",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let mut entries = vec![database.clone(), schema.clone()];
    for index in 0..956 {
        let name = format!("perf_table_{index:04}");
        entries.push(
            CatalogEntry::relation(
                CatalogId::new(profile.id, CatalogKind::Table, [name.as_str()]),
                schema.id.clone(),
                QualifiedName {
                    database: Some("app".into()),
                    schema: Some("public".into()),
                    object: name,
                },
                "table",
                OptionalMetadata::Supported(None),
                false,
            )
            .unwrap(),
        );
    }
    {
        let state = app
            .explorer
            .normalized
            .profiles
            .get_mut(&profile.id)
            .unwrap();
        state.catalog.insert_subtree(entries).unwrap();
        state
            .catalog
            .set_group_state(
                &schema.id,
                ObjectGroup::Tables,
                CatalogGroupState {
                    count: CatalogCount::Exact(956),
                    completeness: CatalogCompleteness::Complete,
                },
            )
            .unwrap();
    }
    app.explorer.normalized.expanded.extend([
        ExplorerNodeId::Profile(profile.id),
        ExplorerNodeId::Catalog(database.id.clone()),
        ExplorerNodeId::Catalog(schema.id.clone()),
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    ]);
    app.explorer.normalized.viewport_height = 30;
    app.explorer.rebuild_projection(profile.id);

    for _ in 0..20 {
        let _ = render_buffer_with_state(&app, 120, 40, UiState::new());
    }

    let mut draw_samples = Vec::with_capacity(300);
    for _ in 0..300 {
        let start = Instant::now();
        let _ = render_buffer_with_state(&app, 120, 40, UiState::new());
        draw_samples.push(start.elapsed());
    }

    let mut move_draw_samples = Vec::with_capacity(300);
    for _ in 0..300 {
        let start = Instant::now();
        app.explorer.move_selection(1);
        let _ = render_buffer_with_state(&app, 120, 40, UiState::new());
        move_draw_samples.push(start.elapsed());
        app.explorer.move_selection(-1);
    }

    println!(
        "tables=956 draw p50={:?} p95={:?} move+draw p50={:?} p95={:?}",
        percentile(&draw_samples, 50),
        percentile(&draw_samples, 95),
        percentile(&move_draw_samples, 50),
        percentile(&move_draw_samples, 95),
    );
}

fn render_buffer_with_icons(
    app: &App,
    width: u16,
    height: u16,
    icons: IconSet,
) -> (ratatui::buffer::Buffer, UiState) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state_using_icons(frame, app, &mut state, icons))
        .unwrap();
    (terminal.backend().buffer().clone(), state)
}

fn render_buffer_with_state(
    app: &App,
    width: u16,
    height: u16,
    mut state: UiState,
) -> (ratatui::buffer::Buffer, UiState) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| ui::render_with_state_using_icons(frame, app, &mut state, IconSet::default()))
        .unwrap();
    (terminal.backend().buffer().clone(), state)
}

fn find_ascii_cells(buffer: &ratatui::buffer::Buffer, y: u16, text: &str) -> Option<u16> {
    let width = buffer.area.width;
    (0..width).find(|start| {
        text.chars().enumerate().all(|(offset, character)| {
            let x = start.saturating_add(offset as u16);
            x < width && buffer[(x, y)].symbol() == character.to_string()
        })
    })
}

fn find_text_cell(buffer: &ratatui::buffer::Buffer, text: &str) -> Option<(u16, u16)> {
    (0..buffer.area.height).find_map(|y| find_ascii_cells(buffer, y, text).map(|x| (x, y)))
}

fn find_text_cell_on_line(
    buffer: &ratatui::buffer::Buffer,
    text: &str,
    line_marker: &str,
) -> Option<(u16, u16)> {
    (0..buffer.area.height).find_map(|y| {
        let line = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>();
        line.contains(line_marker)
            .then(|| find_ascii_cells(buffer, y, text).map(|x| (x, y)))
            .flatten()
    })
}

fn completion_app(sql: &str, replace: TextRange, label: &str) -> App {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.update(Action::ReplaceEditor(String::new()));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('i'),
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorPaste(sql.into()));
    app.active_console_mut().completion = Some(CompletionPopup {
        candidates: vec![CompletionCandidate {
            label: label.into(),
            insert_text: label.into(),
            kind: CompletionKind::Table,
            detail: Some("(main)".into()),
            replace,
            score: CompletionScore {
                context: 3,
                name_match: 2,
                schema: 1,
            },
        }],
        selected: 0,
    });
    app
}

fn completion_app_with_details(sql: &str, replace: TextRange, rows: &[(&str, &str)]) -> App {
    let mut app = completion_app(sql, replace, rows[0].0);
    app.active_console_mut().completion = Some(CompletionPopup {
        candidates: rows
            .iter()
            .map(|(label, detail)| CompletionCandidate {
                label: (*label).into(),
                insert_text: (*label).into(),
                kind: CompletionKind::Column,
                detail: (!detail.is_empty()).then(|| (*detail).to_owned()),
                replace,
                score: CompletionScore {
                    context: 3,
                    name_match: 2,
                    schema: 1,
                },
            })
            .collect(),
        selected: 0,
    });
    app
}

#[test]
fn workspace_tabs_use_content_icons_instead_of_sequence_numbers() {
    let mut app = fixture();
    app.active_console_mut().name = "console_1".into();
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));

    let output = render_with_icons(&app, 120, 30, IconSet::new(IconMode::Ascii)).0;

    assert!(output.contains("SQ console_1"), "{output}");
    assert!(output.contains("TB users"), "{output}");
    assert!(!output.contains("01 console_1"), "{output}");
    assert!(!output.contains("02 users"), "{output}");
}

#[test]
fn sql_tab_icon_prefers_its_bound_profile_over_the_active_connection() {
    let postgres = import_connection_url("postgres://localhost/app", Some("postgres"))
        .unwrap()
        .profile;
    let mut app = fixture();
    app.profiles.push(postgres.clone());
    app.active_console_mut().name = "console_1".into();
    app.active_console_mut().execution_target = Some(ExecutionTarget::from_profile(&postgres));

    let output = render_with_icons(&app, 120, 30, IconSet::new(IconMode::Ascii)).0;

    assert!(output.contains("PG console_1"), "{output}");
    assert!(!output.contains("SQ console_1"), "{output}");
}

#[test]
fn explorer_uses_selected_icon_mode() {
    let app = fixture();

    let nerd = render_with_icons(&app, 120, 36, IconSet::new(IconMode::NerdFont)).0;
    assert!(nerd.contains(nerd_font_symbols::dev::DEV_SQLITE), "{nerd}");

    let unicode = render_with_icons(&app, 120, 36, IconSet::new(IconMode::Unicode)).0;
    assert!(unicode.contains("SQ "), "{unicode}");

    let ascii = render_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii)).0;
    assert!(ascii.contains("SQ "), "{ascii}");
}

#[test]
fn active_profile_explorer_renders_normalized_group_permission_and_load_more_rows() {
    let profile = import_connection_url(":memory:", Some("catalog-ui"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.connection.profile_id = Some(profile.id);
    app.connection.generation = 1;
    app.connection.status = ConnectionStatus::Connected;
    let database = CatalogEntry::database(
        CatalogId::new(profile.id, CatalogKind::Database, ["app"]),
        QualifiedName {
            database: Some("app".into()),
            schema: None,
            object: "app".into(),
        },
        "database",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let schema = CatalogEntry::schema(
        CatalogId::new(profile.id, CatalogKind::Schema, ["app", "public"]),
        database.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "public".into(),
        },
        "schema",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let owner = ExplorerOwnerId::Group {
        parent: schema.id.clone(),
        group: ObjectGroup::Tables,
    };
    let state = app
        .explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap();
    state
        .catalog
        .insert_subtree(vec![database.clone(), schema.clone()])
        .unwrap();
    state
        .catalog
        .set_group_state(
            &schema.id,
            ObjectGroup::Tables,
            CatalogGroupState {
                count: CatalogCount::Exact(2),
                completeness: lazydb::db::catalog::CatalogCompleteness::Partial,
            },
        )
        .unwrap();
    state.load_states.insert(
        owner.clone(),
        ExplorerLoadState::PermissionDenied { request_id: 4 },
    );
    state
        .load_errors
        .insert(owner.clone(), "permission denied".into());
    app.explorer.normalized.expanded.extend([
        ExplorerNodeId::Catalog(database.id),
        ExplorerNodeId::Catalog(schema.id.clone()),
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
    ]);
    app.explorer.rebuild_projection(profile.id);
    let permission = render(&app, 120, 36);
    assert!(permission.contains("Tables"));
    assert!(permission.contains("Permission"), "{permission}");

    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .load_states
        .insert(
            owner,
            ExplorerLoadState::Loaded {
                next_cursor: Some(CatalogCursor::from_keyset("users", "users").unwrap()),
            },
        );
    app.explorer.rebuild_projection(profile.id);
    let load_more = render(&app, 120, 36);
    assert!(load_more.contains("Load more..."));
}

#[test]
fn explorer_find_keeps_group_counts_and_column_metadata_visible() {
    let profile = import_connection_url(":memory:", Some("catalog-search-ui"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.focus = Focus::Explorer;
    app.connection.profile_id = Some(profile.id);
    app.connection.generation = 1;
    app.connection.status = ConnectionStatus::Connected;

    let database_id = CatalogId::new(profile.id, CatalogKind::Database, ["app"]);
    let database = CatalogEntry::database(
        CatalogId::new(profile.id, CatalogKind::Database, ["app"]),
        QualifiedName {
            database: Some("app".into()),
            schema: None,
            object: "app".into(),
        },
        "database",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let schema = CatalogEntry::schema(
        CatalogId::new(profile.id, CatalogKind::Schema, ["app", "public"]),
        database.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "public".into(),
        },
        "schema",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let table = CatalogEntry::relation(
        CatalogId::new(profile.id, CatalogKind::Table, ["users"]),
        schema.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "users".into(),
        },
        "table",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    let column = CatalogEntry::relation_child(
        CatalogId::new(profile.id, CatalogKind::Column, ["users", "id"]),
        table.id.clone(),
        QualifiedName {
            database: Some("app".into()),
            schema: Some("public".into()),
            object: "id".into(),
        },
        "column",
        OptionalMetadata::Unsupported,
        CatalogMetadata::Column(ColumnMetadata::new(1, "bigint", false)),
    )
    .unwrap();
    let profile_state = app
        .explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap();
    profile_state
        .catalog
        .insert_subtree(vec![database, schema.clone(), table, column])
        .unwrap();
    profile_state
        .catalog
        .set_group_state(
            &schema.id,
            ObjectGroup::Tables,
            CatalogGroupState {
                count: CatalogCount::Exact(2),
                completeness: CatalogCompleteness::Complete,
            },
        )
        .unwrap();
    app.explorer.normalized.expanded.extend([
        ExplorerNodeId::Profile(profile.id),
        ExplorerNodeId::Catalog(database_id.clone()),
        ExplorerNodeId::Catalog(schema.id.clone()),
        ExplorerNodeId::Group {
            parent: schema.id.clone(),
            group: ObjectGroup::Tables,
        },
        ExplorerNodeId::Catalog(CatalogId::new(profile.id, CatalogKind::Table, ["users"])),
    ]);
    app.explorer.rebuild_projection(profile.id);
    app.update(Action::ExplorerFindOpen);
    app.update(Action::ExplorerFindInsert('u'));
    let output = render(&app, 120, 36);

    assert!(output.contains("Tables  2"), "{output}");
    assert!(output.contains("users"), "{output}");
    assert!(output.contains("id  bigint"), "{output}");

    let table_group = ExplorerNodeId::Group {
        parent: schema.id.clone(),
        group: ObjectGroup::Tables,
    };
    let group_line = |output: &str| {
        output
            .lines()
            .find(|line| line.contains("Tables"))
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("Tables group row not rendered:\n{output}"))
    };
    let set_count_and_render = |app: &mut App, count: CatalogCount, expanded: bool| {
        let profile_state = app
            .explorer
            .normalized
            .profiles
            .get_mut(&profile.id)
            .unwrap();
        profile_state
            .catalog
            .set_group_state(
                &schema.id,
                ObjectGroup::Tables,
                CatalogGroupState {
                    count,
                    completeness: CatalogCompleteness::Complete,
                },
            )
            .unwrap();
        if expanded {
            app.explorer.normalized.expanded.insert(table_group.clone());
        } else {
            app.explorer.normalized.expanded.remove(&table_group);
        }
        app.explorer.normalized.selected = Some(table_group.clone());
        app.explorer.rebuild_projection(profile.id);
        render(app, 120, 36)
    };

    for (count, expected) in [
        (CatalogCount::Exact(128), "Tables  128"),
        (CatalogCount::Exact(0), "Tables  0"),
        (CatalogCount::AtLeast(128), "Tables  128+"),
    ] {
        let expanded = set_count_and_render(&mut app, count, true);
        assert!(group_line(&expanded).contains(expected), "{expanded}");

        let collapsed = set_count_and_render(&mut app, count, false);
        assert!(group_line(&collapsed).contains(expected), "{collapsed}");
    }

    let unknown = set_count_and_render(&mut app, CatalogCount::Unknown, true);
    let unknown_line = group_line(&unknown);
    assert!(unknown_line.contains("Tables"), "{unknown}");
    assert!(
        !unknown_line
            .chars()
            .any(|character| character.is_ascii_digit()),
        "{unknown}"
    );
}

#[test]
fn explorer_find_preserves_profile_row_icon_and_styles() {
    let mut app = fixture();
    app.focus = Focus::Explorer;
    // The same name also appears in the tab title. Restrict the comparison
    // to the profile row, not the panel border on the title line.
    let profile_row = |app: &App| {
        let (buffer, state) = render_buffer_with_icons(app, 120, 36, IconSet::new(IconMode::Ascii));
        let y = state
            .hit_regions
            .iter()
            .find(|r| matches!(r.target, HitTarget::ExplorerRow(ExplorerNodeId::Profile(_))))
            .unwrap()
            .area
            .y;
        let x = find_ascii_cells(&buffer, y, "orbital-lab").unwrap();
        (buffer, x, y)
    };
    let (normal, normal_label_x, normal_y) = profile_row(&app);

    app.update(Action::ExplorerFindOpen);
    // Match the profile itself, keeping its selection state unchanged.
    app.update(Action::ExplorerFindInsert('b'));
    let (search, search_label_x, search_y) = profile_row(&app);
    assert_eq!(normal_label_x, search_label_x);

    for x in 0..normal_label_x {
        let normal_cell = &normal[(x, normal_y)];
        let search_cell = &search[(x, search_y)];
        assert_eq!(normal_cell.symbol(), search_cell.symbol(), "column {x}");
        assert_eq!(normal_cell.fg, search_cell.fg, "column {x}");
        assert_eq!(normal_cell.bg, search_cell.bg, "column {x}");
        assert_eq!(normal_cell.modifier, search_cell.modifier, "column {x}");
    }
}

#[test]
fn explorer_find_shows_phase_specific_navigation_hint() {
    let mut app = fixture();
    app.focus = Focus::Explorer;
    app.update(Action::ExplorerFindOpen);
    app.update(Action::ExplorerFindInsert('u'));
    let (editing, _) = render_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    assert!(editing.contains("Enter confirm  Esc cancel"), "{editing}");
    assert!(!editing.contains("n/N next/prev"), "{editing}");

    app.update(Action::ExplorerFindConfirm);
    let (confirmed, _) = render_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    assert!(
        confirmed.contains("n/N next/prev  Esc close"),
        "{confirmed}"
    );
}

#[test]
fn explorer_width_is_adaptive_and_clamped_in_split_layouts() {
    let app = fixture();
    for (width, expected) in [(120, 40), (180, 56), (300, 56)] {
        let (_, state) = render_with_state(&app, width, 36);
        let explorer = state
            .hit_regions
            .iter()
            .find(|region| region.target == HitTarget::Focus(Focus::Explorer))
            .unwrap();
        assert_eq!(explorer.area.width, expected);
    }
}

#[test]
fn explorer_scrolling_keeps_wide_comments_out_of_the_scrollbar() {
    let mut app = ready_relation_ddl_fixture();
    app.focus = Focus::Explorer;
    let id = app.profiles[0].id;
    let catalog = &mut app
        .explorer
        .normalized
        .profiles
        .get_mut(&id)
        .unwrap()
        .catalog;
    for i in 0..36 {
        let name = format!("db{i:02}");
        // Alternate which half of a wide character would land on the last column.
        let comment = match i % 3 {
            0 => "界".repeat(20),
            1 => format!("a{}", "界".repeat(20)),
            _ => "short".to_owned(),
        };
        let entry = CatalogEntry::database(
            CatalogId::new(id, CatalogKind::Database, [name.as_str()]),
            QualifiedName {
                database: Some(name.clone()),
                schema: None,
                object: name,
            },
            "database",
            OptionalMetadata::Supported(Some(comment)),
            true,
        )
        .unwrap();
        catalog.insert(entry).unwrap();
    }
    app.explorer
        .normalized
        .expanded
        .insert(ExplorerNodeId::Profile(id));
    app.explorer.rebuild_projection(id);

    let (full, state) = render_buffer_with_icons(&app, 120, 50, IconSet::default());
    let (_, y) = find_text_cell(&full, "db00").unwrap();
    let x = state.pane_layout.explorer_width.unwrap() - 2;
    assert_eq!(full[(x - 1, y)].symbol(), "界");
    assert!(matches!(
        state.target_at(x, y),
        Some(HitTarget::ExplorerRow(_))
    ));

    for actions in [
        vec![],
        vec![Action::ExplorerFindOpen, Action::ExplorerFindInsert('d')],
        vec![
            Action::ExplorerSearchOpen,
            Action::ExplorerSearchInsert('d'),
        ],
    ] {
        for action in actions {
            app.update(action);
        }
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let mut state = UiState::new();
        for offset in [0, 3, 4, 5, 0] {
            app.update(Action::ExplorerSetScrollOffset(offset));
            terminal
                .draw(|frame| ui::render_with_state(frame, &app, &mut state))
                .unwrap();
            app.update(Action::ExplorerViewportChanged(
                state.explorer_viewport_rows.unwrap(),
            ));
            let (start, len) = state
                .hit_regions
                .iter()
                .find_map(|region| match region.target {
                    HitTarget::ExplorerScrollbarThumb {
                        track_start,
                        track_length,
                        ..
                    } => Some((track_start, track_length)),
                    _ => None,
                })
                .expect("scrollable Explorer");
            // The frame can contain a rail symbol that the terminal diff skipped.
            let screen = terminal.backend().buffer();
            for y in start..start + len {
                assert!(
                    matches!(screen[(x, y)].symbol(), "│" | "┃"),
                    "offset {offset}, row {y}"
                );
                assert_eq!(screen[(x + 1, y)].symbol(), "│");
            }
            assert!(
                state
                    .hit_regions
                    .iter()
                    .filter(|region| matches!(
                        region.target,
                        HitTarget::ExplorerRow(_) | HitTarget::ExplorerToggle(_)
                    ))
                    .all(|region| region.area.right() <= x)
            );
        }
    }
}

#[test]
fn explorer_hostile_metadata_is_sanitized_and_name_type_stay_first() {
    let profile = import_connection_url("sqlite::memory:", Some("safe\x1b[31m-name"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.focus = Focus::Explorer;
    app.connection.profile_id = Some(profile.id);
    app.connection.status = ConnectionStatus::Connected;
    let database = CatalogEntry::database(
        CatalogId::new(profile.id, CatalogKind::Database, ["db\x1b[31m"]),
        QualifiedName {
            database: Some("db\x1b[31m".into()),
            schema: None,
            object: "db\x1b[31m".into(),
        },
        "db\x1b[31m",
        OptionalMetadata::Supported(Some("comment\x1b[2J".into())),
        true,
    )
    .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog
        .insert(database)
        .unwrap();
    app.explorer
        .normalized
        .expanded
        .insert(ExplorerNodeId::Profile(profile.id));
    app.explorer.rebuild_projection(profile.id);
    for (width, height) in [(80, 24), (120, 36), (180, 50)] {
        let output = render(&app, width, height);
        assert!(!output.contains('\x1b'));
        assert!(output.contains("safe<ESC>[31m-name"));
        assert!(output.contains("db<ESC>[31m"));
    }
}

#[test]
fn relation_hostile_title_is_sanitized_in_placeholder() {
    let mut app = App::new(Vec::new());
    let raw_title = "users\x1b[31m\x07";
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new(raw_title)));
    app.active_tab = 1;
    app.focus = Focus::Results;
    assert_eq!(app.tabs[1].title(), raw_title);

    let output = render(&app, 80, 24);

    assert!(!output.contains('\x1b'));
    assert!(output.contains("users<ESC>[31m<0x07>"));
}

#[test]
fn relation_title_is_bounded_in_workspace_tab_bar() {
    let mut app = App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new(format!(
            "{}END",
            "x".repeat(200)
        ))));
    app.active_tab = 1;
    let output = render(&app, 120, 36);
    assert!(!output.contains(&"x".repeat(200)));
    let tab_bar = output.lines().next().unwrap();
    assert!(
        tab_bar.contains("…") && tab_bar.contains("END @Invalid target"),
        "{tab_bar}"
    );
    assert!(!tab_bar.contains(&"x".repeat(48)));
}

#[test]
fn relation_tabs_qualify_only_conflicting_names_in_the_same_profile() {
    let profile = import_connection_url("postgres://localhost/store", Some("shop"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.focus = Focus::Results;
    let table = |database: &str, schema: &str| {
        let mut tab = RelationTab::new("orders");
        tab.descriptor.key.profile_id = profile.id;
        tab.descriptor.qualified_name.database = Some(database.into());
        tab.descriptor.qualified_name.schema = Some(schema.into());
        WorkspaceTab::Relation(tab)
    };
    app.tabs = vec![table("store", "east"), table("store", "west")];
    app.active_tab = 1;
    let tabs = |app: &App| render(app, 160, 40).lines().next().unwrap().to_owned();
    let labels = tabs(&app);
    assert!(
        labels.contains("east.orders @shop") && labels.contains("west.orders @shop"),
        "{labels}"
    );
    assert!(!labels.contains("store."), "{labels}");
    app.tabs[1] = table("archive", "east");
    let labels = tabs(&app);
    assert!(
        labels.contains("store.orders @shop") && labels.contains("archive.orders @shop"),
        "{labels}"
    );
    app.tabs.pop();
    app.active_tab = 0;
    let labels = tabs(&app);
    assert!(
        labels.contains("orders @shop") && !labels.contains(".orders"),
        "{labels}"
    );
    assert_eq!(app.tabs[0].title(), "orders");
}

#[test]
fn long_target_headers_preserve_permissions_suffix_and_hit_regions_in_plain_mode() {
    let mut profile = import_connection_url("mysql://localhost/invoices", Some("billing"))
        .unwrap()
        .profile;
    profile.name = format!("HK-{}-09", "结算中心".repeat(15));
    profile.environment = Environment::Production;
    profile.read_only = true;
    let mut app = App::new(vec![profile.clone()]);
    app.update(Action::NewConsole);
    app.focus = Focus::Editor;
    app.active_console_mut().execution_target = Some(ExecutionTarget::from_profile(&profile));
    app.active_console_mut().name = format!("{}END", "核对".repeat(25));
    let mut relation = RelationTab::new("orders");
    relation.descriptor.key.profile_id = profile.id;
    relation.descriptor.qualified_name.database = Some("invoices".into());
    relation.descriptor.qualified_name.schema = Some("invoices".into());
    app.tabs.push(WorkspaceTab::Relation(relation));
    for (width, height) in [(56, 20), (80, 24), (120, 30), (160, 40)] {
        for focus in [Focus::Editor, Focus::Results] {
            app.focus = focus;
            app.active_tab = app.tabs.len() - if focus == Focus::Editor { 2 } else { 1 };
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut state = UiState::new();
            terminal
                .draw(|frame| {
                    ui::render_with_state_using_icons_sequence_and_theme(
                        frame,
                        &app,
                        &mut state,
                        IconSet::new(IconMode::Ascii),
                        None,
                        Theme::for_color_mode(lazydb::cli::ColorMode::Never),
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let line = |y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            };
            let target = (0..height)
                .map(line)
                .find(|row| row.contains("[PROD] RO"))
                .expect("bound profile");
            for part in ["HK-", "…", "-09", "invoices"] {
                assert!(target.contains(part), "{width} missing {part}: {target}");
            }
            assert!(
                !target.contains("invoices.invoices") && !target.contains('#'),
                "{target}"
            );
            if focus == Focus::Results {
                assert!(target.contains("TX IDLE"), "{target}");
            } else {
                assert!(target.contains("OFFLINE"), "{target}");
                assert!(line(0).contains("END @HK-"), "{}", line(0));
                let region = state
                    .hit_regions
                    .iter()
                    .find(|region| region.target == HitTarget::EditorExecutionTarget)
                    .unwrap()
                    .area;
                assert!(
                    find_ascii_cells(buffer, region.y, "invoices")
                        .is_some_and(|x| x >= region.x && x + 8 <= region.right())
                );
                assert_eq!(
                    map_mouse(
                        MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column: region.x + 2,
                            row: region.y,
                            modifiers: KeyModifiers::NONE
                        },
                        &state,
                        &app
                    ),
                    Some(Action::OpenTargetSelector)
                );
            }
            let active = app.tabs[app.active_tab].id();
            let close = state
                .hit_regions
                .iter()
                .find(|region| region.target == HitTarget::CloseTab(active))
                .unwrap()
                .area;
            assert_eq!(buffer[(close.x, close.y)].symbol(), "x", "{}", line(0));
        }
    }
}

#[test]
fn duplicate_connection_labels_survive_narrow_relation_headers() {
    let profiles = [1, 2].map(|suffix| {
        let mut profile = import_connection_url(":memory:", Some("shared"))
            .unwrap()
            .profile;
        profile.id = uuid::Uuid::from_u128(suffix);
        profile
    });
    let mut app = App::new(profiles.to_vec());
    app.tabs = profiles
        .iter()
        .map(|profile| {
            let mut tab = RelationTab::new("orders");
            tab.descriptor.key.profile_id = profile.id;
            WorkspaceTab::Relation(tab)
        })
        .collect();
    app.focus = Focus::Results;
    for index in 0..2 {
        app.active_tab = index;
        let text = render(&app, 56, 20);
        let label = format!("#00000000-{}", index + 1);
        assert!(text.lines().next().unwrap().contains(&label), "{text}");
        assert!(
            text.lines()
                .any(|row| row.contains("TX IDLE") && row.contains(&label)),
            "{text}"
        );
    }
}

#[test]
fn relation_loading_with_previous_snapshot_keeps_data_visible_and_exposes_cancel() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.data = lazydb::model::relation::RelationLoad::Loading {
        request: lazydb::model::relation::RelationRequest {
            tab_id: relation.id,
            console_id: uuid::Uuid::new_v4(),
            tab_generation: relation.generation,
            request_id: 1,
            connection: lazydb::identity::ConnectionIdentity {
                profile_id: uuid::Uuid::nil(),
                generation: 0,
            },
            relation: relation.descriptor.key.clone(),
            kind: lazydb::model::relation::RelationRequestKind::Preview,
            scope: lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
            options: lazydb::model::relation::RelationPreviewOptions::default(),
            page: lazydb::model::pagination::PageRequest::first(
                lazydb::model::pagination::PageSize::default(),
            ),
        },
        previous: Some(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT previous".into(),
                result: app.active_console().outcome.clone().unwrap(),
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: uuid::Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        )),
    };
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;
    let (output, state) = render_with_state(&app, 120, 36);
    assert!(output.contains("RELATION DATA"), "{output}");
    assert!(output.contains("Refreshing relation data"), "{output}");
    assert!(output.contains("showing previous snapshot"), "{output}");
    assert!(output.contains("Ada"), "{output}");
    assert_eq!(state.grid_viewport.unwrap().tab_id, app.tabs[1].id());
}

#[test]
fn relation_footer_does_not_overlap_data_or_pagination_targets() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT id, name, active FROM users".into(),
                result: app.active_console().outcome.clone().unwrap(),
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: uuid::Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        ));
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;

    let (_, state) = render_with_state(&app, 120, 36);
    let footer = state
        .hit_regions
        .iter()
        .find_map(|region| match region.target {
            HitTarget::OpenTextDetail(_) => Some(region.area),
            _ => None,
        })
        .expect("relation SQL footer");
    for region in &state.hit_regions {
        if matches!(region.target, HitTarget::ResultCell { .. })
            || matches!(
                region.target,
                HitTarget::RelationFirstPage
                    | HitTarget::RelationPreviousPage
                    | HitTarget::RelationPageSize
                    | HitTarget::RelationNextPage
                    | HitTarget::RelationLastPage
            )
        {
            assert!(
                !footer.intersects(region.area),
                "{footer:?} intersects {:?}",
                region.area
            );
        }
    }
}

#[test]
fn sql_result_edit_uses_the_cell_modal_and_only_exposes_update_shortcuts() {
    use lazydb::{
        db::{
            mutation::MetadataFingerprint,
            query::{QueryEditColumn, QueryEditMetadata, QueryEditTable},
        },
        input::keymap::{Keymap, map_paste},
        ui::text_selection::InputSelectionTarget,
    };
    let profile = import_connection_url("postgres://localhost/app", None)
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.update(Action::NewConsole);
    app.update(Action::RequestConnect(profile_id));
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: app.connection.pending_generation.unwrap(),
        server: ServerInfo {
            kind: DatabaseKind::Postgres,
            version: "16".into(),
            database: "app".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    app.update(Action::ReplaceEditor(
        "SELECT id, name AS label FROM users".into(),
    ));
    app.update(Action::RunActiveSql);
    let mut stats = QueryStats::new(Duration::ZERO, Duration::ZERO, 1);
    stats.edit = Some(Box::new(QueryEditMetadata {
        tables: vec![QueryEditTable {
            relation: CatalogId::new(
                profile_id,
                CatalogKind::Table,
                ["app", "public", "users", "42"],
            ),
            metadata: MetadataFingerprint {
                relation: "users".into(),
                columns: vec![
                    ("id".into(), "integer".into(), false),
                    ("name".into(), "text".into(), true),
                ],
                primary_key: vec!["id".into()],
            },
            key_columns: vec![0],
        }],
        columns: vec![
            Some(QueryEditColumn {
                table: 0,
                column: 0,
                editable: false,
            }),
            Some(QueryEditColumn {
                table: 0,
                column: 1,
                editable: true,
            }),
        ],
    }));
    app.update(Action::QueryFinished {
        tab_id: app.active_console().id,
        generation: app.active_console().generation,
        connection: app.connection.active_identity().unwrap(),
        outcome: QueryOutcome {
            result_sets: vec![ResultSet {
                columns: vec![
                    ColumnMeta {
                        name: "id".into(),
                        type_name: "INT4".into(),
                    },
                    ColumnMeta {
                        name: "label".into(),
                        type_name: "TEXT".into(),
                    },
                ],
                rows: vec![vec![CellValue::Integer(42), CellValue::Text("Ada".into())]],
                affected_rows: 0,
            }],
            stats,
        },
    });
    app.focus = Focus::Results;
    let mut keys = Keymap::default();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    assert_eq!(keys.map(key(KeyCode::Backspace), &app), None);
    app.active_console_mut().grid.selected_column = 1;
    let ready = render(&app, 140, 34);
    assert!(ready.contains("EDITABLE 1/2"), "{ready}");
    assert!(ready.contains("e Edit"), "{ready}");
    assert_eq!(
        keys.map(key(KeyCode::Backspace), &app),
        Some(Action::RelationClearCell)
    );
    let select = keys.map(key(KeyCode::Char('V')), &app).unwrap();
    assert_eq!(select, Action::RelationVisualLine);
    assert!(app.update(select).is_empty());
    let selection = render(&app, 140, 34);
    assert!(
        selection.contains("1 selected") && selection.contains("> 1│"),
        "{selection}"
    );
    // A result selection grants clipboard access without enabling row writes.
    for ch in ['a', 'd', 'd', 'p'] {
        assert_eq!(keys.map(key(KeyCode::Char(ch)), &app), None);
    }
    assert!(map_paste("not a new row".into(), &app).is_empty());
    let copy = keys.map(key(KeyCode::Char('Y')), &app).unwrap();
    assert!(
        matches!(&app.update(copy)[..], [lazydb::action::Command::WriteClipboard(p)] if p.text == "42\tAda")
    );
    let cancel = keys.map(key(KeyCode::Esc), &app).unwrap();
    app.update(cancel);
    assert!(app.active_console().grid.selection_anchor.is_none());
    let edit = keys.map(key(KeyCode::Char('e')), &app).unwrap();
    assert_eq!(edit, Action::RelationEditCell);
    assert!(app.update(edit).is_empty());
    let (modal, state) = render_with_state(&app, 140, 34);
    for expected in [
        "EDIT · label",
        "public.users",
        "Column  name",
        "Enter stage",
    ] {
        assert!(modal.contains(expected), "{expected}: {modal}");
    }
    assert!(!modal.contains("Alt-D DEFAULT"));
    let input = state
        .input_selection_targets
        .iter()
        .find(|(target, _)| matches!(target, InputSelectionTarget::RelationText { column: 1, .. }))
        .unwrap()
        .1
        .area;
    let click = |column, row| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert!(map_mouse(click(3, 3), &state, &app).is_none());
    assert!(matches!(
        map_mouse(click(input.x, input.y), &state, &app),
        Some(Action::BeginMouseInputSelection { .. })
    ));
    for action in map_paste("!".into(), &app) {
        assert!(matches!(action, Action::RelationEditPaste(_)));
        assert!(app.update(action).is_empty());
    }
    let apply = keys.map(key(KeyCode::Enter), &app).unwrap();
    assert_eq!(apply, Action::RelationEditConfirm);
    assert!(app.update(apply).is_empty());
    let pending = render(&app, 140, 34);
    assert!(
        pending.contains("LOCAL 1 CHANGE  Ctrl-s Review  u Undo") && pending.contains("Ada!"),
        "{pending}"
    );
    app.update(keys.map(key(KeyCode::Char('u')), &app).unwrap());
    assert!(!render(&app, 140, 34).contains("1 CHANGE"));
    app.update(keys.map(ctrl('r'), &app).unwrap());
    assert!(render(&app, 140, 34).contains("1 CHANGE"));
    assert_eq!(
        keys.map(key(KeyCode::Char('s')), &app),
        Some(Action::FocusDataQueryInput(DataQueryInput::OrderBy))
    );
    let review = keys.map(ctrl('s'), &app).unwrap();
    assert_eq!(review, Action::OpenTransactionControl);
    assert!(app.update(review).is_empty());
    let preview = render(&app, 140, 34);
    assert!(
        preview.contains("CONSOLE  [")
            && preview.contains("UPDATE")
            && preview.contains("[ > Back ]"),
        "{preview}"
    );
    let back = keys.map(key(KeyCode::Enter), &app).unwrap();
    assert!(app.update(back).is_empty());
    assert!(app.overlay.is_none());
    let retained = render(&app, 140, 34);
    assert!(
        retained.contains("LOCAL 1 CHANGE") && retained.contains("Ada!"),
        "{retained}"
    );
}

#[test]
fn result_status_sql_refresh_row_is_removed_after_completion() {
    let mut app = fixture();
    app.active_console_mut().query_status = QueryStatus::Running;

    let (_, running_state) = render_with_state(&app, 120, 36);
    let running_cell_y = running_state
        .hit_regions
        .iter()
        .find_map(|region| match region.target {
            HitTarget::ResultCell { row: 0, .. } => Some(region.area.y),
            _ => None,
        })
        .expect("running result cell");

    app.active_console_mut().query_status = QueryStatus::Idle;
    let (_, ready_state) = render_with_state(&app, 120, 36);
    let ready_cell_y = ready_state
        .hit_regions
        .iter()
        .find_map(|region| match region.target {
            HitTarget::ResultCell { row: 0, .. } => Some(region.area.y),
            _ => None,
        })
        .expect("ready result cell");

    assert_eq!(running_cell_y, ready_cell_y + 1);
}

#[test]
fn result_status_sql_cancelled_and_failed_states_keep_previous_result_visible() {
    let mut app = fixture();
    app.active_console_mut().result_view = ResultView::Data;
    app.active_console_mut().query_status = QueryStatus::Cancelled;
    let (cancelled, cancelled_state) = render_with_state(&app, 120, 36);
    assert!(
        cancelled.contains("Query cancelled - showing previous result"),
        "{cancelled}"
    );
    assert!(cancelled.contains("Ada"), "{cancelled}");
    assert!(
        cancelled_state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::ResultCell { .. }))
    );

    app.active_console_mut().query_status = QueryStatus::Failed;
    let (failed, failed_state) = render_with_state(&app, 120, 36);
    assert!(
        failed.contains("Query failed - showing previous result"),
        "{failed}"
    );
    assert!(failed.contains("Ada"), "{failed}");
    assert!(
        failed_state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::ResultCell { .. }))
    );
}

#[test]
fn relation_status_row_is_present_only_for_non_ready_snapshots() {
    let base = fixture();
    let snapshot = lazydb::model::relation::OwnedSnapshot::new(
        lazydb::db::RelationPreview {
            sql: "SELECT id, name, active FROM users".into(),
            result: base.active_console().outcome.clone().unwrap(),
            pagination: lazydb::model::pagination::ResultPagination::from_page(
                lazydb::model::pagination::PageRequest::first(
                    lazydb::model::pagination::PageSize::default(),
                ),
                0,
            ),
            row_versions: None,
        },
        lazydb::identity::ConnectionIdentity {
            profile_id: uuid::Uuid::nil(),
            generation: 0,
        },
        lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
    );
    let request = |tab: &RelationTab| lazydb::model::relation::RelationRequest {
        tab_id: tab.id,
        console_id: uuid::Uuid::new_v4(),
        tab_generation: tab.generation,
        request_id: 1,
        connection: lazydb::identity::ConnectionIdentity {
            profile_id: uuid::Uuid::nil(),
            generation: 0,
        },
        relation: tab.descriptor.key.clone(),
        kind: lazydb::model::relation::RelationRequestKind::Preview,
        scope: lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        options: lazydb::model::relation::RelationPreviewOptions::default(),
        page: lazydb::model::pagination::PageRequest::first(
            lazydb::model::pagination::PageSize::default(),
        ),
    };
    let mut header_rows = Vec::new();
    for load in [
        lazydb::model::relation::RelationLoad::Ready(snapshot.clone()),
        lazydb::model::relation::RelationLoad::Loading {
            request: request(&RelationTab::new("users")),
            previous: Some(snapshot.clone()),
        },
        lazydb::model::relation::RelationLoad::Failed {
            message: "failed".into(),
            previous: Some(snapshot.clone()),
        },
        lazydb::model::relation::RelationLoad::Cancelled {
            previous: Some(snapshot.clone()),
        },
    ] {
        let mut app = fixture();
        let mut relation = RelationTab::new("users");
        if let lazydb::model::relation::RelationLoad::Loading { .. } = load {
            let request = request(&relation);
            relation.data = lazydb::model::relation::RelationLoad::Loading {
                request,
                previous: Some(snapshot.clone()),
            };
        } else {
            relation.data = load;
        }
        app.tabs.push(WorkspaceTab::Relation(relation));
        app.active_tab = 1;
        let (_, state) = render_with_state(&app, 120, 36);
        header_rows.push(
            state
                .hit_regions
                .iter()
                .find_map(|region| match region.target {
                    HitTarget::GridColumnSort(0) => Some(region.area.y),
                    _ => None,
                })
                .expect("relation sort header"),
        );
    }
    assert_eq!(header_rows[1], header_rows[0] + 1, "{header_rows:?}");
    assert_eq!(header_rows[2], header_rows[0] + 1, "{header_rows:?}");
    assert_eq!(header_rows[3], header_rows[0] + 1, "{header_rows:?}");
}

#[test]
fn relation_preparation_renders_without_a_query_request() {
    use lazydb::model::relation::RelationPreparation;

    let profile = import_connection_url("postgresql://localhost/app", Some("postgres"))
        .unwrap()
        .profile;
    let target = lazydb::model::execution_target::ExecutionTarget::from_profile(&profile);
    for (preparation, message, retry) in [
        (
            RelationPreparation::WaitingForSession { target },
            "Connecting to relation target",
            false,
        ),
        (
            RelationPreparation::ResolvingIdentity,
            "Resolving relation identity",
            false,
        ),
        (
            RelationPreparation::Failed {
                message: "Connection refused".into(),
            },
            "Connection refused",
            true,
        ),
    ] {
        let mut app = App::new(vec![profile.clone()]);
        let mut relation = RelationTab::new("users");
        relation.preparation = preparation;
        app.tabs.push(WorkspaceTab::Relation(relation));
        app.active_tab = app.tabs.len() - 1;
        app.focus = Focus::Results;

        let (output, state) = render_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));

        assert!(output.contains(message), "{output}");
        assert!(
            !state
                .hit_regions
                .iter()
                .any(|region| { matches!(region.target, HitTarget::RelationCancel) })
        );
        assert_eq!(
            state
                .hit_regions
                .iter()
                .any(|region| { matches!(region.target, HitTarget::RelationRetry) }),
            retry
        );
    }
}

#[test]
fn relation_first_load_uses_quiet_status_without_dense_skeleton() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.data = lazydb::model::relation::RelationLoad::Loading {
        request: lazydb::model::relation::RelationRequest {
            tab_id: relation.id,
            console_id: uuid::Uuid::new_v4(),
            tab_generation: relation.generation,
            request_id: 1,
            connection: lazydb::identity::ConnectionIdentity {
                profile_id: uuid::Uuid::nil(),
                generation: 0,
            },
            relation: relation.descriptor.key.clone(),
            kind: lazydb::model::relation::RelationRequestKind::Preview,
            scope: lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
            options: lazydb::model::relation::RelationPreviewOptions::default(),
            page: lazydb::model::pagination::PageRequest::first(
                lazydb::model::pagination::PageSize::default(),
            ),
        },
        previous: None,
    };
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;
    app.focus = Focus::Results;

    let (output, state) = render_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));

    assert!(output.contains("Loading relation data"), "{output}");
    assert!(!output.chars().any(|c| matches!(c, '░' | '▒' | '▓' | '█')));
    assert!(state.grid_viewport.is_none());
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::RelationCancel)
    );
}

#[test]
fn empty_relation_preview_renders_clean_empty_state() {
    let mut app = fixture();
    let connection = app.connection.active_identity().unwrap();
    let mut outcome = app.active_console().outcome.clone().unwrap();
    outcome.result_sets[0].rows.clear();
    let mut relation = RelationTab::new("users");
    relation.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT id, name, active FROM users".into(),
                result: outcome,
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            connection,
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        ));
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;
    app.focus = Focus::Results;

    let output = render(&app, 120, 36);
    let lines = output.lines().collect::<Vec<_>>();
    let header_y = lines
        .iter()
        .position(|line| line.contains("id") && line.contains("#"))
        .expect("grid header line");
    let header_line = lines[header_y];
    let empty_line = lines
        .iter()
        .skip(header_y + 1)
        .find(|line| line.contains("No rows"))
        .expect("empty state after the grid header");
    let header_chars = header_line.chars().collect::<Vec<_>>();
    let row_number_x = header_chars
        .iter()
        .position(|character| *character == '#')
        .expect("row-number header");
    let grid_left = header_chars[..row_number_x]
        .iter()
        .rposition(|character| *character == '│')
        .expect("grid left border");
    let grid_right = header_chars
        .iter()
        .rposition(|character| *character == '│')
        .expect("grid right border");
    let empty_chars = empty_line.chars().collect::<Vec<_>>();

    assert!(output.contains('─'), "{output}");
    assert!(empty_line.contains("No rows"), "{output}");
    assert!(
        empty_chars[grid_left + 1..grid_right]
            .iter()
            .all(|character| !matches!(character, '│' | '▌')),
        "{output}"
    );
}

#[test]
fn empty_console_result_keeps_columns_and_reports_no_rows() {
    let mut app = fixture();
    app.active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets[0]
        .rows
        .clear();
    app.focus = Focus::Results;

    let output = render(&app, 120, 36);
    let header = output
        .lines()
        .find(|line| line.contains('#') && line.contains("id") && line.contains("name"))
        .unwrap_or_else(|| panic!("missing zero-row column header in:\n{output}"));
    assert!(header.contains("active"), "{header}");
    assert!(output.contains("No rows"), "{output}");
    assert!(
        !output.contains("Statement complete · 0 row(s) affected"),
        "{output}"
    );
}

#[test]
fn relation_query_completion_is_anchored_to_active_input() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT * FROM users".into(),
                result: app.active_console().outcome.clone().unwrap(),
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: uuid::Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        ));
    relation.query.focus = Some(DataQueryInput::Where);
    relation.query.where_input.set("userid");
    relation.query.completion = Some(DataQueryCompletion {
        candidates: vec![DataQueryCandidate {
            name: "user_id".into(),
            type_name: Some("bigint\x1b[31m".into()),
        }],
        selected: 0,
        replace: TextRange::new(0, 6),
    });
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;
    app.focus = Focus::Results;

    let (output, state) = render_with_state(&app, 120, 36);
    let popup = state.completion_popup.unwrap();

    assert!(output.contains("user_id"), "{output}");
    assert!(output.contains("bigint<ESC>[31m"), "{output}");
    assert!(!output.contains('\x1b'));
    assert!(popup.right() <= 120);
    assert!(popup.bottom() <= 36);
}

#[test]
fn relation_page_renders_data_ddl_selectors_and_relation_layout() {
    let mut app = App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;
    app.focus = Focus::Results;

    for (width, height) in [(80, 24), (120, 36), (180, 50)] {
        let (output, state) = render_with_state(&app, width, height);
        assert!(output.contains("DATA"), "{width}x{height}: {output}");
        assert!(output.contains("DDL"), "{width}x{height}: {output}");
        assert!(!output.contains("STRUCTURE"), "{width}x{height}: {output}");
        if width >= 100 {
            assert!(output.contains("EXPLORER"), "{width}x{height}: {output}");
        }
        assert!(state.hit_regions.iter().any(|region| region.target
            == HitTarget::RelationView(lazydb::model::relation::RelationView::Data)));
        assert!(state.hit_regions.iter().any(|region| region.target
            == HitTarget::RelationView(lazydb::model::relation::RelationView::Ddl)));
        let pane = state
            .hit_regions
            .iter()
            .find(|region| region.target == HitTarget::Focus(Focus::Results))
            .expect("relation pane focus region");
        assert!(pane.area.width > 0);
        assert!(pane.area.height > 0);

        let selector = state
            .hit_regions
            .iter()
            .find(|region| {
                region.target
                    == HitTarget::RelationView(lazydb::model::relation::RelationView::Data)
            })
            .expect("data selector");
        assert_eq!(
            state.target_at(selector.area.x, selector.area.y),
            Some(&selector.target)
        );
    }
}

#[test]
fn empty_relation_ddl_uses_the_ddl_panel_empty_state() {
    let mut app = App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;
    app.update(Action::SetRelationView(
        lazydb::model::relation::RelationView::Ddl,
    ));
    let output = render(&app, 120, 36);
    assert!(output.contains("RELATION DDL"), "{output}");
    assert!(output.contains("No DDL available"), "{output}");
}

fn ready_relation_ddl_fixture() -> App {
    let mut app = fixture();
    let connection = app.connection.active_identity().unwrap();
    let profile_id = connection.profile_id;
    let schema_id = CatalogId::new(profile_id, CatalogKind::Schema, ["db", "main"]);
    let relation_id = CatalogId::new(profile_id, CatalogKind::Table, ["db", "main", "users"]);
    let relation_entry = CatalogEntry::relation(
        relation_id.clone(),
        schema_id,
        QualifiedName {
            database: Some("db".into()),
            schema: Some("main".into()),
            object: "users".into(),
        },
        "table",
        OptionalMetadata::Unsupported,
        false,
    )
    .unwrap();
    let children = CatalogPage {
        key: CatalogRequestKey {
            connection,
            catalog_epoch: 0,
            request_id: 1,
            target: CatalogTarget::RelationChildren {
                relation: relation_id,
            },
            cursor: None,
        },
        entries: Vec::new(),
        group_summaries: Vec::new(),
        total_count: CatalogCount::Exact(0),
        next_cursor: None,
        completeness: CatalogCompleteness::Complete,
    };
    let mut relation = RelationTab::new("users");
    relation.view = lazydb::model::relation::RelationView::Ddl;
    relation.ddl =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            RelationDdl {
                relation: relation_entry,
                children,
                sql: "CREATE TABLE users (\n  id INTEGER PRIMARY KEY\n);".into(),
                provenance: DdlProvenance::NativeCatalog,
            },
            connection,
            app.active_profile().unwrap().catalog_scope.clone(),
        ));
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = app.tabs.len() - 1;
    app.focus = Focus::Results;
    app
}

#[test]
fn relation_ddl_context_is_rendered_on_the_panel_border() {
    let app = ready_relation_ddl_fixture();
    let (buffer, _) = render_buffer_with_icons(&app, 120, 36, IconSet::default());

    let (_, title_y) = find_text_cell(&buffer, "RELATION DDL").expect("DDL title");
    let (_, source_y) = find_text_cell(&buffer, "NATIVE CATALOG").expect("DDL source");
    let (_, snapshot_y) = find_text_cell(&buffer, "LIVE").expect("snapshot provenance");

    assert_eq!(source_y, title_y);
    assert_eq!(snapshot_y, title_y);
    let output = render(&app, 120, 36);
    let footer = output.lines().last().unwrap();
    assert!(!footer.contains("DDL:"), "{output}");
    assert!(!footer.contains("Snapshot:"), "{output}");
    assert!(output.contains("ROW 1"), "{output}");
    assert!(output.contains("COL 1"), "{output}");
}

#[test]
fn relation_ddl_offline_snapshot_remains_visible() {
    let mut app = ready_relation_ddl_fixture();
    let tab = match &mut app.tabs[app.active_tab] {
        WorkspaceTab::Relation(tab) => tab,
        _ => unreachable!(),
    };
    let snapshot = match &mut tab.ddl {
        lazydb::model::relation::RelationLoad::Ready(snapshot) => snapshot,
        _ => unreachable!(),
    };
    snapshot.attribution.connection.generation += 1;

    let (buffer, _) = render_buffer_with_icons(&app, 120, 36, IconSet::default());
    let (_, title_y) = find_text_cell(&buffer, "RELATION DDL").expect("DDL title");
    let (_, snapshot_y) =
        find_text_cell(&buffer, "OFFLINE SNAPSHOT").expect("offline snapshot provenance");

    assert_eq!(snapshot_y, title_y);
}

#[test]
fn relation_ddl_long_provenance_does_not_replace_the_title_when_narrow() {
    let mut app = ready_relation_ddl_fixture();
    app.profiles.clear();

    let output = render(&app, 56, 24);

    assert!(output.contains("RELATION DDL"), "{output}");
    assert!(output.contains("PROFILE DELETED SNAPSHOT"), "{output}");
}

#[test]
fn relation_page_renders_contextual_help_overlay() {
    let mut app = App::new(Vec::new());
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;
    app.focus = Focus::Results;
    app.overlay = Some(Overlay::Help(lazydb::help::HelpState::new(
        lazydb::help::ShortcutContext::RelationDataBrowse,
        lazydb::help::ShortcutCapabilities::relation_data(),
    )));

    let (output, state) = render_with_state(&app, 120, 36);

    assert!(output.contains("KEYMAP // RESULTS"), "{output}");
    assert!(!state.hit_regions.is_empty());
}

#[test]
fn explorer_metadata_keeps_name_type_before_flags_and_comments() {
    let profile = import_connection_url(":memory:", Some("metadata-order"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    let database = CatalogEntry::database(
        CatalogId::new(profile.id, CatalogKind::Database, ["db"]),
        QualifiedName {
            database: Some("db".into()),
            schema: None,
            object: "db".into(),
        },
        "DATABASE",
        OptionalMetadata::Supported(Some("database comment".into())),
        true,
    )
    .unwrap();
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile.id)
        .unwrap()
        .catalog
        .insert(database)
        .unwrap();
    app.explorer
        .normalized
        .expanded
        .insert(ExplorerNodeId::Profile(profile.id));
    app.explorer.rebuild_projection(profile.id);
    let row = app.explorer.visible().into_iter().find(
        |row| matches!(row.id, ExplorerNodeId::Catalog(ref id) if id.kind == CatalogKind::Database),
    );
    let row = row.unwrap();
    assert_eq!(row.label, "db");
    assert_eq!(row.metadata, None);
    assert_eq!(row.comment.as_deref(), Some("database comment"));
}

#[test]
fn explorer_local_status_rows_render_at_supported_sizes() {
    let mut app = App::new(Vec::new());
    app.focus = Focus::Explorer;
    for (width, height) in [(80, 24), (120, 36), (180, 50)] {
        let output = render(&app, width, height);
        assert!(output.contains("No profiles"), "{width}x{height}: {output}");
    }
}

#[test]
fn editor_prompt_is_rendered_as_inert_display_text() {
    let mut app = fixture();
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char(':'),
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorPaste("run\x1b[31m".into()));
    let rendered = render(&app, 120, 30);
    assert!(rendered.contains(":run<ESC>[31m"));
    assert!(!rendered.contains('\x1b'));
}

#[test]
fn execution_confirmation_preview_is_sanitized_and_shows_scope() {
    let profile = import_connection_url("sqlite::memory:", Some("preview-db"))
        .unwrap()
        .profile;
    let mut app = App::with_confirmation_policy(vec![profile.clone()], ConfirmationPolicy::Always);
    app.update(Action::NewConsole);
    app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation: 1,
        server: ServerInfo {
            kind: DatabaseKind::Sqlite,
            version: "3.50.0".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    app.update(Action::ReplaceEditor("SELECT 1;\x1b]8;;bad\x07".into()));
    app.update(Action::RunAllSql);

    let output = render(&app, 120, 36);
    assert!(output.contains("EXECUTION CONFIRMATION"));
    assert!(output.contains("Connection: preview-db"));
    assert!(output.contains("Database: :memory:"));
    assert!(output.contains("Entire editor (all SQL)"));
    assert!(output.contains("Execute selected SQL?"));
    assert!(!output.contains('\x1b'));
}

#[test]
fn execution_confirmation_keeps_production_risk_and_transaction_visible_for_long_targets() {
    let mut app = fixture();
    app.profiles[0].environment = Environment::Production;
    app.update(Action::ReplaceEditor(
        "UPDATE order_items SET price = 30;".into(),
    ));
    app.update(Action::RunActiveSql);
    let Some(Overlay::ExecutionConfirm { draft, .. }) = &mut app.overlay else {
        panic!("expected a write confirmation")
    };
    draft.target.database = format!("/tmp/{}/orders.db", "长路径/".repeat(16));
    app.notifications.push(
        lazydb::model::notification::NotificationLevel::Warning,
        "Workspace recovery",
        "Startup recovery notice",
        std::time::Instant::now(),
    );
    for (width, height) in [(160, 45), (100, 28), (80, 24), (56, 16)] {
        let output = render(&app, width, height);
        assert!(!output.contains("Startup recovery notice"));
        for label in [
            "PRODUCTION",
            "Connection: orbital-lab",
            "Database:",
            "Risk:",
            "Transaction: Auto-commit",
            "[ > Cancel ]",
        ] {
            assert!(
                output.contains(label),
                "missing {label} at {width}x{height}: {output}"
            );
        }
    }
    app.update(Action::ScrollExecutionConfirmation { rows: 100 });
    let bottom = render(&app, 56, 16);
    assert!(
        bottom.contains("UPDATE order_items SET price = 30;"),
        "{bottom}"
    );
    assert!(bottom.contains("Transaction: Auto-commit"), "{bottom}");
    assert!(bottom.contains("Risk: 1 data-changing"), "{bottom}");
    assert!(bottom.contains("Connection: orbital-lab"), "{bottom}");
}

#[test]
fn completion_candidate_label_aligns_with_identifier_start() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.update(Action::ReplaceEditor(String::new()));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('i'),
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorPaste("SELECT * FROM sys_u".into()));
    app.active_console_mut().completion = Some(CompletionPopup {
        candidates: vec![CompletionCandidate {
            label: "sys_user".into(),
            insert_text: "sys_user".into(),
            kind: CompletionKind::Table,
            detail: Some("(main)".into()),
            replace: TextRange::new(14, 19),
            score: CompletionScore {
                context: 3,
                name_match: 2,
                schema: 1,
            },
        }],
        selected: 0,
    });

    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let editor = state
        .hit_regions
        .iter()
        .find_map(|region| {
            (region.target == HitTarget::Focus(Focus::Editor)).then_some(region.area)
        })
        .unwrap();
    let popup = state.completion_popup.unwrap();
    let identifier_x = (editor.y..popup.y)
        .find_map(|y| find_ascii_cells(&buffer, y, "sys_u"))
        .expect("SQL identifier");
    let candidate_x =
        find_ascii_cells(&buffer, popup.y + 1, "sys_user").expect("completion candidate");

    assert_eq!(popup.y, editor.y + 2);
    assert_eq!(candidate_x, identifier_x);
    assert_eq!(buffer[(popup.x, popup.y)].symbol(), "╭");
    assert_eq!(buffer[(popup.right() - 1, popup.y)].symbol(), "╮");
    assert_eq!(buffer[(popup.x, popup.bottom() - 1)].symbol(), "╰");
    assert_eq!(
        buffer[(popup.right() - 1, popup.bottom() - 1)].symbol(),
        "╯"
    );
    assert_eq!(buffer[(popup.x, popup.y)].fg, Color::Rgb(43, 66, 86));
    assert!(popup.right() <= editor.right());
    assert!(popup.bottom() <= editor.bottom());
}

#[test]
fn completion_popup_scrolls_to_keep_selected_candidate_visible() {
    let rows = (0..25)
        .map(|index| (format!("candidate_{index:02}"), "table".to_owned()))
        .collect::<Vec<_>>();
    let row_refs = rows
        .iter()
        .map(|(label, detail)| (label.as_str(), detail.as_str()))
        .collect::<Vec<_>>();
    let mut app = completion_app_with_details(
        "SELECT * FROM candidate_",
        TextRange::new(18, 28),
        &row_refs,
    );
    app.active_console_mut()
        .completion
        .as_mut()
        .unwrap()
        .selected = 20;

    let output = render(&app, 100, 24);

    assert!(output.contains("candidate_20"), "{output}");
    assert!(!output.contains("candidate_00"), "{output}");
}

#[test]
fn completion_candidate_labels_share_a_fixed_icon_column() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.update(Action::ReplaceEditor(String::new()));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('i'),
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorPaste("SELECT * FROM sy".into()));
    app.active_console_mut().completion = Some(CompletionPopup {
        candidates: vec![
            CompletionCandidate {
                label: "sys_user".into(),
                insert_text: "sys_user".into(),
                kind: CompletionKind::Table,
                detail: None,
                replace: TextRange::new(14, 16),
                score: CompletionScore {
                    context: 3,
                    name_match: 2,
                    schema: 1,
                },
            },
            CompletionCandidate {
                label: "RETURNING".into(),
                insert_text: "RETURNING".into(),
                kind: CompletionKind::Keyword,
                detail: None,
                replace: TextRange::new(14, 16),
                score: CompletionScore {
                    context: 1,
                    name_match: 2,
                    schema: 0,
                },
            },
        ],
        selected: 0,
    });

    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();

    assert_eq!(
        find_ascii_cells(&buffer, popup.y + 1, "sys_user"),
        find_ascii_cells(&buffer, popup.y + 2, "RETURNING")
    );
}

#[test]
fn completion_candidate_icons_distinguish_semantic_kinds() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.update(Action::ReplaceEditor(String::new()));
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('i'),
        KeyModifiers::NONE,
    )));
    app.update(Action::EditorPaste("SELECT lo".into()));
    let replace = TextRange::new(7, 9);
    app.active_console_mut().completion = Some(CompletionPopup {
        candidates: vec![
            ("SELECT", CompletionKind::Keyword),
            ("LOWER", CompletionKind::Function),
            ("CURRENT_DATE", CompletionKind::BuiltinExpression),
            ("users", CompletionKind::Table),
        ]
        .into_iter()
        .map(|(label, kind)| CompletionCandidate {
            label: label.into(),
            insert_text: label.into(),
            kind,
            detail: None,
            replace,
            score: CompletionScore {
                context: 3,
                name_match: 2,
                schema: 1,
            },
        })
        .collect(),
        selected: 0,
    });

    for mode in [IconMode::NerdFont, IconMode::Unicode, IconMode::Ascii] {
        let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(mode));
        let popup = state.completion_popup.unwrap();
        let labels = ["SELECT", "LOWER", "CURRENT_DATE", "users"];
        let positions = labels
            .iter()
            .enumerate()
            .map(|(index, label)| {
                find_ascii_cells(&buffer, popup.y + 1 + index as u16, label)
                    .expect("candidate label")
            })
            .collect::<Vec<_>>();
        assert!(positions.windows(2).all(|rows| rows[0] == rows[1]));

        let keyword = IconSet::new(mode).completion(CompletionKind::Keyword);
        let function = IconSet::new(mode).completion(CompletionKind::Function);
        let expression = IconSet::new(mode).completion(CompletionKind::BuiltinExpression);
        assert_ne!(keyword, function);
        assert_ne!(keyword, expression);
    }
}

#[test]
fn completion_candidate_label_highlights_an_ordinary_prefix() {
    let app = completion_app("SELECT * FROM sys_u", TextRange::new(14, 19), "sys_user");
    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();
    let x = find_ascii_cells(&buffer, popup.y + 1, "sys_user").unwrap();

    assert!(buffer[(x, popup.y + 1)].modifier.contains(Modifier::BOLD));
    assert!(
        buffer[(x + 4, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(
        !buffer[(x + 5, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn completion_candidate_label_highlights_a_compact_prefix_without_the_separator() {
    let app = completion_app("SELECT * FROM sysuser", TextRange::new(14, 20), "sys_user");
    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();
    let x = find_ascii_cells(&buffer, popup.y + 1, "sys_user").unwrap();

    assert!(buffer[(x, popup.y + 1)].modifier.contains(Modifier::BOLD));
    assert!(
        buffer[(x + 2, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(
        !buffer[(x + 3, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(
        buffer[(x + 4, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn completion_candidate_label_highlighting_keeps_unicode_boundaries_intact() {
    let app = completion_app("SELECT * FROM 界🙂", TextRange::new(14, 21), "界🙂table");
    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();
    let x = (0..buffer.area.width)
        .find(|x| buffer[(*x, popup.y + 1)].symbol() == "界")
        .unwrap();

    assert!(buffer[(x, popup.y + 1)].modifier.contains(Modifier::BOLD));
    assert!(
        buffer[(x + 2, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(
        !buffer[(x + 4, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn completion_candidate_label_highlight_preserves_selected_row_contrast() {
    let mut app = completion_app("SELECT * FROM sys_u", TextRange::new(14, 19), "sys_user");
    app.active_console_mut()
        .completion
        .as_mut()
        .unwrap()
        .candidates
        .push(CompletionCandidate {
            label: "other".into(),
            insert_text: "other".into(),
            kind: CompletionKind::Table,
            detail: None,
            replace: TextRange::new(14, 19),
            score: CompletionScore {
                context: 1,
                name_match: 1,
                schema: 0,
            },
        });
    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();
    let selected_x = find_ascii_cells(&buffer, popup.y + 1, "sys_user").unwrap();
    let other_x = find_ascii_cells(&buffer, popup.y + 2, "other").unwrap();

    assert_eq!(buffer[(selected_x, popup.y + 1)].fg, Color::Rgb(7, 11, 18));
    assert_eq!(
        buffer[(selected_x, popup.y + 1)].bg,
        Color::Rgb(99, 230, 216)
    );
    assert_ne!(
        buffer[(selected_x, popup.y + 1)].fg,
        buffer[(other_x, popup.y + 2)].fg
    );
    assert!(
        buffer[(selected_x, popup.y + 1)]
            .modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn completion_detail_column_is_right_aligned() {
    // The rows deliberately differ in `label + detail` width: a shared right
    // edge can only come from a real detail column, not from ragged text.
    let app = completion_app_with_details(
        "SELECT * FROM sys_u",
        TextRange::new(14, 19),
        &[("id", "bigint"), ("sys_user", "varchar(200)")],
    );
    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();
    let short = find_ascii_cells(&buffer, popup.y + 1, "bigint").expect("short detail");
    let long = find_ascii_cells(&buffer, popup.y + 2, "varchar(200)").expect("long detail");
    let label = find_ascii_cells(&buffer, popup.y + 2, "sys_user").expect("long label");

    let short_end = short + "bigint".len() as u16;
    let long_end = long + "varchar(200)".len() as u16;
    assert_eq!(short_end, long_end, "detail column must be right aligned");
    // 右边框 1 格 + 行尾留白 1 格。
    assert_eq!(long_end, popup.right() - 2);
    // 最长 label 与类型列之间保留最小间距。
    assert!(long >= label + "sys_user".len() as u16 + 2);
}

#[test]
fn completion_selected_row_highlight_spans_the_popup_width() {
    let app = completion_app_with_details(
        "SELECT * FROM sys_u",
        TextRange::new(14, 19),
        // The selected row is the narrow one, so a text-width highlight leaves
        // an obvious gap.
        &[("id", "bigint"), ("sys_user", "varchar(200)")],
    );
    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();

    for x in popup.x + 1..popup.right() - 1 {
        assert_eq!(
            buffer[(x, popup.y + 1)].bg,
            Color::Rgb(99, 230, 216),
            "selected row must be a full-width bar at x={x}"
        );
    }
}

#[test]
fn completion_detail_is_dropped_when_the_popup_cannot_fit_it() {
    let app = completion_app_with_details(
        "SELECT * FROM sys_u",
        TextRange::new(14, 19),
        &[("sys_user_created_at_index_name", "varchar(200)")],
    );
    // 56 格是弹框仍会渲染的最窄视口；此时内宽只够 icon 列与 label。
    let (buffer, state) = render_buffer_with_icons(&app, 56, 24, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();
    let label = find_ascii_cells(&buffer, popup.y + 1, "sys_user_created_at_index_name")
        .expect("full label");

    assert!(popup.right() <= 56);
    assert!(find_ascii_cells(&buffer, popup.y + 1, "varchar").is_none());
    // 类型列整列消失，而不是被边框裁成半截。
    for x in label + "sys_user_created_at_index_name".len() as u16..popup.right() - 1 {
        assert_eq!(
            buffer[(x, popup.y + 1)].symbol(),
            " ",
            "detail column must disappear entirely at x={x}"
        );
    }
}

#[test]
fn completion_popup_stays_fixed_while_typing() {
    let cases = [
        ("SELECT * FROM s", TextRange::new(14, 15)),
        ("SELECT * FROM sy", TextRange::new(14, 16)),
        ("SELECT * FROM sys", TextRange::new(14, 17)),
        ("SELECT * FROM sys_", TextRange::new(14, 18)),
        ("SELECT * FROM sys_u", TextRange::new(14, 19)),
    ];
    let mut popup_xs = Vec::new();
    let mut label_xs = Vec::new();
    let mut identifier_xs = Vec::new();

    for (sql, replace) in cases {
        let app = completion_app(sql, replace, "sys_user");
        let (buffer, state) =
            render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
        let popup = state.completion_popup.unwrap();
        let identifier = &sql[replace.start..replace.end];
        let source_needle = format!("FROM {identifier}");
        popup_xs.push(popup.x);
        label_xs.push(find_ascii_cells(&buffer, popup.y + 1, "sys_user").unwrap());
        identifier_xs.push(
            (0..popup.y)
                .find_map(|y| find_ascii_cells(&buffer, y, &source_needle))
                .map(|x| x + "FROM ".len() as u16)
                .unwrap(),
        );
    }

    assert!(popup_xs.windows(2).all(|pair| pair[0] == pair[1]));
    assert!(label_xs.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(label_xs, identifier_xs);
}

#[test]
fn completion_popup_keeps_origin_when_candidate_width_changes() {
    let sql = "SELECT * FROM                         sys_u";
    let start = sql.find("sys_u").unwrap();
    let replace = TextRange::new(start, start + "sys_u".len());
    let short = completion_app(sql, replace, "sys_user");
    let long = completion_app(
        sql,
        replace,
        "sys_user_with_a_candidate_name_that_exceeds_the_viewport",
    );

    let (_, short_state) = render_with_state(&short, 80, 24);
    let (_, long_state) = render_with_state(&long, 80, 24);
    let short_popup = short_state.completion_popup.unwrap();
    let long_popup = long_state.completion_popup.unwrap();

    assert_eq!(short_popup.x, long_popup.x);
    assert!(short_popup.right() <= 80);
    assert!(long_popup.right() <= 80);
    assert!(long_popup.width >= short_popup.width);
}

#[test]
fn completion_label_alignment_handles_multiline_tabs_and_wide_characters() {
    let sql = "SELECT '界🙂';\n\tFROM sys_u";
    let start = sql.find("sys_u").unwrap();
    let app = completion_app(
        sql,
        TextRange::new(start, start + "sys_u".len()),
        "sys_user",
    );
    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let popup = state.completion_popup.unwrap();
    let identifier_x = (0..popup.y)
        .find_map(|y| find_ascii_cells(&buffer, y, "FROM sys_u"))
        .map(|x| x + "FROM ".len() as u16)
        .unwrap();
    let candidate_x = find_ascii_cells(&buffer, popup.y + 1, "sys_user").unwrap();

    assert_eq!(candidate_x, identifier_x);
}

#[test]
fn completion_popup_stays_in_editor_when_identifier_starts_at_column_zero() {
    let app = completion_app("sys_u", TextRange::new(0, 5), "sys_user");
    let (buffer, state) = render_buffer_with_icons(&app, 80, 24, IconSet::new(IconMode::Ascii));
    let editor = state
        .hit_regions
        .iter()
        .find_map(|region| {
            (region.target == HitTarget::Focus(Focus::Editor)).then_some(region.area)
        })
        .unwrap();
    let popup = state.completion_popup.unwrap();
    let identifier_x = (editor.y..popup.y)
        .find_map(|y| find_ascii_cells(&buffer, y, "sys_u"))
        .unwrap();
    let candidate_x = find_ascii_cells(&buffer, popup.y + 1, "sys_user").unwrap();

    assert_eq!(candidate_x, identifier_x);
    assert!(popup.x >= editor.x);
    assert!(popup.right() <= editor.right());
}

#[test]
fn completion_label_alignment_supports_every_icon_mode() {
    let sql = "SELECT * FROM sys_u";
    let start = sql.find("sys_u").unwrap();
    let app = completion_app(
        sql,
        TextRange::new(start, start + "sys_u".len()),
        "sys_user",
    );

    for mode in [IconMode::NerdFont, IconMode::Unicode, IconMode::Ascii] {
        let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::new(mode));
        let popup = state.completion_popup.unwrap();
        let identifier_x = (0..popup.y)
            .find_map(|y| find_ascii_cells(&buffer, y, "FROM sys_u"))
            .map(|x| x + "FROM ".len() as u16)
            .unwrap();
        let candidate_x = find_ascii_cells(&buffer, popup.y + 1, "sys_user").unwrap();

        assert_eq!(candidate_x, identifier_x, "icon mode: {mode:?}");
    }
}

#[test]
fn completion_popup_is_not_rendered_in_normal_mode() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.active_console_mut().completion = Some(CompletionPopup {
        candidates: vec![CompletionCandidate {
            label: "app.public.users".into(),
            insert_text: "users".into(),
            kind: CompletionKind::Table,
            detail: None,
            replace: TextRange::new(0, 0),
            score: CompletionScore {
                context: 3,
                name_match: 2,
                schema: 1,
            },
        }],
        selected: 0,
    });

    let (_, state) = render_with_state(&app, 120, 36);

    assert!(state.completion_popup.is_none());
}

#[test]
fn cursor_style_follows_editor_mode() {
    let mut app = fixture();
    let (_, normal_state) = render_with_state(&app, 120, 36);
    assert_eq!(
        normal_state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Block)
    );

    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('i'),
        KeyModifiers::NONE,
    )));
    let (_, insert_state) = render_with_state(&app, 120, 36);
    assert_eq!(
        insert_state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Bar)
    );

    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    let (_, returned_normal_state) = render_with_state(&app, 120, 36);
    assert_eq!(
        returned_normal_state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Block)
    );
}

#[test]
fn profile_text_input_uses_bar_cursor() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::Name));

    let (_, state) = render_with_state(&app, 120, 36);

    assert_eq!(
        state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Bar)
    );
}

#[test]
fn explorer_find_input_uses_bar_cursor_while_editing() {
    let mut app = fixture();
    app.focus = Focus::Explorer;
    app.update(Action::ExplorerFindOpen);

    let (_, state) = render_with_state(&app, 120, 36);

    assert_eq!(
        state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Bar)
    );
}

#[test]
fn data_query_input_uses_bar_cursor_when_focused() {
    let mut app = fixture();
    app.tabs
        .push(WorkspaceTab::Relation(RelationTab::new("users")));
    app.active_tab = 1;
    app.focus = Focus::Results;
    app.update(Action::FocusDataQueryInput(DataQueryInput::Where));

    let (_, state) = render_with_state(&app, 120, 36);

    assert_eq!(
        state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Bar)
    );
}

#[test]
fn editor_prompt_uses_bar_cursor() {
    let mut app = fixture();
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char(':'),
        KeyModifiers::NONE,
    )));

    let (_, state) = render_with_state(&app, 120, 36);
    assert_eq!(
        state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Bar)
    );
}

#[test]
fn run_key_does_not_enter_replace_mode() {
    let mut app = fixture();
    app.update(Action::EditorKey(KeyEvent::new(
        KeyCode::Char('R'),
        KeyModifiers::NONE,
    )));

    let (_, state) = render_with_state(&app, 120, 36);
    assert_eq!(
        state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Block)
    );
}

#[test]
fn footer_and_header_show_transaction_state_and_controls() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    let (output, _) = render_with_state(&app, 120, 36);
    assert!(output.contains("TX MANUAL:ACTIVE"));
}

#[test]
fn editor_title_owns_target_and_transaction_context() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    let (output, _) = render_with_state(&app, 120, 36);
    assert!(output.contains("orbital-lab"));
    assert!(output.contains("TX MANUAL:ACTIVE"));
    assert!(!output.contains("TX AUTO"));
    assert!(!output.lines().take(2).any(|line| line.contains("TX ")));
}

#[test]
fn editor_help_documents_target_context_controls() {
    let mut app = fixture();
    app.update(Action::Focus(Focus::Editor));
    app.update(Action::ShowHelp);
    for text in ["Space d", "Space f", "Space tt", "Space tc"] {
        app.update(Action::HelpPaste(text.to_owned()));
        let (output, _) = render_with_state(&app, 120, 40);
        assert!(output.contains(text), "missing {text}");
        app.update(Action::HelpEdit(
            lazydb::model::text_input::TextInputEdit::Clear,
        ));
    }
    let (output, _) = render_with_state(&app, 120, 40);
    assert!(!output.contains("Space tr"));
    assert!(output.contains("Search"));
    assert!(!output.contains(":connection"));
    assert!(!output.contains(":database"));
    assert!(!output.contains(":schema"));
}

#[test]
fn relation_help_documents_transaction_control_panel() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.edit =
        Some(lazydb::model::relation_edit::RelationEditSession::from_rows(vec![vec![]]));
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = app.tabs.len() - 1;
    app.focus = Focus::Results;
    app.update(Action::ShowHelp);

    let output = render(&app, 120, 40);
    assert!(!output.contains("Ctrl-x"));
}

#[test]
fn relation_transaction_review_generates_local_sql_before_saving() {
    use lazydb::model::relation::{OwnedSnapshot, RelationLoad, RelationView};
    use lazydb::model::relation_edit::{EditableRowState, RelationEditSession};

    for (row_state, expected) in [
        (
            EditableRowState::Updated {
                changed_columns: [1].into(),
            },
            "UPDATE",
        ),
        (EditableRowState::InsertDraft, "INSERT INTO"),
        (EditableRowState::Deleted, "DELETE FROM"),
    ] {
        let mut app = fixture();
        let outcome = app.active_console().outcome.clone().unwrap();
        let mut relation = RelationTab::new("review_target");
        let mut edit =
            RelationEditSession::from_rows(outcome.result_sets.last().unwrap().rows.clone());
        edit.rows[0].state = row_state;
        edit.rows[0].supplied_columns = [0, 1].into();
        relation.edit = Some(edit);
        // A stale cache must not override the current local edits, even from DDL view.
        relation.transaction_review_sql = Some("STALE SQL".into());
        relation.view = RelationView::Ddl;
        relation.data = RelationLoad::Ready(OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT * FROM review_target".into(),
                result: outcome,
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            lazydb::identity::ConnectionIdentity {
                profile_id: uuid::Uuid::nil(),
                generation: 0,
            },
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        ));
        app.tabs.push(WorkspaceTab::Relation(relation));
        app.active_tab = app.tabs.len() - 1;
        assert!(app.update(Action::OpenTransactionControl).is_empty());
        let Some(Overlay::RelationTransactionConfirm(review)) = &app.overlay else {
            panic!("expected transaction review");
        };
        let sql = &review.sql;
        assert!(sql.contains(expected), "{sql}");
        assert!(!sql.contains("STALE SQL"));
        let output = render(&app, 120, 36);
        assert!(output.contains(expected), "{output}");
    }
}

#[test]
fn relation_transaction_review_preserves_active_sql_and_explains_missing_preview() {
    use lazydb::model::transaction::TransactionState;
    for cached in [Some("DELETE FROM review_target WHERE id = 1;"), None] {
        let mut app = fixture();
        let mut relation = RelationTab::new("review_target");
        relation.transaction_state = TransactionState::Active;
        relation.transaction_review_sql = cached.map(str::to_owned);
        app.tabs.push(WorkspaceTab::Relation(relation));
        app.active_tab = app.tabs.len() - 1;
        assert!(app.update(Action::OpenTransactionControl).is_empty());
        let output = render(&app, 120, 36);
        assert!(
            output.contains(cached.unwrap_or("SQL preview unavailable")),
            "{output}"
        );
    }
}

#[test]
fn relation_transaction_review_renders_highlighted_sql_and_survives_small_terminals() {
    let mut app = fixture();
    let mut relation = RelationTab::new("review_target");
    relation.transaction_state = lazydb::model::transaction::TransactionState::Active;
    relation.transaction_review_sql =
        Some("UPDATE \"users\" SET \"name\" = 'new' WHERE \"id\" = 1;".into());
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = app.tabs.len() - 1;
    app.update(Action::OpenTransactionControl);
    if let WorkspaceTab::Relation(tab) = &mut app.tabs[app.active_tab] {
        tab.transaction_state = lazydb::model::transaction::TransactionState::Idle;
    }

    let (output, _) = render_with_state(&app, 120, 36);
    assert!(output.contains("TRANSACTION REVIEW"), "{output}");
    assert!(output.contains("UPDATE \"users\""), "{output}");
    assert!(output.contains("SET \"name\""), "{output}");
    assert!(output.contains("TABLE  review_target"), "{output}");
    assert!(output.contains("LOCAL CHANGES"), "{output}");
    assert!(output.contains("SQL preview"), "{output}");
    assert!(output.contains("Apply changes"), "{output}");
    assert!(output.contains("Discard local edits"), "{output}");
    assert!(!output.contains("REVIEW TABLE CHANGES"), "{output}");

    let (buffer, _) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let table = find_text_cell(&buffer, "TABLE  review_target").unwrap();
    let status = find_text_cell(&buffer, "LOCAL CHANGES").unwrap();
    let preview = find_text_cell(&buffer, "SQL preview").unwrap();
    let table_value = (table.0 + 7, table.1);
    assert!(buffer[table_value].modifier.contains(Modifier::BOLD));
    assert_ne!(buffer[table].fg, buffer[table_value].fg);
    assert_ne!(buffer[status].fg, buffer[table].fg);
    assert_ne!(buffer[(preview.0, preview.1 + 1)].bg, buffer[table].bg);

    for (width, height) in [(40, 10), (60, 18), (80, 24), (120, 36)] {
        let (output, state) = render_with_state(&app, width, height);
        if width < 56 || height < 16 {
            assert!(output.contains("TERMINAL TOO SMALL"), "{output}");
            continue;
        }
        for label in ["Apply changes", "Discard edits", "Back"] {
            assert!(output.contains(label), "{width}x{height}: {output}");
        }
        for target in [
            lazydb::ui::HitTarget::TransactionExitChoice(
                lazydb::model::transaction::TransactionExitChoice::Commit,
            ),
            lazydb::ui::HitTarget::TransactionExitChoice(
                lazydb::model::transaction::TransactionExitChoice::Rollback,
            ),
            lazydb::ui::HitTarget::TransactionExitCancel,
        ] {
            assert!(
                state
                    .hit_regions
                    .iter()
                    .any(|region| region.target == target)
            );
        }
    }
}

#[test]
fn relation_transaction_review_distinguishes_database_transaction_states() {
    use lazydb::model::transaction::TransactionState;

    for (transaction_state, label) in [
        (TransactionState::Active, "ACTIVE TRANSACTION"),
        (TransactionState::Aborted, "ABORTED - rollback required"),
    ] {
        let mut app = fixture();
        let mut relation = RelationTab::new("review_target");
        relation.transaction_state = transaction_state;
        relation.transaction_review_sql = Some("ROLLBACK;".into());
        app.tabs.push(WorkspaceTab::Relation(relation));
        app.active_tab = app.tabs.len() - 1;
        app.update(Action::OpenTransactionControl);

        let output = render(&app, 120, 36);
        assert!(output.contains(label), "{output}");
        assert!(output.contains("Undo transaction"), "{output}");
        assert!(output.contains("Rollback"), "{output}");
        assert!(!output.contains("Discard edits"), "{output}");
        assert!(!output.contains("Discard local edits"), "{output}");
    }
}

#[test]
fn quit_panel_uses_compact_transaction_summary_layout() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    app.update(Action::NewConsole);
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Aborted;

    assert!(app.update(Action::Quit).is_empty());
    let output = render(&app, 100, 30);

    assert_eq!(
        output.matches("PENDING TRANSACTIONS").count(),
        1,
        "{output}"
    );
    assert!(output.contains("TRANSACTION SUMMARY"), "{output}");
    assert!(output.contains("ABORTED"), "{output}");
    assert!(!output.contains(" ACTIVE"), "{output}");
    assert!(!output.contains(" Aborted"), "{output}");
    assert!(output.contains("Commit"), "{output}");
    assert!(output.contains("Rollback"), "{output}");
    assert!(output.contains("Esc cancel"), "{output}");
    assert!(!output.contains("Rollback is the default"), "{output}");
}

#[test]
fn quit_panel_highlights_rollback_as_the_default_action() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    assert!(app.update(Action::Quit).is_empty());

    let (buffer, _) = render_buffer_with_icons(&app, 100, 30, IconSet::new(IconMode::Ascii));
    let (rollback_x, rollback_y) = find_text_cell(&buffer, "Rollback").expect("rollback action");
    let (commit_x, commit_y) = find_text_cell(&buffer, "Commit").expect("commit action");

    assert_eq!(
        buffer[(rollback_x, rollback_y)].bg,
        Color::Rgb(99, 230, 216)
    );
    assert!(
        buffer[(rollback_x, rollback_y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert_ne!(
        buffer[(commit_x, commit_y)].bg,
        buffer[(rollback_x, rollback_y)].bg
    );
}

#[test]
fn transaction_panel_keeps_the_title_out_of_the_body() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    app.update(Action::OpenTransactionControl);

    let output = render(&app, 100, 30);
    let title_line = output
        .lines()
        .find(|line| line.contains(" TRANSACTION "))
        .expect("transaction border title");

    assert!(title_line.contains('─'), "{output}");
    assert!(output.contains("TRANSACTION SUMMARY"), "{output}");
    assert_eq!(
        output
            .lines()
            .filter(|line| line.trim() == "TRANSACTION")
            .count(),
        0,
        "{output}"
    );
}

#[test]
fn quit_panel_marks_the_current_transaction_and_colors_states() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    app.update(Action::NewConsole);
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Aborted;
    assert!(app.update(Action::Quit).is_empty());

    let (buffer, _) = render_buffer_with_icons(&app, 100, 30, IconSet::new(IconMode::Ascii));
    let (aborted_x, aborted_y) =
        find_text_cell_on_line(&buffer, "ABORTED", "›").expect("aborted state");
    let marker_x = (0..aborted_x)
        .rev()
        .find(|x| buffer[(*x, aborted_y)].symbol() == "›")
        .expect("current transaction marker");

    assert_eq!(buffer[(marker_x, aborted_y)].symbol(), "›");
}

#[test]
fn quit_panel_disables_commit_for_an_aborted_transaction() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Aborted;
    assert!(app.update(Action::Quit).is_empty());

    let (buffer, _) = render_buffer_with_icons(&app, 100, 30, IconSet::new(IconMode::Ascii));
    let (commit_x, commit_y) =
        find_text_cell_on_line(&buffer, "Commit", "[ Commit ]").expect("commit action");
    let (rollback_x, rollback_y) =
        find_text_cell_on_line(&buffer, "Rollback", "[ Rollback ]").expect("rollback action");

    assert_ne!(buffer[(commit_x, commit_y)].bg, Color::Rgb(99, 230, 216));
    assert_eq!(
        buffer[(rollback_x, rollback_y)].bg,
        Color::Rgb(99, 230, 216)
    );
}

#[test]
fn quit_panel_moves_selection_style_to_commit() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    assert!(app.update(Action::Quit).is_empty());
    app.update(Action::TogglePreviousTransactionExitChoice);

    let (buffer, _) = render_buffer_with_icons(&app, 100, 30, IconSet::new(IconMode::Ascii));
    let (commit_x, commit_y) =
        find_text_cell_on_line(&buffer, "Commit", "[ Commit ]").expect("commit action");
    let (rollback_x, rollback_y) =
        find_text_cell_on_line(&buffer, "Rollback", "[ Rollback ]").expect("rollback action");

    assert_eq!(buffer[(commit_x, commit_y)].bg, Color::Rgb(99, 230, 216));
    assert_ne!(
        buffer[(rollback_x, rollback_y)].bg,
        Color::Rgb(99, 230, 216)
    );
}

#[test]
fn quit_panel_replaces_transaction_actions_while_query_is_running() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    app.active_console_mut().query_status = QueryStatus::Running;
    let (console_id, transaction_generation) = {
        let console = app.active_console();
        (console.id, console.transaction_generation)
    };
    app.overlay = Some(Overlay::TransactionExitConfirm {
        prompt: lazydb::model::transaction::DeferredTransactionPrompt {
            target: lazydb::model::transaction::DeferredTransactionTarget::Console(console_id),
            transaction_generation,
            intent: lazydb::model::transaction::DeferredIntent::Quit,
        },
        choice: lazydb::model::transaction::TransactionExitChoice::Rollback,
    });

    let output = render(&app, 100, 30);

    assert!(output.contains("QUERY IN PROGRESS"), "{output}");
    assert!(output.contains("wait or Ctrl-C to cancel"), "{output}");
    assert!(!output.contains("[ Commit ]"), "{output}");
    assert!(!output.contains("[ Rollback ]"), "{output}");
    assert!(output.contains("Esc return"), "{output}");
}

#[test]
fn quit_panel_isolates_unknown_outcome_actions() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::OutcomeUnknown;
    let (console_id, transaction_generation) = {
        let console = app.active_console();
        (console.id, console.transaction_generation)
    };
    app.overlay = Some(Overlay::TransactionExitConfirm {
        prompt: lazydb::model::transaction::DeferredTransactionPrompt {
            target: lazydb::model::transaction::DeferredTransactionTarget::Console(console_id),
            transaction_generation,
            intent: lazydb::model::transaction::DeferredIntent::Quit,
        },
        choice: lazydb::model::transaction::TransactionExitChoice::Abandon,
    });

    let output = render(&app, 100, 30);

    assert!(output.contains("OUTCOME UNKNOWN"), "{output}");
    assert!(output.contains("Abandon local state"), "{output}");
    assert!(!output.contains("[ Commit ]"), "{output}");
    assert!(!output.contains("[ Rollback ]"), "{output}");
    assert!(output.contains("A abandon"), "{output}");
    assert!(output.contains("Esc cancel"), "{output}");
}

#[test]
fn quit_panel_remains_readable_at_minimum_terminal_size() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    app.active_console_mut().name =
        "a-very-long-console-name-that-must-not-overwrite-the-state".into();
    assert!(app.update(Action::Quit).is_empty());

    let output = render(&app, 56, 16);

    assert_eq!(
        output.matches("PENDING TRANSACTIONS").count(),
        1,
        "{output}"
    );
    assert!(output.contains("TRANSACTION SUMMARY"), "{output}");
    assert!(output.contains("ACTIVE"), "{output}");
    assert!(output.contains("Rollback"), "{output}");
    assert!(output.contains("Esc cancel"), "{output}");
    assert!(output.contains('╭'), "{output}");
    assert!(output.contains('╮'), "{output}");
    assert!(output.contains('╰'), "{output}");
    assert!(output.contains('╯'), "{output}");
}

#[test]
fn editor_and_table_show_permissions_of_their_bound_target() {
    use lazydb::profile::Environment;
    let mut app = fixture();
    let mut bound = app.profiles[0].clone();
    bound.id = uuid::Uuid::new_v4();
    bound.environment = Environment::Production;
    bound.read_only = true;
    bound.name = "billing".into();
    app.active_console_mut().execution_target =
        Some(lazydb::model::execution_target::ExecutionTarget::from_profile(&bound));
    let id = bound.id;
    app.profiles.push(bound);
    for width in [56, 80, 120] {
        let output = render(&app, width, 28);
        assert!(output.contains("[PROD] RO"), "{output}");
        assert!(output.contains("TX AUTO"), "{output}");
    }
    let mut table = lazydb::model::relation::RelationTab::new("orders");
    table.descriptor.key.profile_id = id;
    table.transaction_state = lazydb::model::transaction::TransactionState::Active;
    app.tabs.push(WorkspaceTab::Relation(table));
    app.active_tab = app.tabs.len() - 1;
    let output = render(&app, 100, 28);
    assert!(output.contains("[PROD] RO"), "{output}");
    app.update(Action::OpenTransactionControl);
    let output = render(&app, 100, 28);
    assert!(output.contains("[PROD] RO"), "{output}");
    assert!(output.contains("billing /"), "{output}");
}

#[test]
fn editor_context_keeps_transaction_visible_when_narrow() {
    let mut app = fixture();
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    app.active_console_mut().query_status = QueryStatus::Running;
    for width in [120, 80, 56] {
        let output = render(&app, width, 24);
        assert!(
            output.contains("TX MANUAL:ACTIVE"),
            "width={width}: {output}"
        );
        assert!(output.contains("QUERY RUNNING"), "width={width}: {output}");
    }
}

#[test]
fn sql_editor_border_only_shows_non_idle_query_status() {
    let cases = [
        (QueryStatus::Idle, None),
        (QueryStatus::Running, Some("QUERY RUNNING")),
        (QueryStatus::CancelRequested, Some("CANCEL REQUESTED")),
        (QueryStatus::OutcomeUnknown, Some("OUTCOME UNKNOWN")),
        (QueryStatus::Cancelled, Some("QUERY CANCELLED")),
        (QueryStatus::Failed, Some("QUERY ERROR")),
    ];

    for (status, expected) in cases {
        let mut app = fixture();
        app.focus = Focus::Editor;
        app.active_console_mut().query_status = status;
        let output = render(&app, 120, 36);

        if let Some(expected) = expected {
            assert!(output.contains(expected), "status={status:?}: {output}");
            assert_eq!(output.matches(expected).count(), 1, "{output}");
        } else {
            assert!(!output.contains("QUERY IDLE"), "{output}");
            assert!(!output.contains("QUERY RUNNING"), "{output}");
            assert!(!output.contains("QUERY CANCELLED"), "{output}");
            assert!(!output.contains("QUERY ERROR"), "{output}");
        }
    }
}

#[test]
fn running_query_status_is_rendered_on_the_editor_top_border() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.active_console_mut().query_status = QueryStatus::Running;

    let (buffer, _) = render_buffer_with_icons(&app, 120, 36, IconSet::default());
    let (_, editor_y) = find_text_cell(&buffer, "SQL EDITOR").expect("editor title");
    let (status_x, status_y) = find_text_cell(&buffer, "QUERY RUNNING").expect("query status");

    assert_eq!(status_y, editor_y);
    assert_eq!(buffer[(status_x, status_y)].fg, Color::Rgb(101, 167, 255));
}

#[test]
fn narrow_editor_preserves_title_cancelled_query_and_transaction() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    app.active_console_mut().transaction_mode = TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    app.active_console_mut().query_status = QueryStatus::Cancelled;

    let output = render(&app, 56, 24);

    assert!(output.contains("SQL EDITOR"), "{output}");
    assert!(output.contains("QUERY CANCELLED"), "{output}");
    assert!(output.contains("TX MANUAL:ACTIVE"), "{output}");
}

#[test]
fn standard_layout_shows_stable_workspace_regions() {
    let output = render(&fixture(), 120, 36);

    assert!(output.contains("LAZYDB"));
    assert!(output.contains("orbital-lab"));
    assert!(output.contains("EXPLORER"));
    assert!(output.contains("console"));
    assert!(output.contains("SELECT"));
    assert!(output.contains("DATA"));
    assert!(output.contains("OUTPUT"));
    assert!(output.contains("Ada"));
    assert!(!output.contains("Ready"), "{output}");
    assert!(!output.contains("QUERY IDLE"), "{output}");
}

#[test]
fn pane_resize_drag_highlights_the_rendered_explorer_border() {
    let app = fixture();
    let (before, state) = render_buffer_with_icons(&app, 120, 36, IconSet::default());
    let border = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::PaneResize(PaneSplit::ExplorerWidth))
        .unwrap()
        .area;
    assert_ne!(before[(border.x, border.y)].fg, Color::Rgb(101, 167, 255));

    state.pane_resize_drag.replace(Some(PaneResizeDrag {
        split: PaneSplit::ExplorerWidth,
        start_pointer: border.x,
        start_size: state.pane_layout.explorer_width.unwrap(),
    }));
    let (during, state) = render_buffer_with_state(&app, 120, 36, state);

    assert_ne!(
        during[(border.x, border.y)].fg,
        before[(border.x, border.y)].fg
    );
    assert!(
        during[(border.x, border.y)]
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(state.pane_resize_drag.borrow().is_some());
}

#[test]
fn workspace_header_and_footer_render_without_redundant_status_rows() {
    let output = render(&fixture(), 120, 36);
    let lines = output.lines().collect::<Vec<_>>();

    let footer = lines.last().unwrap();
    assert!(footer.contains("LAZYDB"), "{output}");
    assert!(!footer.contains("orbital-lab"), "{output}");
    assert!(!lines[0].contains("LAZYDB"), "{output}");
    assert!(!output.contains("ONLINE"), "{output}");
    assert!(!output.contains("QUERY IDLE"), "{output}");
    assert!(!output.contains("Ready"), "{output}");
    assert!(!footer.contains("NORMAL"), "{output}");
    assert!(!footer.contains("EXPLORE"), "{output}");
    assert!(!footer.contains("DATA"), "{output}");
}

#[test]
fn one_row_header_retains_only_transitional_and_failed_connection_status() {
    let mut app = fixture();
    app.connection.status = ConnectionStatus::Connecting;
    let linking = render(&app, 80, 24);
    assert!(
        linking.lines().last().unwrap().contains("LINKING"),
        "{linking}"
    );

    app.connection.status = ConnectionStatus::Failed;
    let failed = render(&app, 80, 24);
    assert!(
        failed.lines().last().unwrap().contains("FAILED"),
        "{failed}"
    );

    app.connection.status = ConnectionStatus::Connected;
    assert!(!render(&app, 80, 24).contains("ONLINE"));
}

#[test]
fn one_row_header_keeps_failure_status_after_long_context() {
    let mut app = fixture();
    app.profiles[0].name = "profile-name-that-is-much-wider-than-the-compact-header".into();
    app.connection.server.as_mut().unwrap().database =
        "database-name-that-would-otherwise-push-the-status-offscreen".into();
    app.connection.status = ConnectionStatus::Failed;

    let output = render(&app, 56, 24);
    let header = output.lines().last().unwrap();

    assert!(header.contains("LAZYDB"), "{output}");
    assert!(header.contains("FAILED"), "{output}");
}

#[test]
fn workspace_tabs_publish_close_targets_for_each_tab() {
    let mut app = fixture();
    app.update(Action::NewConsole);
    let ids = app.tabs.iter().map(|tab| tab.id()).collect::<Vec<_>>();
    let (_, state) = render_with_state(&app, 120, 36);

    let visible_tab_ids = state
        .hit_regions
        .iter()
        .filter_map(|region| match region.target {
            HitTarget::Tab(index) => app.tabs.get(index).map(|tab| tab.id()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(!visible_tab_ids.is_empty());
    assert!(visible_tab_ids.iter().all(|id| ids.contains(id)));
    assert!(
        visible_tab_ids
            .iter()
            .filter(|id| *id != &app.tabs[0].id())
            .all(|id| {
                state
                    .hit_regions
                    .iter()
                    .any(|region| region.target == HitTarget::CloseTab(*id))
            })
    );
}

#[test]
fn first_console_tab_has_a_close_target() {
    let app = App::new(Vec::new());
    let id = app.active_console().id;
    let (_, state) = render_with_state(&app, 120, 36);

    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CloseTab(id))
    );
}

#[test]
fn result_pagination_bar_renders_range_and_page_size_target() {
    let (output, state) = render_with_state(&fixture(), 120, 36);
    assert!(output.contains("0-0 of 0"), "{output}");
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::ResultPageSize)
    );
}

#[test]
fn data_grid_places_rows_immediately_below_the_header() {
    let output = render(&fixture(), 120, 36);
    let lines = output.lines().collect::<Vec<_>>();
    let header_y = lines
        .iter()
        .position(|line| line.contains("id") && line.contains("#"))
        .expect("grid header line");

    assert!(output.contains('│'), "{output}");
    assert!(
        lines
            .iter()
            .skip(header_y + 1)
            .any(|line| line.contains("Ada")),
        "{output}"
    );
}

#[test]
fn data_grid_renders_and_navigates_a_trailing_partial_column() {
    let mut app = fixture();
    app.focus = Focus::Results;
    let result = app
        .active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets
        .last_mut()
        .unwrap();
    result.columns = vec![
        ColumnMeta {
            name: "first_column".into(),
            type_name: "TEXT".into(),
        },
        ColumnMeta {
            name: "second_column".into(),
            type_name: "TEXT".into(),
        },
        ColumnMeta {
            name: "TRAILING_COLUMN_CONTENT".into(),
            type_name: "TEXT".into(),
        },
    ];
    result.rows = vec![vec![
        CellValue::Text("first".into()),
        CellValue::Text("second".into()),
        CellValue::Text("TRAILING_VALUE_CONTENT".into()),
    ]];
    app.active_console_mut().grid.column_widths = vec![Some(20), Some(20), Some(40)];
    app.active_console_mut().grid.selected_column = 1;

    let (output, initial) = render_with_state(&app, 80, 24);
    let partial = initial
        .hit_regions
        .iter()
        .find(|region| matches!(region.target, HitTarget::ResultCell { row: 0, column: 2 }))
        .expect("trailing column fragment should be interactive");
    assert!(partial.area.width > 0 && partial.area.width < 40);
    assert!(output.contains("TRAILING_"), "{output}");
    assert!(!initial.hit_regions.iter().any(|region| {
        matches!(
            region.target,
            HitTarget::RelationColumnResize { column: 2, .. }
        )
    }));

    app.update(Action::GridMove {
        rows: 0,
        columns: 1,
    });
    let (_, revealed) = render_with_state(&app, 80, 24);
    assert_eq!(revealed.grid_viewport.unwrap().column_offset, 1);
    let selected = revealed
        .hit_regions
        .iter()
        .find(|region| matches!(region.target, HitTarget::ResultCell { row: 0, column: 2 }))
        .expect("selected column should remain interactive");
    assert_eq!(selected.area.width, 40);
}

#[test]
fn data_grid_publishes_and_clears_its_rendered_viewport() {
    let mut app = fixture();
    let (_, state) = render_with_state(&app, 120, 36);
    let viewport = state
        .grid_viewport
        .expect("SQL DATA should publish a viewport");
    assert_eq!(viewport.tab_id, app.active_console().id);
    assert_eq!(viewport.column_offset, 0);
    assert_eq!(viewport.row_offset, 0);
    assert!(viewport.visible_rows > 0);

    app.active_console_mut().result_view = lazydb::model::tab::ResultView::Output;
    let (_, state) = render_with_state(&app, 120, 36);
    assert_eq!(state.grid_viewport, None);
}

#[test]
fn data_grid_updates_visible_row_capacity_after_terminal_resize() {
    let app = fixture();
    let (_, compact) = render_with_state(&app, 120, 24);
    let (_, tall) = render_with_state(&app, 120, 40);

    let compact = compact.grid_viewport.unwrap();
    let tall = tall.grid_viewport.unwrap();
    assert_eq!(compact.tab_id, tall.tab_id);
    assert!(tall.visible_rows > compact.visible_rows);
}

#[test]
fn data_grid_renders_scrolled_rows_with_absolute_hit_targets() {
    let mut app = fixture();
    app.focus = Focus::Results;
    let result = app
        .active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets
        .last_mut()
        .unwrap();
    result.rows = (0..30)
        .map(|row| {
            vec![
                CellValue::Integer(row),
                CellValue::Text(format!("row-{row}")),
                CellValue::Boolean(true),
            ]
        })
        .collect();
    app.active_console_mut().grid.selected_row = 15;
    app.active_console_mut().grid.row_offset = 15;

    let (output, state) = render_with_state(&app, 80, 20);
    let viewport = state.grid_viewport.unwrap();
    assert!(viewport.row_offset > 0);
    assert!(output.contains('#'), "{output}");
    assert!(
        output.contains(&format!("{}│", viewport.row_offset + 1)),
        "{output}"
    );
    let first_row = state
        .hit_regions
        .iter()
        .filter_map(|region| match region.target {
            HitTarget::ResultCell { row, .. } => Some(row),
            _ => None,
        })
        .min()
        .unwrap();
    assert_eq!(first_row, viewport.row_offset);
}

#[test]
fn selected_row_scrolls_before_the_horizontal_scrollbar_would_cover_it() {
    let mut app = fixture();
    app.focus = Focus::Results;
    let result = app
        .active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets
        .last_mut()
        .unwrap();
    result.columns = (0..12)
        .map(|column| ColumnMeta {
            name: format!("column_{column}"),
            type_name: "INTEGER".into(),
        })
        .collect();
    result.rows = (0..30)
        .map(|row| (0..12).map(|_| CellValue::Integer(row)).collect())
        .collect();

    let (_, initial) = render_with_state(&app, 80, 20);
    let visible_rows = initial.grid_viewport.unwrap().visible_rows;
    assert!(visible_rows > 0);

    app.active_console_mut().grid.selected_row = visible_rows;
    let (_, state) = render_with_state(&app, 80, 20);
    let viewport = state.grid_viewport.unwrap();
    assert_eq!(viewport.row_offset, 1);
    let selected_y = state
        .hit_regions
        .iter()
        .find_map(|region| match region.target {
            HitTarget::ResultCell { row, .. } if row == visible_rows => Some(region.area.y),
            _ => None,
        })
        .unwrap();
    let scrollbar_y = state
        .hit_regions
        .iter()
        .find_map(|region| match region.target {
            HitTarget::GridScrollbarThumb { .. } => Some(region.area.y),
            _ => None,
        })
        .unwrap();
    assert!(selected_y < scrollbar_y);
}

#[test]
fn data_grid_renders_temporal_values_without_confusing_them_with_bytes() {
    use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};

    let mut app = fixture();
    let date = NaiveDate::from_ymd_opt(2026, 8, 28).unwrap();
    let datetime = NaiveDateTime::new(date, NaiveTime::from_hms_opt(10, 20, 31).unwrap());
    let timestamp = DateTime::<FixedOffset>::from_naive_utc_and_offset(
        datetime,
        FixedOffset::east_opt(8 * 60 * 60).unwrap(),
    );
    app.active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets
        .last_mut()
        .unwrap()
        .columns
        .extend([
            ColumnMeta {
                name: "date".into(),
                type_name: "DATE".into(),
            },
            ColumnMeta {
                name: "timestamp".into(),
                type_name: "TIMESTAMPTZ".into(),
            },
            ColumnMeta {
                name: "payload".into(),
                type_name: "BYTEA".into(),
            },
        ]);
    app.active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets
        .last_mut()
        .unwrap()
        .rows[0]
        .extend([
            CellValue::Date(date),
            CellValue::Timestamp(timestamp),
            CellValue::Bytes(vec![0, 1, 2, 255]),
        ]);

    let output = render(&app, 180, 36);
    assert!(output.contains("2026-08-28"), "{output}");
    assert!(output.contains("2026-08-28 18:20:31+08:00"), "{output}");
    assert!(output.contains("0x000102FF"), "{output}");
}

#[test]
fn data_grid_keeps_null_muted_on_the_selected_row() {
    let mut app = fixture();
    let result = app
        .active_console_mut()
        .outcome
        .as_mut()
        .unwrap()
        .result_sets
        .last_mut()
        .unwrap();
    result.rows[0][1] = CellValue::Null;
    result.rows[0][2] = CellValue::Text("NULL".into());

    let (buffer, _) = render_buffer_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii));
    let null = find_text_cell(&buffer, "<null>").expect("null preview");
    let null_text = find_text_cell(&buffer, "NULL").expect("NULL text value");
    assert_ne!(buffer[null].fg, buffer[null_text].fg);
}

#[test]
fn sql_data_renders_shared_query_bar_above_the_grid() {
    let app = fixture();
    let (output, state) = render_with_state(&app, 120, 36);

    assert!(output.contains("WHERE"), "{output}");
    assert!(output.contains("ORDER BY"), "{output}");
    assert!(!output.contains("Run a read-only query first"), "{output}");
    let lines = output.lines().collect::<Vec<_>>();
    let panel_y = lines
        .iter()
        .position(|line| line.contains("RESULT SET"))
        .unwrap();
    let query_y = lines
        .iter()
        .enumerate()
        .skip(panel_y + 1)
        .find_map(|(index, line)| line.contains("WHERE").then_some(index))
        .unwrap();
    let header_y = lines
        .iter()
        .enumerate()
        .skip(query_y + 1)
        .find_map(|(index, line)| (line.contains('#') && line.contains("id")).then_some(index))
        .unwrap();
    assert!(panel_y < query_y, "{output}");
    assert!(query_y < header_y, "{output}");
    let cell = state
        .hit_regions
        .iter()
        .find(|region| matches!(region.target, HitTarget::ResultCell { .. }))
        .unwrap();
    assert!(cell.area.y > 0);
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::GridColumnSort(0))
    );
}

#[test]
fn query_bar_uses_sql_syntax_colors() {
    let mut app = fixture();
    app.active_console_mut().query.capability = DataQueryCapability::Sql;
    app.active_console_mut()
        .query
        .where_input
        .set("name = 'Ada' AND id >= 18");
    app.active_console_mut()
        .query
        .order_by_input
        .set("created_at DESC, name ASC");
    let width = 120;
    let height = 36;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let where_y = (0..height)
        .find(|y| {
            (0..width)
                .map(|x| buffer[(x, *y)].symbol())
                .collect::<String>()
                .contains("WHERE  name = 'Ada' AND id >= 18")
        })
        .unwrap();
    let cell_start = |needle: &str| {
        (0..width.saturating_sub(needle.chars().count() as u16))
            .find(|x| {
                needle.chars().enumerate().all(|(offset, character)| {
                    buffer[(x.saturating_add(offset as u16), where_y)].symbol()
                        == character.to_string()
                })
            })
            .unwrap()
    };
    let name_x = cell_start("name");
    let string_x = cell_start("'Ada'");
    let number_x = cell_start("18");
    assert_eq!(buffer[(name_x, where_y)].fg, Color::Rgb(199, 146, 234));
    assert_eq!(buffer[(string_x, where_y)].fg, Color::Rgb(92, 200, 150));
    assert_eq!(buffer[(number_x, where_y)].fg, Color::Rgb(101, 167, 255));
}

#[test]
fn relation_query_bar_uses_sql_syntax_colors() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.query.capability = DataQueryCapability::Relation;
    relation.query.where_input.set("name = 'Ada'");
    relation.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT id, name FROM users".into(),
                result: app.active_console().outcome.clone().unwrap(),
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            app.connection.active_identity().unwrap(),
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        ));
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;
    let (output, _) = render_with_state(&app, 120, 36);
    assert!(output.contains("WHERE  name = 'Ada'"), "{output}");
}

#[test]
fn relation_query_bar_clicking_content_starts_input_selection() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.query.capability = DataQueryCapability::Relation;
    relation.query.where_input.set("name = 'Ada'");
    relation.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT id, name FROM users".into(),
                result: app.active_console().outcome.clone().unwrap(),
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            app.connection.active_identity().unwrap(),
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        ));
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;
    app.focus = Focus::Explorer;

    let (_, state) = render_with_state(&app, 120, 36);
    let field = state
        .hit_regions
        .iter()
        .find(|region| {
            matches!(
                region.target,
                HitTarget::DataQueryInput(DataQueryInput::Where)
            )
        })
        .expect("WHERE query field hit region");
    let input_map = state
        .input_selection_targets
        .iter()
        .find(|(target, _)| {
            matches!(
                target,
                lazydb::ui::text_selection::InputSelectionTarget::DataQuery(DataQueryInput::Where)
            )
        })
        .map(|(_, map)| map)
        .expect("WHERE query input map")
        .clone();
    let event = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: field
            .area
            .x
            .saturating_add(input_map.prefix_width as u16)
            .saturating_add(7),
        row: field.area.y,
        modifiers: KeyModifiers::NONE,
    };

    let action = map_mouse(event, &state, &app);

    assert!(
        matches!(
            action,
            Some(Action::BeginMouseInputSelection {
                target: lazydb::ui::text_selection::InputSelectionTarget::DataQuery(
                    DataQueryInput::Where,
                ),
                ..
            })
        ),
        "expected content click to start input selection, got {action:?}"
    );

    app.update(action.expect("content click action"));
    let query = match &app.tabs[app.active_tab] {
        WorkspaceTab::Relation(tab) => &tab.query,
        _ => panic!("expected relation tab"),
    };
    assert_eq!(query.focus, Some(DataQueryInput::Where));
    assert_eq!(app.focus, Focus::Results);
    assert_eq!(query.where_input.cursor(), 7);
}

#[test]
fn relation_query_bar_label_and_underline_keep_focus_click_behavior() {
    let mut app = fixture();
    let mut relation = RelationTab::new("users");
    relation.query.capability = DataQueryCapability::Relation;
    relation.query.where_input.set("name = 'Ada'");
    relation.data =
        lazydb::model::relation::RelationLoad::Ready(lazydb::model::relation::OwnedSnapshot::new(
            lazydb::db::RelationPreview {
                sql: "SELECT id, name FROM users".into(),
                result: app.active_console().outcome.clone().unwrap(),
                pagination: lazydb::model::pagination::ResultPagination::from_page(
                    lazydb::model::pagination::PageRequest::first(
                        lazydb::model::pagination::PageSize::default(),
                    ),
                    0,
                ),
                row_versions: None,
            },
            app.connection.active_identity().unwrap(),
            lazydb::profile::CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
        ));
    app.tabs.push(WorkspaceTab::Relation(relation));
    app.active_tab = 1;
    app.focus = Focus::Explorer;

    let (_, state) = render_with_state(&app, 120, 36);
    let field = state
        .hit_regions
        .iter()
        .find(|region| {
            matches!(
                region.target,
                HitTarget::DataQueryInput(DataQueryInput::Where)
            )
        })
        .expect("WHERE query field hit region");

    for row in [field.area.y, field.area.y.saturating_add(1)] {
        let action = map_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: field.area.x,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &state,
            &app,
        );
        assert_eq!(
            action,
            Some(Action::FocusDataQueryInput(DataQueryInput::Where))
        );
    }
}

#[test]
fn query_bar_keeps_unicode_input_and_disabled_state_safe() {
    let mut app = fixture();
    app.active_console_mut().query.capability = DataQueryCapability::Sql;
    app.active_console_mut()
        .query
        .where_input
        .set("名字 = '🙂' AND id = 18");
    let (output, _) = render_with_state(&app, 120, 36);
    assert!(output.contains("名 字"), "{output}");
    assert!(output.contains("'🙂 "), "{output}");
    assert!(output.contains("AND id = 18"), "{output}");

    app.active_console_mut().query.capability = DataQueryCapability::AwaitingResult;
    let (_, state) = render_with_state(&app, 120, 36);
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::DataQueryInput(_)))
    );
    assert!(
        !state
            .input_selection_targets
            .iter()
            .any(|(target, _)| matches!(
                target,
                lazydb::ui::text_selection::InputSelectionTarget::DataQuery(_)
            ))
    );
}

#[test]
fn idle_query_bar_returns_rows_to_the_grid_and_expands_on_click_or_keyboard() {
    for (width, height, saved) in [(56, 20, 3), (80, 24, 1), (120, 30, 1), (160, 40, 1)] {
        let mut app = fixture();
        app.focus = Focus::Results;
        app.active_console_mut().query.capability = DataQueryCapability::Sql;
        let (_, idle) = render_with_state(&app, width, height);
        let initial_rows = idle.grid_viewport.unwrap().visible_rows;
        let input = |field| {
            idle.hit_regions
                .iter()
                .find(|r| r.target == HitTarget::DataQueryInput(field))
                .unwrap()
                .area
        };
        let filter = input(DataQueryInput::Where);
        let sort = input(DataQueryInput::OrderBy);
        assert_eq!(filter.height, 1);
        assert_eq!(filter.y, sort.y);
        let action = map_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: sort.x + 2,
                row: sort.y,
                modifiers: KeyModifiers::NONE,
            },
            &idle,
            &app,
        )
        .unwrap();
        assert_eq!(action, Action::FocusDataQueryInput(DataQueryInput::OrderBy));
        assert!(app.update(action).is_empty());
        let (_, expanded) = render_with_state(&app, width, height);
        assert_eq!(
            expanded.grid_viewport.unwrap().visible_rows + saved,
            initial_rows
        );
        assert!(expanded.cursor.is_some());
        app.update(Action::CancelDataQueryInput);
        let key = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE);
        let action = Keymap::default().map(key, &app).unwrap();
        assert!(app.update(action).is_empty());
        app.update(Action::DataQueryPaste("name = '广州'".into()));
        let (_, resized) = render_with_state(&app, 56, 20);
        assert!(resized.cursor.is_some());
        assert_eq!(
            app.active_console().query.focus,
            Some(DataQueryInput::Where)
        );
        assert_eq!(
            app.active_console().query.where_input.value(),
            "name = '广州'"
        );
        app.update(Action::CancelDataQueryInput);
        let (_, restored) = render_with_state(&app, width, height);
        assert_eq!(restored.grid_viewport.unwrap().visible_rows, initial_rows);
    }
}

#[test]
fn compact_query_bar_places_fields_side_by_side_when_the_inputs_remain_usable() {
    let mut app = fixture();
    app.focus = Focus::Results;
    let output = render(&app, 80, 36);
    let lines = output.lines().collect::<Vec<_>>();
    let where_y = lines
        .iter()
        .position(|line| line.contains("WHERE"))
        .unwrap_or_else(|| panic!("{output}"));
    let order_by_y = lines
        .iter()
        .position(|line| line.contains("ORDER BY"))
        .unwrap_or_else(|| panic!("{output}"));

    assert_eq!(order_by_y, where_y, "{output}");
    assert!(lines[where_y + 1].contains('─'), "{output}");
}

#[test]
fn sql_query_bar_is_inert_until_derived_execution_exists() {
    let mut app = fixture();
    app.focus = Focus::Results;
    let before = app.active_console().query.clone();

    app.update(Action::FocusDataQueryInput(
        lazydb::model::data_query::DataQueryInput::Where,
    ));
    app.update(Action::DataQueryInsert('x'));
    assert_eq!(app.active_console().query, before);
    assert!(app.update(Action::SubmitDataQuery).is_empty());
}

#[test]
fn sql_data_before_first_execution_offers_run_without_fake_filters_or_pagination() {
    let mut app = fixture();
    app.active_console_mut().outcome = None;
    let (output, state) = render_with_state(&app, 120, 36);

    let result = output.split_once("RESULT SET").unwrap().1;
    assert!(result.contains("F5 Run"), "{output}");
    assert!(!result.contains("WHERE"), "{output}");
    assert!(!result.contains("ORDER BY"), "{output}");
    assert!(!output.contains("0-0 of 0"), "{output}");
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::DataQueryInput(_)))
    );
}

#[test]
fn sql_result_query_completion_is_rendered_above_the_grid() {
    let mut app = fixture();
    app.active_console_mut().query.capability = lazydb::model::data_query::DataQueryCapability::Sql;
    app.active_console_mut().result_view = ResultView::Data;
    app.update(Action::FocusDataQueryInput(DataQueryInput::Where));
    for character in "act".chars() {
        app.update(Action::DataQueryInsert(character));
    }

    let (output, state) = render_with_state(&app, 120, 36);

    assert!(output.contains("active"), "{output}");
    // The fixture column is `BOOLEAN`; the popup shows the compact spelling.
    assert!(output.contains("active  bool"), "{output}");
    assert!(!output.contains("BOOLEAN"), "{output}");
    let popup = state.completion_popup.unwrap();
    let (buffer, _) = render_buffer_with_icons(&app, 120, 36, IconSet::default());
    assert_eq!(buffer[(popup.x, popup.y)].symbol(), "╭");
    assert_eq!(buffer[(popup.right() - 1, popup.y)].symbol(), "╮");
    assert_eq!(buffer[(popup.x, popup.bottom() - 1)].symbol(), "╰");
    assert_eq!(
        buffer[(popup.right() - 1, popup.bottom() - 1)].symbol(),
        "╯"
    );
    assert_eq!(buffer[(popup.x, popup.y)].fg, Color::Rgb(43, 66, 86));
    assert!(popup.right() <= 120);
    assert!(popup.bottom() <= 36);
}

#[test]
fn target_selector_renders_real_target_and_navigation_hint() {
    let mut app = fixture();
    app.update(Action::OpenTargetSelector);
    let output = render(&app, 120, 36);

    assert_eq!(output.matches("TARGET SELECTOR").count(), 1);
    assert!(!output.contains("EXECUTION TARGET"));
    assert!(output.contains("Bind only · No SQL will run"), "{output}");
    assert!(output.contains(":memory:.main"));
    assert!(output.contains("current"));
    assert!(output.contains("Enter bind only"), "{output}");
    assert!(output.contains("Cancel"));
    assert!(!output.contains("Target selector is available"));
}

#[test]
fn target_selector_disambiguates_identical_profile_and_database_names() {
    let profiles = [1, 2].map(|suffix| {
        let mut profile = import_connection_url(":memory:", Some("shared"))
            .unwrap()
            .profile;
        profile.id = uuid::Uuid::from_u128(suffix);
        profile
    });
    let mut app = App::new(profiles.into());
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::OpenTargetSelector);
    let output = render(&app, 80, 24);
    for suffix in [1, 2] {
        assert!(
            output.contains(&format!("#00000000-{suffix} shared")),
            "{output}"
        );
    }
}

#[test]
fn target_selector_shows_run_scope_and_access_before_dispatch_on_narrow_screens() {
    let mut prod = import_connection_url(":memory:", Some("production"))
        .unwrap()
        .profile;
    prod.environment = Environment::Production;
    prod.read_only = true;
    let mut dev = import_connection_url(":memory:", Some("development"))
        .unwrap()
        .profile;
    dev.environment = Environment::Development;
    dev.read_only = false;
    let mut app = App::new(vec![prod, dev]);
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 1; SELECT 2;".into()));

    for (action, expected) in [
        (Action::RunActiveSql, "Current statement"),
        (Action::RunAllSql, "Entire editor (all SQL)"),
    ] {
        assert!(app.update(action).is_empty());
        let initial = render(&app, 56, 16);
        assert!(initial.contains("Enter stay offline"), "{initial}");
        assert!(initial.contains("No connection · cancel run"), "{initial}");
        app.update(Action::MoveTargetSelector(1));
        let (output, state) = render_with_icons(&app, 56, 16, IconSet::new(IconMode::Ascii));
        for label in [
            "[PROD] RO",
            "[DEV] RW",
            "Enter bind and run",
            "Esc cancel",
            "Click a target to bind and run",
        ] {
            assert!(output.contains(label), "{label}: {output}");
        }
        assert!(
            output.contains(&format!("Bind and run · {expected}")),
            "{output}"
        );
        let cancel = state
            .hit_regions
            .iter()
            .find(|region| region.target == HitTarget::TargetSelectorCancel)
            .unwrap()
            .area;
        let row = output.lines().nth(usize::from(cancel.y)).unwrap();
        assert!(row.contains("Cancel"), "{output}");
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: cancel.x + cancel.width / 2,
            row: cancel.y,
            modifiers: KeyModifiers::NONE,
        };
        let cancel = map_mouse(click, &state, &app).unwrap();
        assert_eq!(cancel, Action::CancelTargetSelector);
        assert!(app.update(cancel).is_empty());
        assert!(app.overlay.is_none());
        assert!(app.active_console().execution_target.is_none());
        assert!(app.connection.pending_generation.is_none());
    }
}

#[test]
fn target_selector_distinguishes_visual_sql_from_complete_rest_requests() {
    let sql = import_connection_url(":memory:", Some("sql"))
        .unwrap()
        .profile;
    let rest = import_connection_url("elasticsearch://localhost:9200", Some("search"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![sql, rest]);
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 1; SELECT 2;".into()));
    for code in [KeyCode::Esc, KeyCode::Char('v'), KeyCode::Char('l')] {
        app.update(Action::EditorKey(KeyEvent::new(code, KeyModifiers::NONE)));
    }
    assert!(app.update(Action::RunActiveSql).is_empty());
    app.update(Action::MoveTargetSelector(1));
    let output = render(&app, 80, 24);
    assert!(output.contains("Bind and run · Selected text"), "{output}");
    assert!(output.contains("Full REST"), "{output}");
    app.update(Action::MoveTargetSelector(1));
    let output = render(&app, 80, 24);
    assert!(output.contains("One complete REST request"), "{output}");
}

#[test]
fn target_selector_renders_visible_rows_and_mouse_regions() {
    let mut app = fixture();
    let profile_id = app.active_profile().unwrap().id;
    let candidates = (0..24)
        .map(|index| {
            lazydb::model::workspace::TargetSelectorCandidate::Target(
                lazydb::model::execution_target::ExecutionTarget {
                    profile_id,
                    database: format!("db-{index}\nunsafe"),
                    schema: Some(format!("schema-{index}")),
                },
            )
        })
        .collect();
    app.overlay = Some(Overlay::TargetSelector {
        candidates,
        selected: 23,
        console_id: None,
        execution: None,
    });

    let (output, state) = render_with_state(&app, 80, 24);

    assert!(output.contains("db-23unsafe.schema-23"), "{output}");
    assert!(!output.contains("db-0unsafe.schema-0"), "{output}");
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::TargetSelectorRow(23))
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::TargetSelectorCancel)
    );
    assert!(
        state
            .hit_regions
            .iter()
            .all(|region| region.area.bottom() <= 24)
    );
}

#[test]
fn compact_layout_uses_the_focused_panel() {
    let mut app = fixture();
    app.focus = Focus::Editor;
    let output = render(&app, 80, 24);

    assert!(output.contains("LAZYDB"));
    assert!(output.contains("SQL EDITOR"));
    assert!(output.contains("WHERE"));
    assert!(!output.contains("EXPLORER"));
}

#[test]
fn wide_layout_remains_readable() {
    let mut app = fixture();
    app.update(Action::ToggleResultView);
    let output = render(&app, 180, 50);

    assert!(output.contains("EXPLORER"));
    assert!(output.contains("SQL EDITOR"));
    assert!(output.contains("1 row(s) retrieved in 376 ms"));
}

#[test]
fn help_overlay_is_contextual() {
    let mut app = fixture();
    app.focus = Focus::Explorer;
    app.update(Action::ShowHelp);
    let output = render(&app, 120, 36);

    assert!(output.contains("KEYMAP // EXPLORER"));
    assert!(output.contains("select first node"));
    assert!(output.contains("select last node"));
    assert!(output.contains("Esc"));
}

#[test]
fn tiny_terminal_gets_an_actionable_message() {
    let output = render(&fixture(), 40, 10);

    assert!(output.contains("TERMINAL TOO SMALL"));
    assert!(output.contains("Resize"));
}

#[test]
fn explorer_roots_show_connection_metadata_and_semantic_hit_regions() {
    let mut primary = import_connection_url(
        "postgres://alice@db.example.com:5432/app",
        Some("production"),
    )
    .unwrap()
    .profile;
    primary.environment = Environment::Production;
    primary.read_only = true;
    let replica =
        import_connection_url("mysql://report@mysql.example.com/metrics", Some("reports"))
            .unwrap()
            .profile;
    let primary_id = primary.id;
    let mut app = App::new(vec![primary, replica]);
    app.focus = Focus::Explorer;
    app.connection.profile_id = Some(primary_id);
    app.connection.status = ConnectionStatus::Connected;
    app.explorer
        .normalized
        .profiles
        .get_mut(&primary_id)
        .unwrap()
        .status = lazydb::model::explorer::ExplorerConnectionStatus::Online;
    let (output, state) = render_with_state(&app, 120, 36);
    assert!(output.contains("EXPLORER"));
    assert!(output.contains("production"));
    assert!(!output.contains("SAVED"));
    assert!(output.contains("●"));
    assert!(output.contains("production"));
    assert!(output.contains("reports"));
    assert!(state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::ExplorerRow(ExplorerNodeId::Profile(_))
    )));
}

#[test]
fn server_profile_form_shows_all_fields_and_never_reveals_passwords() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let manager = app.profile_manager.as_mut().unwrap();
    let draft = manager.draft.as_mut().unwrap();
    draft.name.set("primary");
    draft.user.set("operator");
    draft.database.set("warehouse");
    draft.set_password("super-secret");

    let (output, state) = render_with_state(&app, 120, 36);
    for label in [
        "Driver",
        "URL",
        "Name",
        "Host",
        "Port",
        "User",
        "Password",
        "Database",
        "Default schema",
        "Visible objects",
        "SSL mode",
        "Environment",
        "Read only",
        "Password storage",
        "Test",
        "Save",
        "Cancel",
    ] {
        assert!(output.contains(label), "missing {label}");
    }
    assert!(!output.contains("URL FORMAT"));
    assert!(output.contains("postgresql://"));
    assert!(!output.contains("postgres://user:password@host:5432/database"));
    assert!(!output.contains("super-secret"));
    assert!(output.contains("••••••••••••"));
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| { region.target == HitTarget::ProfileField(ProfileField::Password) })
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| { region.target == HitTarget::ProfileButton(ProfileButton::Save) })
    );
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| { region.target == HitTarget::ProfileField(ProfileField::UrlFormat) })
    );
}

#[test]
fn profile_url_help_follows_the_selected_driver_when_focused() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let cases = [
        (
            0,
            "postgres://user:password@host:5432/database",
            "mysql://user:password@host:3306/database",
        ),
        (
            1,
            "mysql://user:password@host:3306/database",
            "sqlite:///path/to/database.db",
        ),
        (
            2,
            "mariadb://user:password@host:3306/database",
            "sqlite:///path/to/database.db",
        ),
        (
            3,
            "jdbc:oracle:thin:@user:password@host:1521/database",
            "sqlite:///path/to/database.db",
        ),
        (
            4,
            "sqlserver://user:password@host:1433/database",
            "sqlite:///path/to/database.db",
        ),
        (
            5,
            "sqlite:///path/to/database.db",
            "postgres://user:password@host:5432/database",
        ),
    ];
    for (cycle, expected, absent) in cases {
        if cycle != 0 {
            app.update(Action::ProfileFocusField(ProfileField::Kind));
            app.update(Action::ProfileCycle(1));
        }
        let output = render(&app, 120, 36);
        assert!(
            !output.contains(expected),
            "unexpected example {expected}: {output}"
        );
        assert!(
            !output.contains(absent),
            "unexpected example {absent}: {output}"
        );
        app.update(Action::ProfileFocusField(ProfileField::Url));
        let focused = render(&app, 120, 36);
        let help = match cycle {
            0 => "Accepts postgres://",
            1 => "Accepts mysql://",
            2 => "Accepts mariadb://",
            3 => "Accepts jdbc:oracle:thin:@host:port/service",
            4 => "Accepts sqlserver://",
            _ => "Accepts sqlite://",
        };
        if cycle == 3 {
            assert!(
                focused.contains("service name is required"),
                "missing URL generation help: {focused}"
            );
        } else {
            assert!(focused.contains(help), "missing URL help: {focused}");
        }
    }
}

#[test]
fn profile_url_render_shows_pending_sync_status() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::Url));
    app.update(Action::ProfilePaste(ProfileInput::from(
        "postgresql://db.example/app",
    )));

    let output = render(&app, 120, 36);
    assert!(
        output.contains("URL syncing"),
        "missing URL sync status: {output}"
    );
}

#[test]
fn profile_url_preview_is_display_width_safe_when_unfocused() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let draft = app
        .profile_manager
        .as_mut()
        .unwrap()
        .draft
        .as_mut()
        .unwrap();
    draft.name.set("connection-with-a-long-name");
    draft.host.set("db.example.internal.with-a-long-hostname");
    draft.database.set("warehouse_with_a_long_database_name");

    let output = render(&app, 80, 24);
    assert!(output.contains("URL"));
    assert!(output.contains('…') || output.contains("postgresql://"));
    assert!(!output.contains("EXAMPLES"));
}

#[test]
fn visible_objects_scope_shows_discovery_loading_and_refresh_hint() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    {
        let draft = app
            .profile_manager
            .as_mut()
            .unwrap()
            .draft
            .as_mut()
            .unwrap();
        draft.name.set("primary");
        draft.database.set("warehouse");
    }
    assert!(matches!(
        app.update(Action::ProfileOpenScope).as_slice(),
        [lazydb::action::Command::DiscoverProfileCatalog { .. }]
    ));

    let (output, state) = render_with_state(&app, 120, 36);
    assert!(output.contains("Loading visible objects"));
    assert!(output.contains("discovering databases and schemas"));
    assert!(output.contains("Loading..."));
    assert!(!output.contains("r refresh"));
    assert!(output.contains("warehouse"));
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::ProfileScopeRow(_)))
    );
}

#[test]
fn visible_objects_scope_renders_partial_database_without_all_schemas_row() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    {
        let draft = app
            .profile_manager
            .as_mut()
            .unwrap()
            .draft
            .as_mut()
            .unwrap();
        draft.name.set("primary");
        draft.database.set("warehouse");
    }
    let (request_id, fingerprint) = match app.update(Action::ProfileOpenScope).as_slice() {
        [
            lazydb::action::Command::DiscoverProfileCatalog {
                request_id,
                submission,
            },
        ] => (*request_id, submission.discovery_fingerprint),
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.update(Action::ProfileCatalogDiscoverySucceeded {
        request_id,
        fingerprint,
        server: ServerInfo {
            kind: DatabaseKind::Postgres,
            version: "16".into(),
            database: "warehouse".into(),
            current_user: None,
        },
        capabilities: lazydb::db::catalog::CatalogCapabilities {
            namespace_model: lazydb::db::catalog::NamespaceModel::DatabaseAndSchema,
            top_level_groups: vec![],
            column_metadata: Default::default(),
            supports_lazy_children: false,
        },
        discovery: lazydb::db::catalog::CatalogDiscovery {
            databases: vec![lazydb::db::catalog::DiscoveredDatabase {
                name: "warehouse".into(),
                schemas: vec!["analytics".into(), "public".into()],
            }],
            warnings: Vec::new(),
        },
    });

    let output = render_with_icons(&app, 120, 36, IconSet::new(IconMode::Ascii)).0;
    assert!(output.contains("[-] warehouse"), "{output}");
    assert!(output.contains("[x] public"), "{output}");
    assert!(output.contains("[ ] analytics"), "{output}");
    assert!(!output.contains("All schemas"), "{output}");
}

#[test]
fn pending_url_redacts_an_embedded_password_before_commit() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::Url));
    let draft = app
        .profile_manager
        .as_mut()
        .unwrap()
        .draft
        .as_mut()
        .unwrap();
    draft.move_home(ProfileField::Url);
    draft.paste(
        ProfileField::Url,
        "postgresql://alice:never-render-this@db.example/app?sslmode=require",
    );

    let output = render(&app, 120, 36);
    assert!(!output.contains("never-render-this"));
    assert!(output.contains("[REDACTED]"));
}

#[test]
fn stored_password_is_described_without_rendering_a_secret() {
    let mut profile =
        import_connection_url("postgres://alice@db.example.com/app", Some("remembered"))
            .unwrap()
            .profile;
    profile.credential_policy = lazydb::profile::CredentialPolicy::Keyring(keyring_ref(profile.id));
    let mut app = App::new(vec![profile]);
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileStartEdit {
        profile_id: app.profiles[0].id,
    });

    let output = render(&app, 120, 36);
    assert!(output.contains("Stored in system credential store"));
    assert!(!output.contains("keyring:dev.lazydb"));
}

#[test]
fn server_and_sqlite_forms_only_show_relevant_fields() {
    let mut mysql = App::new(Vec::new());
    mysql.update(Action::OpenProfileManager);
    mysql.update(Action::ProfileFocusField(ProfileField::Kind));
    mysql.update(Action::ProfileCycle(1));
    let mysql_output = render(&mysql, 120, 36);
    assert!(mysql_output.contains("MySQL"));
    assert!(mysql_output.contains("Host"));
    assert!(!mysql_output.contains("Default schema"));
    assert!(!mysql_output.contains("Memory database"));

    let mut sql_server = App::new(Vec::new());
    sql_server.update(Action::OpenProfileManager);
    sql_server.update(Action::ProfileFocusField(ProfileField::Kind));
    sql_server.update(Action::ProfileCycle(4));
    let sql_server_output = render(&sql_server, 120, 36);
    assert!(sql_server_output.contains("SQL Server"));
    assert!(sql_server_output.contains("Default schema"));
    assert!(sql_server_output.contains("dbo"));
    assert!(sql_server_output.contains("sqlserver://"));

    let mut sqlite_file = App::new(Vec::new());
    sqlite_file.update(Action::OpenProfileManager);
    sqlite_file.update(Action::ProfileFocusField(ProfileField::Kind));
    sqlite_file.update(Action::ProfileCycle(5));
    let sqlite_file_output = render(&sqlite_file, 120, 36);
    assert!(sqlite_file_output.contains("SQLite"));
    assert!(sqlite_file_output.contains("Path"));
    assert!(sqlite_file_output.contains("Memory database"));
    assert!(!sqlite_file_output.contains("Host"));
    assert!(!sqlite_file_output.contains("Password"));

    sqlite_file.update(Action::ProfileFocusField(ProfileField::SqliteMemory));
    sqlite_file.update(Action::ProfileToggle);
    let sqlite_memory_output = render(&sqlite_file, 120, 36);
    assert!(sqlite_memory_output.contains("Memory database"));
    assert!(!sqlite_memory_output.contains("Path"));
}

#[test]
fn profile_form_remains_actionable_in_compact_layout() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let output = render(&app, 80, 24);

    assert!(output.contains("NEW CONNECTION"));
    assert!(output.contains("PostgreSQL"), "{output}");
    assert!(output.contains("MySQL"), "{output}");
    assert!(output.contains("MariaDB"), "{output}");
    assert!(output.contains("Host"));
    assert!(output.contains("Password"));
    assert!(output.contains("URL") || output.contains("CONNECTION URL"));
    assert!(output.contains("Save"));
    assert!(output.contains("^T Test") || output.contains("Ctrl+T test"));
    assert!(output.contains("Enter save"));
}

#[test]
fn profile_form_only_highlights_the_focused_action_and_colors_test_errors_red() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::Name));
    app.profile_manager.as_mut().unwrap().set_message(
        lazydb::model::profile_manager::ProfileMessageLevel::Error,
        "authentication unavailable",
    );

    let (buffer, state) = render_buffer_with_icons(&app, 120, 36, IconSet::default());
    let save_connect = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::ProfileButton(ProfileButton::Save))
        .expect("save hit region");
    let test_button = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::ProfileButton(ProfileButton::Test))
        .expect("test hit region");

    assert_eq!(
        buffer[(save_connect.area.x, save_connect.area.y)].bg,
        buffer[(test_button.area.x, test_button.area.y)].bg
    );
    let output = (0..36)
        .map(|y| {
            (0..120)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(output.contains("authentication unavailable"));
    let error_row = (0..36)
        .find(|y| {
            (0..120)
                .map(|x| buffer[(x, *y)].symbol())
                .collect::<String>()
                .contains("authentication unavailable")
        })
        .expect("error row");
    assert!(
        (0..120).any(|x| buffer[(x, error_row)].fg == Color::Rgb(255, 107, 122)),
        "error row should use the error foreground"
    );
}

#[test]
fn driver_options_have_individual_targets_and_selected_style_survives_field_blur() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::Name));

    let (buffer, state) = render_buffer_with_icons(&app, 120, 24, IconSet::new(IconMode::Ascii));

    let options = [DatabaseKind::Postgres, DatabaseKind::MySql].map(|kind| {
        state
            .hit_regions
            .iter()
            .find(|region| region.target == HitTarget::ProfileDriver(kind))
            .unwrap()
    });
    assert!(
        options
            .windows(2)
            .all(|pair| pair[0].area.right() < pair[1].area.x)
    );
    let selected = options[0].area;
    let unselected = options[1].area;
    let theme = ui::theme::Theme::default();
    assert_eq!(buffer[(selected.x, selected.y)].bg, theme.accent);
    assert_ne!(buffer[(unselected.x, unselected.y)].bg, theme.accent);
}

#[test]
fn driver_options_use_database_icons_in_each_icon_mode() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let kinds = [
        DatabaseKind::Postgres,
        DatabaseKind::MySql,
        DatabaseKind::MariaDb,
        DatabaseKind::SqlServer,
        DatabaseKind::Sqlite,
        DatabaseKind::DuckDb,
        DatabaseKind::Redis,
        DatabaseKind::Oracle,
        DatabaseKind::ClickHouse,
        DatabaseKind::TiDb,
        DatabaseKind::Snowflake,
    ];

    for mode in [IconMode::NerdFont, IconMode::Unicode, IconMode::Ascii] {
        for kind in kinds {
            app.update(Action::ProfileSelectDriver(kind));
            let (output, state) = render_with_icons(&app, 100, 36, IconSet::new(mode));
            assert!(
                state
                    .hit_regions
                    .iter()
                    .any(|region| region.target == HitTarget::ProfileDriver(kind))
            );
            for region in &state.hit_regions {
                if let HitTarget::ProfileDriver(visible) = region.target {
                    assert_eq!(
                        lazydb::db::descriptor::descriptor(visible).category,
                        lazydb::db::descriptor::descriptor(kind).category
                    );
                }
            }
            let display_name = match kind {
                DatabaseKind::Postgres => "PostgreSQL",
                DatabaseKind::CockroachDb => "CockroachDB",
                DatabaseKind::MySql => "MySQL",
                DatabaseKind::MariaDb => "MariaDB",
                DatabaseKind::Oracle => "Oracle",
                DatabaseKind::SqlServer => "SQL Server",
                DatabaseKind::Sqlite => "SQLite",
                DatabaseKind::DuckDb => "DuckDB",
                DatabaseKind::Redis => "Redis",
                DatabaseKind::Valkey => "Valkey",
                DatabaseKind::MongoDb => "MongoDB",
                DatabaseKind::ClickHouse => "ClickHouse",
                DatabaseKind::TiDb => "TiDB",
                DatabaseKind::Snowflake => "Snowflake",
                DatabaseKind::BigQuery => "BigQuery",
                DatabaseKind::Elasticsearch => "Elasticsearch",
                DatabaseKind::OpenSearch => "OpenSearch",
            };
            let label = format!("{} {display_name}", IconSet::new(mode).database(kind));
            assert!(
                output.contains(&label),
                "missing {label:?} in {mode:?}: {output}"
            );
        }
    }
}

#[test]
fn profile_manager_renders_confirmation_busy_errors_and_warnings() {
    let profile = import_connection_url(":memory:", Some("throwaway"))
        .unwrap()
        .profile;
    let mut deleting = App::new(vec![profile]);
    deleting.update(Action::OpenProfileManager);
    deleting.update(Action::ProfileRequestDelete {
        profile_id: deleting.profiles[0].id,
    });
    let confirmation = render(&deleting, 100, 30);
    assert!(confirmation.contains("DELETE CONNECTION"));
    assert!(confirmation.contains("throwaway"));
    assert!(confirmation.contains("Delete permanently"));
    assert!(confirmation.contains("[ > Cancel ]"));

    let mut busy = App::new(Vec::new());
    busy.update(Action::OpenProfileManager);
    {
        let manager = busy.profile_manager.as_mut().unwrap();
        let draft = manager.draft.as_mut().unwrap();
        draft.name.set("busy");
        draft.database.set("app");
    }
    assert!(!busy.update(Action::ProfileTest).is_empty());
    assert_eq!(
        busy.profile_manager.as_ref().unwrap().operation,
        Some(ProfileOperation::Testing)
    );
    let (busy_output, busy_state) = render_with_state(&busy, 100, 30);
    assert!(busy_output.contains("TESTING CONNECTION"));
    assert!(busy_output.contains("BUSY"));
    assert!(!busy_state.hit_regions.iter().any(|region| {
        matches!(
            region.target,
            HitTarget::ProfileField(_)
                | HitTarget::ProfileDriver(_)
                | HitTarget::ProfileToggle(_)
                | HitTarget::ProfileButton(_)
        )
    }));

    let mut connecting = App::new(vec![
        import_connection_url(":memory:", Some("connecting"))
            .unwrap()
            .profile,
    ]);
    connecting.update(Action::OpenProfileManager);
    connecting.profile_manager.as_mut().unwrap().operation = Some(ProfileOperation::Connecting);
    let (_, connecting_state) = render_with_state(&connecting, 100, 30);
    assert!(!connecting_state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::ProfileField(_) | HitTarget::ProfileButton(_)
    )));

    let mut invalid = App::new(Vec::new());
    invalid.update(Action::OpenProfileManager);
    invalid.update(Action::ProfileSave { connect: false });
    let invalid_output = render(&invalid, 100, 30);
    assert!(invalid_output.contains("profile name is required"));

    invalid.profile_manager.as_mut().unwrap().message = Some(ProfileMessage::new(
        ProfileMessageLevel::Warning,
        "Native password store is unavailable; the password is session-only",
    ));
    let warning_output = render(&invalid, 100, 30);
    assert!(warning_output.contains("Native password store is unavailable"));
    assert!(warning_output.contains("session-only"));
}

#[test]
fn profile_category_controls_filter_drivers_and_keep_full_names_visible() {
    use lazydb::db::descriptor::DatabaseCategory;
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    for width in [56, 80, 100, 160] {
        app.update(Action::ProfileSelectCategory(
            DatabaseCategory::NonRelational,
        ));
        let (output, state) = render_with_icons(&app, width, 36, IconSet::new(IconMode::Ascii));
        assert!(output.contains("Non-relational"));
        assert!(output.contains("Redis"));
        assert!(state.hit_regions.iter().any(
            |region| region.target == HitTarget::ProfileCategory(DatabaseCategory::Relational)
        ));
        assert!(
            !state
                .hit_regions
                .iter()
                .any(|region| region.target == HitTarget::ProfileDriver(DatabaseKind::Postgres))
        );
        app.update(Action::ProfileSelectCategory(DatabaseCategory::Relational));
        for kind in [
            DatabaseKind::Postgres,
            DatabaseKind::SqlServer,
            DatabaseKind::Sqlite,
            DatabaseKind::TiDb,
        ] {
            app.update(Action::ProfileSelectDriver(kind));
            let (output, _) = render_with_icons(&app, width, 36, IconSet::new(IconMode::Ascii));
            assert!(
                output.contains(lazydb::db::descriptor::descriptor(kind).display_name),
                "{width}: {output}"
            );
        }
    }
}

#[test]
fn explorer_redis_icon_uses_the_driver_brand_color() {
    use ratatui::{Terminal, backend::TestBackend};
    let profile = import_connection_url("redis://localhost/0", Some("cache"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile]);
    let profile_id = app.profiles[0].id;
    app.explorer.normalized.add_profile_with_metadata(
        profile_id,
        "cache".into(),
        DatabaseKind::Redis,
        "localhost:6379".into(),
        lazydb::model::explorer::ProfileProvenance::Saved,
    );
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    let redis_color = IconSet::default().database_color(DatabaseKind::Redis);
    let found = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .any(|cell| cell.fg == redis_color);
    assert!(found);
}

#[test]
fn redis_browser_keys_and_preview_panels_show_local_focus() {
    let mut app = App::new(Vec::new());
    app.tabs.push(WorkspaceTab::RedisBrowser(
        lazydb::model::redis_browser::RedisBrowserTab::new(
            uuid::Uuid::from_u128(81),
            lazydb::db::redis::types::RedisTarget {
                profile_id: uuid::Uuid::from_u128(82),
                database: 0,
            },
        ),
    ));
    app.active_tab = app.tabs.len() - 1;
    app.focus = Focus::Results;
    let (keys_focused, _) = render_with_state(&app, 120, 32);
    let pattern = "Keys";
    assert!(keys_focused.contains(pattern));
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[app.active_tab] else {
        unreachable!()
    };
    tab.focus = lazydb::model::redis_browser::RedisBrowserFocus::Preview;
    let (preview_focused, _) = render_with_state(&app, 120, 32);
    assert!(preview_focused.contains("Select a key to preview"));
}

#[test]
fn redis_browser_tab_title_uses_its_connection_name() {
    let mut profile = import_connection_url("redis://localhost/0", Some("cache"))
        .unwrap()
        .profile;
    profile.id = uuid::Uuid::from_u128(83);
    let mut app = App::new(vec![profile]);
    app.tabs.push(WorkspaceTab::RedisBrowser(
        lazydb::model::redis_browser::RedisBrowserTab::new(
            uuid::Uuid::from_u128(84),
            lazydb::db::redis::types::RedisTarget {
                profile_id: uuid::Uuid::from_u128(83),
                database: 0,
            },
        ),
    ));
    app.active_tab = app.tabs.len() - 1;
    app.focus = Focus::Results;

    let output = render(&app, 120, 32);
    assert!(output.contains("db0@cache"));
    assert!(!output.contains("Redis @cache"));
    assert!(!output.contains("db0@Redis"));
}

#[test]
fn redis_browser_explains_not_loaded_loading_empty_and_failure_states() {
    use lazydb::model::keyspace::KeyspaceStatus;
    let mut profile = import_connection_url("redis://localhost/0", Some("cache"))
        .unwrap()
        .profile;
    profile.id = uuid::Uuid::from_u128(92);
    let mut app = App::new(vec![profile]);
    app.connection.profile_id = Some(uuid::Uuid::from_u128(92));
    app.connection.generation = 1;
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.active_workspace_profile = Some(uuid::Uuid::from_u128(92));
    app.explorer.normalized.add_profile_with_metadata(
        uuid::Uuid::from_u128(92),
        "cache".into(),
        DatabaseKind::Redis,
        "localhost:6379".into(),
        lazydb::model::explorer::ProfileProvenance::Saved,
    );
    app.explorer.active_profile = Some(uuid::Uuid::from_u128(92));
    let mut tab = lazydb::model::redis_browser::RedisBrowserTab::new(
        uuid::Uuid::from_u128(91),
        lazydb::db::redis::types::RedisTarget {
            profile_id: uuid::Uuid::from_u128(92),
            database: 0,
        },
    );
    app.tabs.push(WorkspaceTab::RedisBrowser(tab.clone()));
    app.active_tab = app.tabs.len() - 1;
    app.connection.target = Some(lazydb::model::execution_target::ExecutionTarget {
        profile_id: uuid::Uuid::from_u128(92),
        database: "0".into(),
        schema: None,
    });
    let initial = render(&app, 100, 28);
    assert!(initial.contains("Not loaded"), "{initial}");
    tab.keyspace.status = KeyspaceStatus::Loading;
    app.tabs[app.active_tab] = WorkspaceTab::RedisBrowser(tab.clone());
    assert!(render(&app, 100, 28).contains("Loading keys"));
    tab.keyspace.status = KeyspaceStatus::CompleteEmpty;
    app.tabs[app.active_tab] = WorkspaceTab::RedisBrowser(tab.clone());
    assert!(render(&app, 100, 28).contains("No matching keys"));
    tab.keyspace.status = KeyspaceStatus::Failed("NOPERM".into());
    app.tabs[app.active_tab] = WorkspaceTab::RedisBrowser(tab);
    let output = render(&app, 100, 28);
    assert!(output.contains("NOPERM"));
    assert!(output.contains("Retry"));
}

#[test]
fn redis_table_status_exposes_loaded_state_and_load_more_target() {
    use lazydb::db::redis::read::{
        RedisKeyMetadata, RedisPagePosition, RedisPageValue, RedisType, TtlState,
    };
    use lazydb::model::redis_browser::RedisValuePageState;

    let mut app = App::new(Vec::new());
    let mut tab = lazydb::model::redis_browser::RedisBrowserTab::new(
        uuid::Uuid::from_u128(93),
        lazydb::db::redis::types::RedisTarget {
            profile_id: uuid::Uuid::from_u128(94),
            database: 0,
        },
    );
    tab.format
        .select(lazydb::value_preview::PreviewFormat::TABLE);
    tab.value_page = RedisValuePageState::Ready(lazydb::db::redis::read::RedisValuePage {
        metadata: RedisKeyMetadata {
            key: lazydb::db::redis::types::RedisKeyId {
                target: tab.target.clone(),
                key: b"hash".to_vec(),
            },
            value_type: RedisType::Hash,
            ttl: TtlState::Persistent,
            memory_usage_bytes: None,
            value_size: Some(1),
        },
        position: RedisPagePosition::HashCursor(9),
        value: RedisPageValue::Hash(vec![(b"field".to_vec(), b"value".to_vec())]),
        truncated: false,
        complete: false,
        raw_bytes: 10,
        formatted_bytes: 10,
    });
    app.tabs.push(WorkspaceTab::RedisBrowser(tab));
    app.active_tab = app.tabs.len() - 1;
    app.focus = Focus::Results;

    let (output, state) = render_with_state(&app, 120, 32);
    assert!(
        output.contains("1 loaded") && output.contains("More available"),
        "{output}"
    );
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::RedisPreviewLoadMore(_)))
    );
}

#[test]
fn tiny_terminal_wins_over_profile_overlay() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    assert_eq!(
        app.profile_manager.as_ref().unwrap().page,
        ProfileManagerPage::Form
    );
    let output = render(&app, 40, 10);
    assert!(output.contains("TERMINAL TOO SMALL"));
    assert!(!output.contains("NEW CONNECTION"));
}

#[test]
fn omni_renders_above_underlying_overlay_with_its_own_cursor_and_hit_barrier() {
    let mut app = App::new(Vec::new());
    app.update(Action::ShowHelp);
    app.update(Action::OpenOmni);
    for character in "> format".chars() {
        app.update(Action::OmniEdit(
            lazydb::model::text_input::TextInputEdit::Insert(character),
        ));
    }

    let (output, state) = render_with_state(&app, 80, 24);
    assert!(output.contains("OMNI"));
    assert!(state.cursor.is_some());
    assert_eq!(state.target_at(0, 0), Some(&HitTarget::Omni));
    assert!(output.contains("Format SQL"));
}

#[test]
fn omni_keeps_result_text_and_bottom_border_colored() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenOmni);
    for character in "> format".chars() {
        app.update(Action::OmniEdit(
            lazydb::model::text_input::TextInputEdit::Insert(character),
        ));
    }

    let (output, _) = render_with_state(&app, 80, 24);
    assert!(output.contains("Format SQL"));
    let buffer = render_buffer(&app, 80, 24);
    let (x, y) = find_text_cell(&buffer, "Format SQL").expect("omni result");
    assert_ne!(buffer[(x, y)].fg, Color::Black);
}

#[test]
fn omni_tiny_terminal_is_safe_and_keeps_escape_available() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenOmni);
    let _output = render(&app, 9, 4);
    assert!(app.omni.is_some());
}

#[test]
fn disconnected_explorer_points_to_the_profile_manager() {
    let output = render(&App::new(Vec::new()), 120, 36);
    assert!(output.contains("No profiles"));
    assert!(output.contains("New connection"));
}

#[test]
fn first_launch_offers_connection_or_offline_sql_at_every_supported_width() {
    for (width, height) in [(56, 20), (80, 24), (120, 30), (160, 40)] {
        let mut app = App::new(vec![]);
        app.focus = Focus::Explorer;
        let (text, state) = render_with_state(&app, width, height);
        let body = text
            .lines()
            .take(height as usize - 1)
            .collect::<Vec<_>>()
            .join("\n");
        for hint in ["Enter New connection", "Tab Write SQL", "F2 Find"] {
            assert!(body.contains(hint), "{width} missing {hint}: {text}");
        }
        assert!(!text.contains("0-0 of 0"), "{text}");
        let mut keys = Keymap::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let click = |target: HitTarget| {
            let r = state
                .hit_regions
                .iter()
                .find(|r| r.target == target)
                .unwrap();
            map_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: r.area.x + r.area.width / 2,
                    row: r.area.y,
                    modifiers: KeyModifiers::NONE,
                },
                &state,
                &app,
            )
        };
        assert_eq!(
            click(HitTarget::ExplorerRow(ExplorerNodeId::EmptyProfiles)),
            Some(Action::ProfileStartNew)
        );
        for code in [KeyCode::Tab, KeyCode::F(2)] {
            assert_eq!(
                click(HitTarget::Shortcut(vec![key(code)])),
                keys.map(key(code), &app)
            );
        }
        let action = keys.map(key(KeyCode::Tab), &app).unwrap();
        assert!(app.update(action).is_empty());
        assert_eq!(app.focus, Focus::Editor);
        assert!(app.active_console().execution_target.is_none());
        assert!(app.connection.pending_generation.is_none());
    }
}

#[test]
fn an_offline_console_with_only_redis_profiles_does_not_offer_to_run_sql() {
    let profile = import_connection_url("redis://localhost/0", Some("cache"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile]);
    app.update(Action::NewConsole);
    app.focus = Focus::Editor;
    let output = render(&app, 120, 30);
    assert!(output.contains("Write SQL offline"), "{output}");
    assert!(output.contains("Shift-Tab Explorer"), "{output}");
    assert!(!output.contains("F5 Run"), "{output}");
}

#[test]
fn explorer_without_tabs_offers_the_next_action_on_compact_and_wide_screens() {
    let profile = import_connection_url(":memory:", Some("local"))
        .unwrap()
        .profile;
    let mut disconnected = App::new(vec![profile]);
    disconnected.focus = Focus::Explorer;
    let mut connected = fixture();
    connected.update(Action::CloseTab(connected.active_console().id));
    for (app, message) in [
        (&disconnected, "Select a connection"),
        (&connected, "Find a table"),
    ] {
        for width in [56, 80, 120, 160] {
            let (text, state) = render_with_state(app, width, 24);
            assert!(text.contains(message), "{width}: {text}");
            for (code, label, expected) in [
                (2, "F2 Find", Action::OpenOmni),
                (6, "F6 Consoles", Action::OpenSqlEditorList),
            ] {
                assert!(text.contains(label), "{width}: {text}");
                let keys = vec![KeyEvent::new(KeyCode::F(code), KeyModifiers::NONE)];
                let button = state
                    .hit_regions
                    .iter()
                    .find(|r| r.target == HitTarget::Shortcut(keys.clone()) && r.area.y < 23)
                    .unwrap();
                assert_eq!(
                    map_mouse(
                        MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column: button.area.x,
                            row: button.area.y,
                            modifiers: KeyModifiers::NONE,
                        },
                        &state,
                        app
                    ),
                    Some(expected)
                );
            }
        }
    }
}

#[test]
fn disconnected_workspace_without_profiles_renders_the_unbound_console() {
    let output = render(&App::new(Vec::new()), 120, 36);

    assert!(output.contains("SQL EDITOR"), "{output}");
    assert!(output.contains("console"), "{output}");
    assert!(!output.contains("NO CONNECTIONS YET"), "{output}");
    assert!(output.contains("OUTPUT"), "{output}");
}

#[test]
fn disconnected_workspace_with_profiles_prompts_for_connection() {
    let profile = import_connection_url(":memory:", Some("local"))
        .unwrap()
        .profile;
    let output = render(&App::new(vec![profile]), 120, 36);

    assert!(output.contains("NO ACTIVE CONNECTION"), "{output}");
    assert!(
        output.contains("Select a connection in Explorer"),
        "{output}"
    );
    assert!(output.contains("Enter"), "{output}");
    assert!(!output.contains("NO CONNECTIONS YET"), "{output}");
    assert!(!output.contains("no result"), "{output}");
}

#[test]
fn offline_console_renders_the_complete_workspace() {
    let profile = import_connection_url(":memory:", Some("local"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile]);
    app.reveal_startup_profile(None);
    app.update(Action::NewConsole);
    app.update(Action::ReplaceEditor("SELECT 1;".into()));

    let (output, state) = render_with_state(&app, 120, 36);

    assert!(output.contains("SELECT 1;"), "{output}");
    assert!(output.contains("SQL EDITOR"), "{output}");
    assert!(output.contains("OUTPUT"), "{output}");
    assert!(!output.contains("NO ACTIVE CONNECTION"), "{output}");
    assert!(state.editor_viewport.is_some());
}

#[test]
fn closing_last_tab_restores_empty_workspace_and_reopens_console() {
    let mut app = fixture();
    let connection = app.connection.active_identity();
    let session_count = app.sessions.iter().count();
    let tab_id = app.active_console().id;

    let (before, _) = render_with_state(&app, 120, 36);
    assert!(before.contains("DATA"), "{before}");
    assert!(before.contains("OUTPUT"), "{before}");

    app.update(Action::CloseTab(tab_id));

    let (empty, state) = render_with_state(&app, 120, 36);
    assert!(empty.contains("NO OPEN TABS"), "{empty}");
    assert!(!empty.contains("DATA"), "{empty}");
    assert!(!empty.contains("OUTPUT"), "{empty}");
    assert!(!empty.contains("no result"), "{empty}");
    assert!(!empty.contains("SQL EDITOR"), "{empty}");
    assert!(app.tabs.is_empty());
    assert_eq!(app.focus, Focus::Explorer);
    assert_eq!(app.connection.active_identity(), connection);
    assert_eq!(app.sessions.iter().count(), session_count);
    assert!(state.editor_viewport.is_none());
    assert!(state.output_viewport.is_none());
    assert!(state.grid_viewport.is_none());
    assert!(state.cursor.is_none());
    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::Focus(Focus::Editor)
            | HitTarget::Focus(Focus::Results)
            | HitTarget::ResultView(_)
            | HitTarget::PaneResize(PaneSplit::EditorHeight)
    )));
    assert!(
        state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::Focus(Focus::Explorer))
    );

    app.update(Action::NewConsole);
    let (reopened, reopened_state) = render_with_state(&app, 120, 36);
    assert!(!reopened.contains("NO OPEN TABS"), "{reopened}");
    assert!(reopened.contains("SQL EDITOR"), "{reopened}");
    assert!(reopened.contains("DATA"), "{reopened}");
    assert!(reopened.contains("OUTPUT"), "{reopened}");
    assert!(reopened_state.editor_viewport.is_some());
}

#[test]
fn empty_workspace_keeps_empty_state_when_connection_status_changes() {
    let mut app = fixture();
    let tab_id = app.active_console().id;
    app.update(Action::CloseTab(tab_id));
    app.connection.status = ConnectionStatus::Disconnected;

    let (output, state) = render_with_state(&app, 120, 36);

    assert!(output.contains("NO OPEN TABS"), "{output}");
    assert!(!output.contains("NO ACTIVE CONNECTION"), "{output}");
    assert!(!output.contains("DATA"), "{output}");
    assert!(!output.contains("OUTPUT"), "{output}");
    assert!(!state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::Focus(Focus::Editor) | HitTarget::Focus(Focus::Results)
    )));
}

#[test]
fn empty_workspace_respects_compact_and_tiny_layouts() {
    let mut app = fixture();
    let tab_id = app.active_console().id;
    app.update(Action::CloseTab(tab_id));

    let (wide, _) = render_with_state(&app, 180, 40);
    assert!(wide.contains("NO OPEN TABS"), "{wide}");
    assert!(!wide.contains("DATA"), "{wide}");
    assert!(!wide.contains("OUTPUT"), "{wide}");

    let (compact, _) = render_with_state(&app, 80, 24);
    assert!(!compact.contains("DATA"), "{compact}");
    assert!(!compact.contains("OUTPUT"), "{compact}");
    assert!(!compact.contains("SQL EDITOR"), "{compact}");

    let tiny = render(&app, 40, 10);
    assert!(tiny.contains("TERMINAL TOO SMALL"), "{tiny}");
    assert!(!tiny.contains("DATA"), "{tiny}");
    assert!(!tiny.contains("OUTPUT"), "{tiny}");
}

#[test]
fn disconnected_workspace_keeps_actionable_copy_at_compact_sizes() {
    let no_profiles = App::new(Vec::new());
    let no_profiles_output = render(&no_profiles, 80, 24);
    assert!(
        no_profiles_output.contains("SQL EDITOR"),
        "{no_profiles_output}"
    );
    assert!(
        no_profiles_output.contains("NO TARGET"),
        "{no_profiles_output}"
    );
    assert!(
        !no_profiles_output.contains("no result"),
        "{no_profiles_output}"
    );

    let profile = import_connection_url(":memory:", Some("local"))
        .unwrap()
        .profile;
    let with_profile_output = render(&App::new(vec![profile]), 80, 24);
    assert!(
        with_profile_output.contains("NO ACTIVE CONNECTION"),
        "{with_profile_output}"
    );
    assert!(
        with_profile_output.contains("Select a connection"),
        "{with_profile_output}"
    );
    assert!(
        !with_profile_output.contains("no result"),
        "{with_profile_output}"
    );
}

#[test]
fn tiny_disconnected_terminal_keeps_the_global_size_fallback() {
    let output = render(&App::new(Vec::new()), 40, 10);

    assert!(output.contains("TERMINAL TOO SMALL"), "{output}");
    assert!(!output.contains("NO CONNECTIONS YET"), "{output}");
    assert!(!output.contains("NO ACTIVE CONNECTION"), "{output}");
}

#[test]
fn explorer_root_projection_keeps_ordered_roots_visible() {
    let profiles = (0..7)
        .map(|index| {
            import_connection_url(":memory:", Some(&format!("profile-{index:02}")))
                .unwrap()
                .profile
        })
        .collect();
    let mut app = App::new(profiles);
    app.focus = Focus::Explorer;
    let (output, state) = render_with_state(&app, 120, 36);
    assert!(output.contains("profile-00"));
    assert!(state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::ExplorerRow(ExplorerNodeId::Profile(_))
    )));
}

#[test]
fn minimum_supported_form_scrolls_to_the_selected_field() {
    let mut app = App::new(Vec::new());
    app.focus = Focus::Explorer;
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::PasswordStorage));

    let (output, state) = render_with_state(&app, 56, 16);
    assert!(output.contains("Password storage"));
    assert!(output.contains("Esc cancel") || output.contains("Esc Close"));
    assert!(
        state.hit_regions.iter().any(|region| {
            region.target == HitTarget::ProfileField(ProfileField::PasswordStorage)
        })
    );
}

#[test]
fn hostile_and_long_form_values_render_safely_at_the_cursor() {
    let mut hostile = App::new(Vec::new());
    hostile.update(Action::OpenProfileManager);
    hostile.update(Action::ProfileFocusField(ProfileField::Name));
    hostile.update(Action::ProfilePaste("\n\u{1b}".into()));
    let (hostile_output, hostile_state) = render_with_state(&hostile, 80, 24);
    assert!(hostile_output.contains("<LF><ESC>"));
    assert_eq!(
        hostile_state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Bar)
    );
    assert!(hostile_state.cursor.unwrap().position.x < 80);

    let mut long = App::new(Vec::new());
    long.update(Action::OpenProfileManager);
    long.update(Action::ProfileFocusField(ProfileField::Name));
    long.profile_manager
        .as_mut()
        .unwrap()
        .draft
        .as_mut()
        .unwrap()
        .name
        .set(format!("{}VISIBLE-END", "prefix-".repeat(20)));
    let (long_output, long_state) = render_with_state(&long, 80, 24);
    assert!(long_output.contains("VISIBLE-END"));
    assert_eq!(
        long_state.cursor.map(|cursor| cursor.style),
        Some(lazydb::ui::CursorStyle::Bar)
    );
    assert!(long_state.cursor.unwrap().position.x < 80);
}

#[test]
fn profile_modal_hides_the_workspace_cursor_unless_editing_text() {
    let mut list = fixture();
    list.update(lazydb::action::Action::EditorKey(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ),
    ));
    list.update(Action::OpenProfileManager);
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &list, &mut state))
        .unwrap();
    assert!(!terminal.backend().cursor_visible());

    list.update(Action::ProfileStartEdit {
        profile_id: list.profiles[0].id,
    });
    list.update(Action::ProfileFocusField(ProfileField::Name));
    terminal
        .draw(|frame| ui::render_with_state(frame, &list, &mut state))
        .unwrap();
    assert!(terminal.backend().cursor_visible());
}

#[test]
fn empty_profile_list_only_exposes_actionable_buttons() {
    let app = App::new(Vec::new());
    let (_, state) = render_with_state(&app, 120, 36);
    assert!(state.hit_regions.iter().any(|region| matches!(
        region.target,
        HitTarget::ExplorerRow(ExplorerNodeId::EmptyProfiles)
    )));
}

#[test]
fn editor_snapshot_projects_hostile_controls_to_inert_display_text() {
    let mut app = App::new(Vec::new());
    app.update(Action::ReplaceEditor(
        "safe\u{1b}]52;c;secret\u{7}\u{1b}[2J\u{00}\tend".into(),
    ));
    let snapshot = app
        .active_editor_render_snapshot(lazydb::model::editor::EditorViewport {
            width: 80,
            height: 4,
        })
        .unwrap();
    let display = snapshot.lines[0].spans[0].text.as_str();
    assert!(!display.contains('\u{1b}'));
    assert!(display.contains("<ESC>"));
    assert!(display.contains("<0x07>"));
    assert!(display.contains("<0x00>"));
    assert!(display.ends_with("end"));
    let output = render(&app, 80, 24);
    assert!(!output.contains('\u{1b}'));
    assert!(!output.contains('\u{7}'));
    assert!(output.contains("SQL EDITOR"));
}

#[test]
fn editor_snapshot_maps_cjk_emoji_and_tabs_to_display_cells() {
    let mut app = App::new(Vec::new());
    app.update(Action::ReplaceEditor("数据🙂\tX".into()));
    let snapshot = app
        .active_editor_render_snapshot(lazydb::model::editor::EditorViewport {
            width: 40,
            height: 4,
        })
        .unwrap();
    assert_eq!(
        snapshot.lines[0].source_to_display_cells,
        vec![0, 2, 4, 6, 8, 9]
    );
    assert_eq!(snapshot.cursor_screen_cell, Some((0, 0)));

    for _ in 0..3 {
        app.update(Action::EditorKey(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('l'),
            crossterm::event::KeyModifiers::NONE,
        )));
    }
    let snapshot = app
        .active_editor_render_snapshot(lazydb::model::editor::EditorViewport {
            width: 40,
            height: 4,
        })
        .unwrap();
    assert_eq!(snapshot.cursor_screen_cell, Some((6, 0)));
}

#[test]
fn editor_snapshot_scrolls_without_projecting_offscreen_lines() {
    let mut app = App::new(Vec::new());
    let text = (0..10_000)
        .map(|line| format!("line-{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.update(Action::ReplaceEditor(text));
    app.update(Action::EditorScroll {
        rows: 5_000,
        columns: 0,
    });
    let snapshot = app
        .active_editor_render_snapshot(lazydb::model::editor::EditorViewport {
            width: 40,
            height: 3,
        })
        .unwrap();
    assert_eq!(snapshot.first_line, 5_000);
    assert_eq!(snapshot.lines.len(), 5);
    assert_eq!(snapshot.lines[0].line, 5_000);
    assert!(!snapshot.lines[0].spans[0].text.contains("line-4999"));
}

#[test]
fn explorer_renders_users_and_roles_group_with_distinct_icons_and_colors() {
    use lazydb::db::principal::{
        PrincipalEntry, PrincipalId, PrincipalKind, PrincipalPage, PrincipalScope,
    };

    let mut app = fixture();
    let profile_id = app.profiles[0].id;
    app.explorer
        .normalized
        .expanded
        .insert(ExplorerNodeId::PrincipalGroup { profile_id });
    let entry = |native_id: &str, name: &str, kind: PrincipalKind| PrincipalEntry {
        id: PrincipalId {
            profile_id,
            scope: PrincipalScope::Cluster,
            native_id: native_id.to_owned(),
            host: None,
        },
        kind,
        name: name.to_owned(),
        native_kind: "role".to_owned(),
        system: false,
    };
    app.explorer
        .normalized
        .profiles
        .get_mut(&profile_id)
        .unwrap()
        .set_principals(PrincipalPage {
            connection: ConnectionIdentity {
                profile_id,
                generation: 1,
            },
            entries: vec![
                entry("1", "Ada", PrincipalKind::User),
                entry("2", "auditors", PrincipalKind::Role),
            ],
            complete: true,
        });

    app.focus = Focus::Explorer;
    let (buffer, _) = render_buffer_with_icons(&app, 80, 24, IconSet::new(IconMode::Ascii));
    let (group_x, group_y) = find_text_cell(&buffer, "UR").expect("group icon");
    assert!(find_text_cell(&buffer, "Users & Roles").is_some());
    let (user_x, user_y) = find_text_cell(&buffer, "US").expect("user icon");
    let (role_x, role_y) = find_text_cell(&buffer, "RL").expect("role icon");

    assert_eq!(buffer[(group_x, group_y)].fg, Color::Rgb(99, 230, 216));
    assert_eq!(buffer[(user_x, user_y)].fg, Color::Rgb(101, 167, 255));
    assert_eq!(buffer[(role_x, role_y)].fg, Color::Rgb(199, 146, 234));
    assert!(find_text_cell(&buffer, "Ada").is_some());
    assert!(find_text_cell(&buffer, "auditors").is_some());

    // Unicode and NerdFont modes keep a distinct glyph per node as well.
    let (unicode, _) = render_buffer_with_icons(&app, 80, 24, IconSet::new(IconMode::Unicode));
    assert!(find_text_cell(&unicode, "♟").is_some());
    assert!(find_text_cell(&unicode, "●").is_some());
    assert!(find_text_cell(&unicode, "◇").is_some());
}

#[test]
fn mongodb_browser_grid_shows_document_fields_not_only_identifiers() {
    use lazydb::db::mongodb::types::{MongoDocument, MongoDocumentPage, MongoNamespace};
    use lazydb::model::mongodb_browser::{MongoBrowserTab, MongoPageState};

    let mut app = App::new(Vec::new());
    let mut tab = MongoBrowserTab::new(
        uuid::Uuid::from_u128(7),
        MongoNamespace::collection("speedbike_db", "categories"),
    );
    let first_id = mongodb::bson::oid::ObjectId::new();
    tab.page = MongoPageState::Ready(MongoDocumentPage {
        documents: [
            mongodb::bson::doc! {"_id": first_id, "name": "Ruedas Pro", "price": 1200_i32},
            mongodb::bson::doc! {"_id": mongodb::bson::oid::ObjectId::new(), "name": "Freno XT", "price": 850_i32},
        ]
        .into_iter()
        .map(|bson| MongoDocument {
            raw: mongodb::bson::raw::RawDocumentBuf::from_bytes(
                mongodb::bson::to_vec(&bson).unwrap(),
            )
            .unwrap(),
            bson,
            editable: true,
        })
        .collect(),
        next_offset: None,
        truncated: false,
        oversized_document: false,
        bytes: 128,
    });
    app.tabs.push(WorkspaceTab::MongoBrowser(tab));
    app.active_tab = app.tabs.len() - 1;

    let output = render(&app, 200, 30);

    // Panes share each terminal row, so assertions look for the pane segment
    // that holds the grid instead of assuming a fixed pane order.
    let header = output
        .lines()
        .flat_map(|line| line.split('│'))
        .find(|pane| pane.contains('#') && pane.contains("name") && pane.contains("price"))
        .unwrap_or_else(|| panic!("no grid header row naming the fields in:\n{output}"));
    assert!(header.contains("_id"), "{header}");
    let row = output
        .lines()
        .flat_map(|line| line.split('│'))
        .find(|pane| pane.contains("Ruedas Pro"))
        .unwrap_or_else(|| panic!("no grid row for the first document in:\n{output}"));
    assert!(row.contains("1200"), "{row}");
    assert!(row.contains(&first_id.to_hex()), "{row}");
    assert!(!row.contains("ObjectId"), "{row}");
    assert!(
        output
            .lines()
            .flat_map(|line| line.split('│'))
            .any(|pane| pane.contains("Freno XT") && pane.contains("850")),
        "{output}"
    );
}

#[test]
fn mongodb_browser_filter_bar_does_not_overlap_pane_titles() {
    use lazydb::db::mongodb::types::{MongoDocumentPage, MongoNamespace};
    use lazydb::model::mongodb_browser::{MongoBrowserTab, MongoPageState};

    let mut app = App::new(Vec::new());
    let mut tab = MongoBrowserTab::new(
        uuid::Uuid::from_u128(8),
        MongoNamespace::collection("speedbike_db", "users"),
    );
    tab.page = MongoPageState::Ready(MongoDocumentPage {
        documents: Vec::new(),
        next_offset: None,
        truncated: false,
        oversized_document: false,
        bytes: 0,
    });
    app.tabs.push(WorkspaceTab::MongoBrowser(tab));
    app.active_tab = app.tabs.len() - 1;

    let output = render(&app, 160, 30);

    let filter_row = output
        .lines()
        .find(|line| line.contains("Projection:"))
        .expect("the filter bar row");
    assert!(
        !filter_row.contains("Canonical EJSON"),
        "the filter bar must not paint over the inspector title: {filter_row}"
    );
}

fn mongodb_browser_app(documents: usize) -> App {
    use lazydb::db::mongodb::types::{MongoDocument, MongoDocumentPage, MongoNamespace};
    use lazydb::model::explorer::{ProfilePlacement, ProfileProvenance};
    use lazydb::model::mongodb_browser::{MongoBrowserTab, MongoPageState};
    use lazydb::profile::DatabaseKind;

    let profile_id = uuid::Uuid::from_u128(11);
    let mut app = App::new(Vec::new());
    app.explorer.normalized.add_profile_with_placement(
        profile_id,
        "speedbike".into(),
        DatabaseKind::MongoDb,
        "cluster0.example.net".into(),
        ProfileProvenance::Saved,
        ProfilePlacement::Global,
    );
    let mut tab = MongoBrowserTab::new(
        profile_id,
        MongoNamespace::collection("speedbike_db", "rankings"),
    );
    tab.page = MongoPageState::Ready(MongoDocumentPage {
        documents: (0..documents)
            .map(|index| {
                let bson = mongodb::bson::doc! {"_id": index as i32, "position": index as i64};
                MongoDocument {
                    raw: mongodb::bson::raw::RawDocumentBuf::from_bytes(
                        mongodb::bson::to_vec(&bson).unwrap(),
                    )
                    .unwrap(),
                    bson,
                    editable: true,
                }
            })
            .collect(),
        next_offset: None,
        truncated: false,
        oversized_document: false,
        bytes: 64,
    });
    app.tabs.push(WorkspaceTab::MongoBrowser(tab));
    app.active_tab = app.tabs.len() - 1;
    app
}

#[test]
fn mongodb_browser_keeps_the_explorer_visible() {
    let app = mongodb_browser_app(2);

    let output = render(&app, 160, 30);

    assert!(
        output.contains("GLOBAL"),
        "the explorer must keep rendering next to a mongodb browser tab:\n{output}"
    );
}

#[test]
fn mongodb_browser_hides_the_inspector_until_requested() {
    let mut app = mongodb_browser_app(2);

    let output = render(&app, 160, 30);
    assert!(
        !output.contains("Canonical EJSON"),
        "the document inspector must stay hidden by default:\n{output}"
    );

    app.update(Action::MongoToggleInspector);
    let output = render(&app, 160, 30);
    assert!(
        output.contains("Canonical EJSON"),
        "toggling must reveal the document inspector:\n{output}"
    );
}

#[test]
fn search_rest_consoles_and_index_previews_hide_sql_controls() {
    use lazydb::model::{
        execution_target::ExecutionTarget, relation::RelationView, tab::ResultView,
    };
    for url in ["elasticsearch://localhost", "opensearch://localhost"] {
        let profile = import_connection_url(url, Some("search")).unwrap().profile;
        let profile_id = profile.id;
        let target = ExecutionTarget::from_profile(&profile);
        let mut app = App::new(vec![profile]);
        app.update(Action::NewUnboundConsoleNamed("REST".into()));
        app.active_console_mut().execution_target = Some(target);
        app.active_console_mut().result_view = ResultView::Data;
        let (output, _) = render_with_state(&app, 140, 40);
        assert!(output.contains("REST CONSOLE"), "{output}");
        assert!(!output.contains("WHERE"), "{output}");
        assert!(!output.contains("ORDER BY"), "{output}");
        assert!(!output.contains("TX AUTO"), "{output}");
        let mut relation = RelationTab::new("books");
        relation.descriptor.key.profile_id = profile_id;
        relation.data = lazydb::model::relation::RelationLoad::Ready(
            lazydb::model::relation::OwnedSnapshot::new(
                lazydb::db::RelationPreview {
                    sql: "POST /books/_search\n{}".into(),
                    result: lazydb::db::query::QueryOutcome {
                        result_sets: vec![lazydb::db::query::ResultSet {
                            columns: vec![lazydb::db::query::ColumnMeta {
                                name: "_source".into(),
                                type_name: "JSON".into(),
                            }],
                            rows: vec![vec![lazydb::db::value::CellValue::Text("{}".into())]],
                            affected_rows: 0,
                        }],
                        stats: lazydb::db::query::QueryStats::new(
                            Duration::ZERO,
                            Duration::ZERO,
                            1,
                        ),
                    },
                    pagination: lazydb::model::pagination::ResultPagination::from_page(
                        lazydb::model::pagination::PageRequest::first(
                            lazydb::model::pagination::PageSize::Ten,
                        ),
                        1,
                    ),
                    row_versions: None,
                },
                lazydb::identity::ConnectionIdentity {
                    profile_id,
                    generation: 1,
                },
                app.profiles[0].catalog_scope.clone(),
            ),
        );
        app.tabs.push(WorkspaceTab::Relation(relation));
        app.active_tab = app.tabs.len() - 1;
        let (output, state) = render_with_state(&app, 140, 40);
        assert!(!output.contains("WHERE"), "{output}");
        assert!(!output.contains("ORDER BY"), "{output}");
        assert!(
            !state
                .hit_regions
                .iter()
                .any(|region| matches!(region.target, HitTarget::RelationView(RelationView::Ddl)))
        );
        assert!(
            !state
                .hit_regions
                .iter()
                .any(|region| matches!(region.target, HitTarget::GridColumnSort(_)))
        );
        assert!(
            app.update(Action::SetRelationView(RelationView::Ddl))
                .is_empty()
        );
        assert!(
            matches!(app.tabs.get(app.active_tab), Some(WorkspaceTab::Relation(tab)) if tab.view == RelationView::Data)
        );
    }
}

#[test]
fn opensearch_driver_icon_is_distinct_in_every_mode() {
    for mode in [IconMode::Ascii, IconMode::Unicode, IconMode::NerdFont] {
        let icons = IconSet::new(mode);
        assert_eq!(icons.database(DatabaseKind::OpenSearch), "OS");
        assert_ne!(
            icons.database(DatabaseKind::OpenSearch),
            icons.database(DatabaseKind::Elasticsearch)
        );
    }
}
