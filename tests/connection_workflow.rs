//! Test the same URL and keyboard path against real servers and private files.
//! The profile, workspace and local credential key never leave the tempdir.
use std::{collections::HashSet, sync::Arc, time::Duration};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use lazydb::{
    action::{Action, Command},
    app::App,
    input::keymap::Keymap,
    model::profile_manager::{CatalogDiscoveryState, ProfileField},
    persistence::{profiles::ProfileStore, secrets::NativeSecretStore},
    profile::{DatabaseKind, import_connection_url},
    runtime::Runtime,
};
use tokio::{sync::mpsc, time::timeout};

async fn check_form(url: &str, kind: DatabaseKind) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("connections.toml");
    let (sender, mut events) = mpsc::unbounded_channel();
    let mut runtime = Runtime::new(
        Vec::new(),
        HashSet::new(),
        Default::default(),
        None,
        ProfileStore::new(path.clone())
            .with_credential_key_path(temp.path().join("credential.key")),
        Arc::new(NativeSecretStore),
        sender,
    );
    let expected = import_connection_url(url, Some("target")).unwrap().profile;
    let mut app = App::new(Vec::new());
    let mut keys = Keymap::default();
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::Name));
    app.update(Action::ProfilePaste("test target".into()));
    let paste = |app: &mut App| {
        app.update(Action::ProfileFocusField(ProfileField::Url));
        app.update(Action::ProfileMoveEnd);
        app.update(Action::ProfileDeleteToStart);
        app.update(Action::ProfilePaste(url.into()));
        let draft = app
            .profile_manager
            .as_ref()
            .unwrap()
            .draft
            .as_ref()
            .unwrap();
        assert!(draft.url_is_pending());
    };
    paste(&mut app);
    let action = keys
        .map(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &app,
        )
        .unwrap();
    assert_eq!(action, Action::ProfileTest);
    let mut commands = app.update(action);
    assert!(
        matches!(commands.as_slice(), [Command::TestProfile { submission, .. }] if submission.profile.kind == kind),
        "test request for {kind:?}"
    );
    runtime.dispatch(commands.pop().unwrap());
    assert!(app.update(Action::ProfileTest).is_empty());
    let test = timeout(Duration::from_secs(20), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&test, Action::ProfileTestSucceeded {server,..} if server.kind == kind),
        "probe failed for {kind:?}"
    );
    app.update(test);
    let draft = app
        .profile_manager
        .as_ref()
        .unwrap()
        .draft
        .as_ref()
        .unwrap();
    assert!(matches!(
        draft.catalog_discovery,
        CatalogDiscoveryState::Fresh(_)
    ));
    assert!(
        app.profiles.is_empty() && app.connection.active_identity().is_none() && !path.exists()
    );

    // Submit another paste without letting the debounce timer fire.
    paste(&mut app);
    let save = keys
        .map(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &app)
        .unwrap();
    assert_eq!(save, Action::ProfileSave { connect: true });
    let mut commands = app.update(save.clone());
    let [
        Command::SaveProfile {
            submission,
            connect: true,
            ..
        },
    ] = commands.as_slice()
    else {
        panic!("save request for {kind:?}");
    };
    let actual = &submission.profile;
    assert_eq!(actual.kind, kind);
    assert_eq!(actual.port, expected.port);
    assert_eq!(actual.host, expected.host);
    assert_eq!(actual.sqlite_path, expected.sqlite_path);
    assert_eq!(actual.duckdb_path, expected.duckdb_path);
    assert_eq!(actual.database, expected.database);
    let id = actual.id;
    assert!(app.update(save).is_empty());
    runtime.dispatch(commands.pop().unwrap());
    let saved = timeout(Duration::from_secs(20), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&saved, Action::ProfileSaved{profile, connect:true,..} if profile.id == id),
        "save failed for {kind:?}"
    );
    let mut connections = 0;
    for command in app.update(saved) {
        if matches!(command, Command::Connect { .. }) {
            connections += 1;
            runtime.dispatch(command);
        }
    }
    assert_eq!(connections, 1);
    let connected = timeout(Duration::from_secs(20), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&connected, Action::ConnectionSucceeded{profile_id,server,..} if *profile_id==id && server.kind == kind),
        "connection after save failed for {kind:?}"
    );
    app.update(connected);
    assert!(app.profile_manager.is_none());
    assert_eq!(app.connection.active_identity().unwrap().profile_id, id);
    assert!(path.exists());
    // F2 must describe the scope of the actual adapter after the connection
    // form hands control back to the workspace.
    app.update(Action::OpenOmni);
    let search = app.update(Action::OmniPaste("orders".into()));
    if matches!(kind, DatabaseKind::MongoDb | DatabaseKind::Redis) {
        assert!(search.is_empty(), "{kind:?} should only search locally");
    } else {
        let [Command::SearchCatalog { request, .. }] = search.as_slice() else {
            panic!("missing catalog search on {kind:?}");
        };
        let identity = request.connection;
        assert_eq!(identity.profile_id, id);
        runtime.dispatch(search.into_iter().next().unwrap());
        timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await.unwrap() {
                    Action::CatalogSearchSucceeded { page, .. } => {
                        assert_eq!(page.connection, identity);
                        break;
                    }
                    Action::CatalogSearchFailed { .. } => {
                        panic!("catalog search failed on {kind:?}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("catalog search timed out");
    }
    if kind == DatabaseKind::Redis {
        app.update(Action::OmniCancel);
        check_redis_prefix(url, &mut app, &mut runtime, &mut events).await;
    }
    runtime.shutdown().await;
}

// A local find can show fewer keys than the selected prefix. The preview
// must cover that prefix and confirmation must use exactly the reviewed set.
async fn check_redis_prefix(
    url: &str,
    app: &mut App,
    runtime: &mut Runtime,
    events: &mut mpsc::UnboundedReceiver<Action>,
) {
    use lazydb::{
        db::redis::types::RedisKeyId,
        model::{redis_key_tree::KeyTreeNodeId, tab::WorkspaceTab},
    };
    use redis::AsyncCommands;
    let mut client = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let prefix = format!("lazydb-{}:", uuid::Uuid::new_v4());
    let first = format!("{prefix}a");
    let second = format!("{prefix}b");
    let late = format!("{prefix}c");
    client.set_ex::<_, _, ()>(&first, "a", 120).await.unwrap();
    client.set_ex::<_, _, ()>(&second, "b", 120).await.unwrap();
    let target = app.connection.target.as_ref().unwrap();
    app.update(Action::OpenRedisDatabase {
        profile_id: target.profile_id,
        database: target.database.parse().unwrap(),
    });
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[app.active_tab] else {
        panic!("expected Redis browser");
    };
    tab.tree.rebuild(&[RedisKeyId {
        target: tab.target.clone(),
        key: first.as_bytes().to_vec(),
    }]);
    tab.tree
        .select(Some(KeyTreeNodeId::Prefix(prefix.into_bytes())));
    let mut commands = app.update(Action::RedisDeleteKey);
    assert!(matches!(
        commands.as_slice(),
        [Command::DeleteRedisPrefix { .. }]
    ));
    runtime.dispatch(commands.pop().unwrap());
    let preview = timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(&preview, Action::RedisDeletePrepared { keys,.. }
        if keys.iter().map(Vec::as_slice).eq([first.as_bytes(), second.as_bytes()])));
    app.update(preview);
    client.set_ex::<_, _, ()>(&late, "c", 120).await.unwrap();
    app.update(Action::RedisDeleteToggleFocus);
    let mut commands = app.update(Action::RedisDeleteConfirm);
    assert!(matches!(
        commands.as_slice(),
        [Command::DeleteRedisKeys { .. }]
    ));
    runtime.dispatch(commands.pop().unwrap());
    let completed = timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        &completed,
        Action::RedisDeleteBatchCompleted {
            deleted: 2,
            missing: 0,
            failed: None,
            ..
        }
    ));
    app.update(completed);
    assert!(!client.exists::<_, bool>(&first).await.unwrap());
    assert!(!client.exists::<_, bool>(&second).await.unwrap());
    assert!(client.exists::<_, bool>(&late).await.unwrap());
    client.del::<_, ()>(&late).await.unwrap();
}

