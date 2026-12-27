use lazydb::{
    action::{Action, Command},
    app::App,
    db::redis::types::{RedisKeyId, RedisTarget},
    model::keyspace::KeyspaceState,
};
use uuid::Uuid;

#[test]
fn removing_loaded_key_updates_keyspace_cache_and_store() {
    let target = RedisTarget {
        profile_id: Uuid::nil(),
        database: 0,
    };
    let mut state = KeyspaceState::new(Uuid::nil(), target.clone(), b"*".to_vec());
    state.keys = vec![RedisKeyId {
        target,
        key: b"user:1".to_vec(),
    }];
    state.status = lazydb::model::keyspace::KeyspaceStatus::Complete;
    assert!(state.remove_key(b"user:1"));
    assert!(state.keys.is_empty());
    assert_eq!(state.stored_count(), 0);
    assert_eq!(state.stored_bytes(), 0);
    assert!(!state.remove_key(b"user:1"));
}

#[test]
fn deleted_key_is_not_reinserted_by_a_late_scan_batch_until_refresh() {
    use lazydb::db::redis::types::{KeyScanBatch, RedisRequestIdentity, ScanPosition};
    use lazydb::identity::ConnectionIdentity;

    let target = RedisTarget {
        profile_id: Uuid::nil(),
        database: 0,
    };
    let mut state = KeyspaceState::new(Uuid::nil(), target.clone(), b"*".to_vec());
    let connection = ConnectionIdentity {
        profile_id: Uuid::nil(),
        generation: 1,
    };
    let identity = RedisRequestIdentity {
        connection,
        target: target.clone(),
        owner_id: Uuid::nil(),
        generation: 0,
        request_id: 1,
    };
    assert!(state.start_scan(connection).is_some());
    assert!(!state.remove_key(b"user:1"));
    assert!(state.apply_batch(KeyScanBatch {
        identity,
        keys: vec![b"user:1".to_vec(), b"user:2".to_vec()],
        next: ScanPosition::Complete,
    }));
    assert_eq!(
        state
            .keys
            .iter()
            .map(|key| key.key.as_slice())
            .collect::<Vec<_>>(),
        vec![b"user:2"]
    );
    state.refresh();
    assert!(state.start_scan(connection).is_some());
    let identity = state.identity().unwrap();
    assert!(state.apply_batch(KeyScanBatch {
        identity,
        keys: vec![b"user:1".to_vec()],
        next: ScanPosition::Complete,
    }));
    assert_eq!(state.keys[0].key, b"user:1");
}

#[test]
fn deleting_selected_key_creates_targeted_del_command() {
    let profile_id = Uuid::from_u128(10);
    let mut app = App::new(Vec::new());
    app.connection.profile_id = Some(profile_id);
    app.connection.generation = 1;
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.connection.target = Some(lazydb::model::execution_target::ExecutionTarget {
        profile_id,
        database: "0".into(),
        schema: None,
    });
    app.tabs
        .push(lazydb::model::tab::WorkspaceTab::RedisBrowser(
            lazydb::model::redis_browser::RedisBrowserTab::new(
                Uuid::from_u128(11),
                RedisTarget {
                    profile_id,
                    database: 0,
                },
            ),
        ));
    app.active_tab = app.tabs.len() - 1;
    app.focus = lazydb::model::workspace::Focus::Results;
    if let lazydb::model::tab::WorkspaceTab::RedisBrowser(tab) = app.tabs.last_mut().unwrap() {
        tab.tree.rebuild(&[RedisKeyId {
            target: tab.target.clone(),
            key: b"user:1".to_vec(),
        }]);
        tab.tree
            .select(Some(lazydb::model::redis_key_tree::KeyTreeNodeId::Key(
                b"user:1".to_vec(),
            )));
    }
    let commands = app.update(Action::RedisDeleteKey);
    assert!(commands.is_empty());
    assert!(matches!(
        app.overlay,
        Some(lazydb::model::workspace::Overlay::RedisDeleteConfirm { .. })
    ));
    app.update(Action::RedisDeleteToggleFocus);
    let commands = app.update(Action::RedisDeleteConfirm);
    assert!(matches!(
        commands.as_slice(),
        [Command::DeleteRedisKey { key, .. }] if key.key == b"user:1"
    ));
}

#[test]
fn prefix_preparation_only_finishes_the_matching_dialog() {
    use lazydb::model::workspace::{Overlay, RedisDeleteTarget};
    let tab_id = Uuid::new_v4();
    let prefix = |name: &str| RedisDeleteTarget::Prefix {
        target: RedisTarget {
            profile_id: Uuid::nil(),
            database: 2,
        },
        prefix: name.as_bytes().to_vec(),
    };
    let mut app = App::new(Vec::new());
    let preparing = Overlay::RedisDeletePreparing {
        tab_id,
        target: prefix("new:"),
    };
    app.overlay = Some(preparing.clone());
    app.update(Action::RedisDeletePrepared {
        tab_id,
        target: prefix("old:"),
        keys: vec![b"old:key".to_vec()],
    });
    assert_eq!(app.overlay, Some(preparing.clone()));
    app.update(Action::RedisDeletePreparationFailed {
        tab_id: Uuid::new_v4(),
        target: prefix("new:"),
        message: "stale".into(),
    });
    assert_eq!(app.overlay, Some(preparing));
    app.update(Action::RedisDeletePreparationFailed {
        tab_id,
        target: prefix("new:"),
        message: "interrupted".into(),
    });
    assert!(app.overlay.is_none());
}

#[test]
fn confirming_prepared_prefix_deletes_the_frozen_key_list() {
    let profile_id = Uuid::from_u128(20);
    let mut app = App::new(Vec::new());
    app.connection.profile_id = Some(profile_id);
    app.connection.generation = 1;
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    app.connection.target = Some(lazydb::model::execution_target::ExecutionTarget {
        profile_id,
        database: "0".into(),
        schema: None,
    });
    let tab_id = Uuid::from_u128(21);
    app.tabs
        .push(lazydb::model::tab::WorkspaceTab::RedisBrowser(
            lazydb::model::redis_browser::RedisBrowserTab::new(
                tab_id,
                RedisTarget {
                    profile_id,
                    database: 0,
                },
            ),
        ));
    app.active_tab = app.tabs.len() - 1;
    app.focus = lazydb::model::workspace::Focus::Results;
    app.overlay = Some(lazydb::model::workspace::Overlay::RedisDeleteConfirm {
        tab_id,
        target: lazydb::model::workspace::RedisDeleteTarget::Prefix {
            target: RedisTarget {
                profile_id,
                database: 0,
            },
            prefix: b"user:".to_vec(),
        },
        count: 2,
        keys: Some(vec![b"user:1".to_vec(), b"user:2".to_vec()]),
        focus: lazydb::model::workspace::DeleteConsoleFocus::Delete,
    });
    let commands = app.update(Action::RedisDeleteConfirm);
    assert!(matches!(
        commands.as_slice(),
        [Command::DeleteRedisKeys { keys, .. }] if keys == &vec![b"user:1".to_vec(), b"user:2".to_vec()]
    ));
}
