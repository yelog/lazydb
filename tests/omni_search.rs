use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use lazydb::{
    action::{Action, CatalogSearchOwner, Command},
    app::App,
    db::catalog::{CatalogSearchObjectScope, CatalogSearchPage, CatalogSearchRequest},
    input::keymap::Keymap,
    model::{
        text_input::TextInputEdit,
        workspace::{ConnectionIdentity, Focus},
    },
    profile::import_connection_url,
    ui,
};
use ratatui::{Terminal, backend::TestBackend};
use uuid::Uuid;

fn connected_app() -> (App, Uuid, ConnectionIdentity) {
    let profile = import_connection_url("sqlite::memory:", Some("local"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: 1,
        server: lazydb::db::ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "test".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    (
        app,
        profile_id,
        ConnectionIdentity {
            profile_id,
            generation: 1,
        },
    )
}

fn render(app: &App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut output = String::new();
    for y in 0..24 {
        for x in 0..80 {
            output.push_str(buffer[(x, y)].symbol());
        }
        output.push('\n');
    }
    output
}

fn press(app: &mut App, code: KeyCode) -> Vec<Command> {
    let action = Keymap::default()
        .map(KeyEvent::new(code, KeyModifiers::NONE), app)
        .expect("search key should be bound");
    app.update(action)
}

#[test]
fn explorer_search_scopes_and_omni_handoff_preserve_the_source() {
    let (mut app, _, connection) = connected_app();
    app.focus = Focus::Explorer;
    press(&mut app, KeyCode::Char('/'));
    assert!(render(&app).contains("EXPLORER · Visible"));
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('f'));
    assert!(render(&app).contains("Loaded catalog"));
    for ch in "orders".chars() {
        assert!(press(&mut app, KeyCode::Char(ch)).is_empty());
    }
    let before = app.explorer.search.clone();
    assert!(render(&app).contains("F2 Omni"));
    let commands = press(&mut app, KeyCode::F(2));
    assert!(matches!(
        commands.as_slice(),
        [Command::SearchCatalog { owner: CatalogSearchOwner::Omni, request }]
            if request.query == "orders" && request.connection == connection
    ));
    assert!(render(&app).contains("Local + catalog on @local"));
    press(&mut app, KeyCode::Backspace);
    press(&mut app, KeyCode::Esc);
    assert!(app.omni.is_none());
    assert_eq!(app.focus, Focus::Explorer);
    assert_eq!(app.explorer.search, before);
}

#[test]
fn offline_omni_carries_an_unmatched_query_without_connecting() {
    let profile = import_connection_url("sqlite::memory:", Some("offline"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile]);
    app.focus = Focus::Explorer;
    app.update(Action::ExplorerSearchOpen);
    let screen = render(&app);
    assert!(screen.contains("No active catalog."));
    assert!(screen.contains("F2 Omni"));
    app.update(Action::ExplorerSearchInsert('表'));
    assert!(press(&mut app, KeyCode::F(2)).is_empty());
    assert_eq!(app.omni.as_ref().unwrap().query(), "表");
    assert!(render(&app).contains("Offline · Local only"));
    press(&mut app, KeyCode::F(2));
    assert!(app.omni.is_none());
    assert_eq!(app.explorer.search.as_ref().unwrap().query.value(), "表");
}

#[test]
fn selecting_a_profile_filters_locally_until_an_active_catalog_is_eligible() {
    let (mut app, profile_id, connection) = connected_app();
    let archive = import_connection_url("sqlite::memory:", Some("archive"))
        .unwrap()
        .profile;
    let archive_id = archive.id;
    app.profiles.push(archive);
    app.update(Action::OpenOmni);
    assert!(app.update(Action::OmniPaste("@archive".into())).is_empty());
    assert!(render(&app).contains("Connections · Local only"));
    assert!(press(&mut app, KeyCode::Enter).is_empty());
    assert_eq!(app.omni.as_ref().unwrap().profile_scope, Some(archive_id));
    let screen = render(&app);
    assert!(screen.contains("@archive · Offline · Local only"));
    assert!(screen.contains("Backspace clears"));
    assert!(app.update(Action::OmniPaste("orders".into())).is_empty());
    assert_eq!(app.connection.active_identity(), Some(connection));
    app.update(Action::OmniEdit(TextInputEdit::Clear));
    assert_eq!(app.omni.as_ref().unwrap().profile_scope, Some(archive_id));
    assert!(press(&mut app, KeyCode::Backspace).is_empty());
    assert_eq!(app.omni.as_ref().unwrap().profile_scope, None);
    assert!(app.update(Action::OmniPaste("@local".into())).is_empty());
    assert!(press(&mut app, KeyCode::Enter).is_empty());
    assert_eq!(app.omni.as_ref().unwrap().profile_scope, Some(profile_id));
    assert!(render(&app).contains("@local · Local + catalog"));
    assert!(matches!(
        app.update(Action::OmniPaste("orders".into())).as_slice(),
        [Command::SearchCatalog { request, .. }] if request.connection == connection
    ));
}

#[test]
fn unsupported_catalog_drivers_search_locally_without_claiming_to_be_offline() {
    use lazydb::profile::DatabaseKind;
    for kind in [
        DatabaseKind::Redis,
        DatabaseKind::Valkey,
        DatabaseKind::MongoDb,
        DatabaseKind::Oracle,
    ] {
        let (mut app, _, _) = connected_app();
        app.profiles[0].kind = kind;
        app.update(Action::OpenOmni);
        assert!(app.update(Action::OmniPaste("orders".into())).is_empty());
        let screen = render(&app);
        assert!(screen.contains("OMNI · Local only"), "{kind:?}: {screen}");
        assert!(!screen.contains("Local + catalog"));
    }
}

#[test]
fn identical_profile_names_remain_distinct_in_search_scope_and_console_creation() {
    let name = "非常长的同名连接-华东-数据归档-database";
    let mut first = import_connection_url(":memory:", Some(name))
        .unwrap()
        .profile;
    first.id = Uuid::from_u128(0x11223344 << 96);
    let mut second = first.clone();
    second.id = Uuid::from_u128(0x55667788 << 96);
    let mut app = App::new(vec![first, second.clone()]);
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste(format!("@{name}")));
    let screen = render(&app);
    assert!(
        screen.contains("#11223344") && screen.contains("#55667788"),
        "{screen}"
    );
    app.omni.as_mut().unwrap().selected = Some(lazydb::model::omni::OmniItemId::Profile(second.id));
    press(&mut app, KeyCode::Enter);
    assert!(render(&app).contains("@#55667788"));
    app.update(Action::OmniPaste(">new console".into()));
    press(&mut app, KeyCode::Enter);
    assert!(render(&app).contains("NEW CONSOLE · #55667788"));
}

