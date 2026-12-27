use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};
use lazydb::{
    action::{Action, Command},
    app::App,
    db::{
        mongodb::monitor::{MongoMonitorError, MongoMonitorSnapshot},
        monitor::{MonitorSnapshot, MonitorVisibility, ProcessSnapshot},
    },
    identity::ConnectionIdentity,
    model::{
        dashboard::{DashboardPage, DashboardTab, MongoDashboardTab},
        tab::WorkspaceTab,
        workspace::{ConnectionStatus, Focus},
    },
    profile::import_connection_url,
    ui::{HitTarget, UiState, render_with_state},
};
use ratatui::{Terminal, backend::TestBackend};

const SAMPLE: u64 = 1_740_000_123_000;

fn stamp() -> String {
    DateTime::<Local>::from(SystemTime::UNIX_EPOCH + Duration::from_millis(SAMPLE))
        .format("%H:%M:%S")
        .to_string()
}

fn render(app: &App, width: u16) -> (String, UiState) {
    let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| render_with_state(frame, app, &mut state))
        .unwrap();
    let output = terminal
        .backend()
        .buffer()
        .content()
        .chunks(width.into())
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    (output, state)
}

fn dashboard(url: &str, page: DashboardPage) -> (App, ConnectionIdentity) {
    let profile = import_connection_url(url, Some("monitor")).unwrap().profile;
    let connection = ConnectionIdentity {
        profile_id: profile.id,
        generation: 1,
    };
    let mut app = App::new(vec![profile]);
    app.connection.status = ConnectionStatus::Connected;
    app.connection.profile_id = Some(connection.profile_id);
    app.connection.generation = connection.generation;
    let mut tab = DashboardTab::new();
    tab.connection = Some(connection);
    tab.page = page;
    app.tabs = vec![WorkspaceTab::Dashboard(tab)];
    app.active_tab = 0;
    app.focus = Focus::Results;
    (app, connection)
}

fn load_sample(app: &mut App, connection: ConnectionIdentity) {
    app.update(Action::DashboardMetricsLoaded {
        tab_id: app.tabs[0].id(),
        tab_generation: 0,
        connection,
        snapshot: MonitorSnapshot {
            server_time_millis: SAMPLE,
            server_generation: 1,
            values: Default::default(),
            redis_details: None,
            visibility: MonitorVisibility::Unknown,
        },
    });
}

#[test]
fn process_page_only_requests_the_owning_connection_and_never_sticks_while_offline() {
    let (mut app, connection) = dashboard("postgres://localhost/db", DashboardPage::Overview);
    for profile_id in [None, Some(uuid::Uuid::new_v4())] {
        app.connection.profile_id = profile_id;
        assert!(
            app.update(Action::DashboardSetPage(DashboardPage::Processes))
                .is_empty()
        );
        assert!(app.update(Action::DashboardRefresh).is_empty());
        assert!(app.dashboard_refresh_commands(1).is_empty());
        let WorkspaceTab::Dashboard(tab) = &app.tabs[0] else {
            unreachable!()
        };
        assert!(!tab.process_loading && !tab.loading);
        assert_eq!(tab.connection, Some(connection));
    }
    app.connection.profile_id = Some(connection.profile_id);
    let commands = app.update(Action::DashboardRefresh);
    assert!(commands.iter().any(|cmd| matches!(
        cmd, Command::LoadDashboardProcesses { connection: target, .. } if *target == connection
    )));
    assert!(
        app.update(Action::DashboardSetPage(DashboardPage::Processes))
            .is_empty()
    );
}