#[tokio::test]
async fn sqlite_file_form() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("orders.db");
    check_form(
        &format!("sqlite://{}", file.display()),
        DatabaseKind::Sqlite,
    )
    .await;
    assert!(file.exists());
}

#[tokio::test]
async fn duckdb_file_form() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("orders archive.duckdb");
    check_form(
        &format!("duckdb:{}", file.display()).replace(' ', "%20"),
        DatabaseKind::DuckDb,
    )
    .await;
    assert!(file.exists());
}

macro_rules! server_case {
    ($test:ident,$kind:ident,$env:literal) => {
        #[tokio::test]
        #[ignore = "requires an isolated database fixture"]
        async fn $test() {
            check_form(&std::env::var($env).expect($env), DatabaseKind::$kind).await;
        }
    };
}
server_case!(postgres_form, Postgres, "LAZYDB_TEST_POSTGRES_URL");
server_case!(mysql_form, MySql, "LAZYDB_TEST_MYSQL_URL");
server_case!(mariadb_form, MariaDb, "LAZYDB_TEST_MARIADB_URL");
server_case!(clickhouse_form, ClickHouse, "LAZYDB_TEST_CLICKHOUSE_URL");
server_case!(redis_form, Redis, "LAZYDB_TEST_REDIS_URL");

#[tokio::test]
#[ignore = "requires an isolated MongoDB fixture"]
async fn mongodb_form() {
    let url = std::env::var("LAZYDB_TEST_MONGODB_URL").unwrap();
    check_form(&url, DatabaseKind::MongoDb).await;
    // Exercise the same form with credentials scoped to one database. In
    // particular, an omitted authSource must retain the URI's default.
    if let Ok(url) = std::env::var("LAZYDB_TEST_MONGODB_READWRITE_URL")
        && !url.trim().is_empty()
    {
        check_form(&url, DatabaseKind::MongoDb).await;
    }
}