#[test]
fn omni_query_emits_owner_scoped_search_only_for_nonempty_catalog_query() {
    let (mut app, _, _) = connected_app();
    app.update(Action::OpenOmni);
    let command = app.update(Action::OmniEdit(TextInputEdit::Insert('u')));
    assert!(matches!(
        command.as_slice(),
        [Command::SearchCatalog { owner: CatalogSearchOwner::Omni, request }]
            if request.query == "u"
                && request.session_id == app.omni.as_ref().unwrap().session_id
    ));
}

#[test]
fn response_from_a_different_connection_generation_does_not_change_scope_status() {
    let (mut app, _, connection) = connected_app();
    app.update(Action::OpenOmni);
    let commands = app.update(Action::OmniPaste("orders".into()));
    let [Command::SearchCatalog { request, .. }] = commands.as_slice() else {
        panic!("missing catalog search");
    };
    app.update(Action::CatalogSearchFailed {
        owner: CatalogSearchOwner::Omni,
        connection: ConnectionIdentity {
            generation: connection.generation + 1,
            ..connection
        },
        session_id: request.session_id,
        generation: request.generation,
        message: "another connection".into(),
    });
    assert_eq!(app.omni.as_ref().unwrap().status, None);
}

#[test]
fn closed_omni_ignores_late_search_failure() {
    let (mut app, _, connection) = connected_app();
    app.update(Action::OpenOmni);
    let session_id = app.omni.as_ref().unwrap().session_id;
    app.update(Action::OmniEdit(TextInputEdit::Insert('u')));
    let generation = app.omni.as_ref().unwrap().query_generation;
    app.update(Action::OmniDismiss);

    app.update(Action::CatalogSearchFailed {
        owner: CatalogSearchOwner::Omni,
        connection,
        session_id,
        generation,
        message: "late failure".into(),
    });
    assert!(app.omni.is_none());
}

#[test]
fn explorer_search_failure_does_not_write_omni_status() {
    let (mut app, _, connection) = connected_app();
    app.update(Action::OpenOmni);
    let session_id = app.omni.as_ref().unwrap().session_id;
    app.update(Action::CatalogSearchFailed {
        owner: CatalogSearchOwner::Explorer,
        connection,
        session_id,
        generation: 1,
        message: "explorer failure".into(),
    });
    assert_eq!(app.omni.as_ref().unwrap().status, None);
}

#[test]
fn search_result_carries_owner_and_the_catalog_protocol_identity() {
    let (_, profile_id, connection) = connected_app();
    let request = CatalogSearchRequest {
        connection,
        session_id: 5,
        generation: 8,
        query: "users".into(),
        scope: lazydb::profile::CatalogScope::for_profile(
            lazydb::profile::DatabaseKind::Sqlite,
            ":memory:",
            None,
        ),
        object_scope: CatalogSearchObjectScope::AllObjects,
        limit: 10,
    };
    assert_eq!(request.connection.profile_id, profile_id);
    assert_eq!(request.session_id, 5);
    assert_eq!(request.generation, 8);
    let page = CatalogSearchPage::new(&request, Vec::new(), Some(0), false).unwrap();
    let action = Action::CatalogSearchSucceeded {
        owner: CatalogSearchOwner::Omni,
        page,
    };
    assert!(matches!(
        action,
        Action::CatalogSearchSucceeded {
            owner: CatalogSearchOwner::Omni,
            page,
        } if page.session_id == 5 && page.generation == 8
    ));
}