#[test]
fn reconnect_restarts_inflight_dashboard_requests_and_drops_late_samples() {
    let (mut app, connection) = dashboard("postgres://localhost/db", DashboardPage::Processes);
    load_sample(&mut app, connection);
    assert_eq!(app.dashboard_refresh_commands(100).len(), 2);
    app.connection.generation += 1;
    let current = app.connection.active_identity().unwrap();
    let commands = app.dashboard_refresh_commands(101);
    assert!(matches!(commands.as_slice(),
        [Command::LoadDashboardMetrics { connection: metrics, .. },
         Command::LoadDashboardProcesses { connection: processes, .. }]
            if *metrics == current && *processes == current
    ));
    load_sample(&mut app, connection);
    app.update(Action::DashboardProcessesFailed {
        tab_id: app.tabs[0].id(),
        tab_generation: 0,
        connection,
        message: "old error".into(),
    });
    let WorkspaceTab::Dashboard(tab) = &app.tabs[0] else {
        unreachable!()
    };
    assert!(tab.latest.is_none() && tab.process_error.is_none());
    assert!(tab.loading && tab.process_loading);
    load_sample(&mut app, current);
    assert!(render(&app, 80).0.contains(&stamp()));
}

#[test]
fn failed_refresh_keeps_the_last_sample_and_the_polling_state_on_each_dashboard() {
    for (url, page) in [
        ("postgres://localhost/db", DashboardPage::Overview),
        ("redis://localhost/0", DashboardPage::Overview),
        ("redis://localhost/0", DashboardPage::Info),
    ] {
        let (mut app, connection) = dashboard(url, page);
        assert!(render(&app, 80).0.contains("No sample"));
        load_sample(&mut app, connection);
        app.update(Action::DashboardTogglePolling);
        app.update(Action::DashboardMetadataFailed {
            tab_id: app.tabs[0].id(),
            tab_generation: 0,
            connection,
            message: "permission denied".into(),
        });
        assert!(render(&app, 80).0.contains("permission denied"));
        app.update(Action::DashboardMetricsFailed {
            tab_id: app.tabs[0].id(),
            tab_generation: 0,
            connection,
            message: "timeout while reading a long server response".into(),
        });
        for width in [56, 80, 120, 160] {
            let (text, state) = render(&app, width);
            assert!(
                text.contains("PAUSED")
                    && text.contains(&stamp())
                    && text.contains("Refresh failed"),
                "{text}"
            );
            assert!(state.hit_regions.iter().any(|hit| matches!(&hit.target,
                HitTarget::OpenTextDetail(detail) if detail.title == "Dashboard status"
                && detail.copy_text.contains("permission denied")
                && detail.copy_text.contains("long server response"))));
            if url.starts_with("postgres") {
                assert!(
                    text.contains("Overview") && text.contains("ProcessList"),
                    "{text}"
                );
            } else {
                assert!(
                    text.contains("INFO unavailable") && !text.contains("Waiting for INFO"),
                    "{text}"
                );
            }
        }
        load_sample(&mut app, connection);
        let text = render(&app, 80).0;
        assert!(!text.contains("Refresh failed") && text.contains("permission denied"));
    }
}

#[test]
fn metric_response_does_not_clear_restricted_empty_process_list() {
    let (mut app, connection) = dashboard("postgres://localhost/db", DashboardPage::Processes);
    let tab_id = app.tabs[0].id();
    app.update(Action::DashboardProcessesLoaded {
        tab_id,
        tab_generation: 0,
        connection,
        snapshot: ProcessSnapshot {
            rows: vec![],
            truncated: false,
            visibility: MonitorVisibility::Restricted,
        },
    });
    load_sample(&mut app, connection);
    let text = render(&app, 56).0;
    assert!(
        text.contains("Visibility: restricted") && !text.contains("No process sample"),
        "{text}"
    );
    app.update(Action::DashboardProcessesFailed {
        tab_id,
        tab_generation: 0,
        connection,
        message: "permission denied".into(),
    });
    let text = render(&app, 56).0;
    assert!(
        text.contains("Previous list · restricted") && text.contains("permission denied"),
        "{text}"
    );
}

#[test]
fn mongo_monitor_uses_only_the_selected_database_session_and_marks_previous_samples() {
    let (mut app, connection) = dashboard("mongodb://localhost/other", DashboardPage::Overview);
    let mut tab = MongoDashboardTab::new(connection.profile_id, "db");
    tab.snapshot = Some(MongoMonitorSnapshot {
        sampled_at: SystemTime::UNIX_EPOCH + Duration::from_millis(SAMPLE),
        ..Default::default()
    });
    app.tabs = vec![WorkspaceTab::MongoDashboard(Box::new(tab))];
    for (database, generation) in [("other", 1), ("db", 2)] {
        let identity = ConnectionIdentity {
            profile_id: connection.profile_id,
            generation,
        };
        let mut target =
            lazydb::model::execution_target::ExecutionTarget::from_profile(&app.profiles[0]);
        target.database = database.into();
        app.sessions.register_attempt(target, identity);
        assert!(app.sessions.accept_success(
            identity,
            lazydb::db::ServerInfo {
                kind: lazydb::profile::DatabaseKind::MongoDb,
                version: "8".into(),
                database: database.into(),
                current_user: None,
            },
            Default::default()
        ));
        if database == "other" {
            assert!(app.update(Action::MongoMonitorRefresh).is_empty());
            let (text, _) = render(&app, 56);
            assert!(
                text.contains("Refresh failed") && text.contains(&stamp()),
                "{text}"
            );
            assert!(
                text.contains("connection is not active") && !text.contains("Sampling"),
                "{text}"
            );
        }
    }
    let request = app.update(Action::MongoMonitorRefresh);
    let [
        Command::RefreshMongoMonitor {
            generation,
            connection_generation: 2,
            ..
        },
    ] = request.as_slice()
    else {
        panic!("expected database-specific monitor refresh, got {request:?}");
    };
    app.update(Action::MongoMonitorFailed {
        profile_id: connection.profile_id,
        generation: *generation,
        connection_generation: 2,
        database: "db".into(),
        message: "monitor unavailable".into(),
    });
    let (text, _) = render(&app, 80);
    assert!(
        text.contains("monitor unavailable") && text.contains(&stamp()),
        "{text}"
    );
    let retry = app.update(Action::MongoMonitorRefresh);
    let [Command::RefreshMongoMonitor { generation, .. }] = retry.as_slice() else {
        unreachable!()
    };
    app.update(Action::MongoMonitorCompleted {
        profile_id: connection.profile_id,
        generation: *generation,
        connection_generation: 2,
        database: "db".into(),
        snapshot: Default::default(),
    });
    let (text, _) = render(&app, 80);
    assert!(
        !text.contains("Refresh failed") && !text.contains("monitor unavailable"),
        "{text}"
    );
}

#[test]
fn mongo_partial_sample_explains_unavailable_operations_instead_of_reporting_zero() {
    let mut app = App::new(vec![]);
    let mut tab = MongoDashboardTab::new(uuid::Uuid::new_v4(), "db");
    tab.snapshot = Some(MongoMonitorSnapshot {
        sampled_at: SystemTime::UNIX_EPOCH + Duration::from_millis(SAMPLE),
        server_status: Some(Default::default()),
        errors: vec![MongoMonitorError {
            command: "currentOp",
            message: "unauthorized".into(),
        }],
        ..Default::default()
    });
    tab.errors.push("currentOp: unauthorized".into());
    app.tabs = vec![WorkspaceTab::MongoDashboard(Box::new(tab))];
    app.active_tab = 0;
    app.focus = Focus::Results;
    for width in [56, 80, 120, 160] {
        let (text, _) = render(&app, width);
        assert!(
            text.contains("Partial") && text.contains(&stamp()),
            "{text}"
        );
        assert!(
            text.contains("serverStatus: available") && text.contains("currentOp: unavailable"),
            "{text}"
        );
        assert!(!text.contains("currentOp rows: 0") && !text.contains("SystemTime"));
        assert_eq!(text.matches("currentOp: unauthorized").count(), 1);
    }
    let WorkspaceTab::MongoDashboard(tab) = &mut app.tabs[0] else {
        unreachable!()
    };
    let snapshot = tab.snapshot.as_mut().unwrap();
    snapshot.server_status = None;
    for command in ["serverStatus", "dbStats"] {
        snapshot.errors.push(MongoMonitorError {
            command,
            message: "unauthorized".into(),
        });
    }
    let (text, _) = render(&app, 56);
    assert!(
        text.contains("Unavailable") && !text.contains("Partial"),
        "{text}"
    );
}
