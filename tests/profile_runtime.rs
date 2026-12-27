use std::{
    collections::{HashMap, HashSet},
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use lazydb::{
    action::{Action, Command},
    app::App,
    db::catalog::{NamespaceModel, ObjectGroup},
    model::{
        execution_target::ExecutionTarget,
        profile_manager::{CredentialUpdate, ProfileSubmission},
        workspace::ConnectionIdentity,
    },
    persistence::{
        profiles::ProfileStore,
        secrets::{SecretStore, SecretStoreError, keyring_ref},
    },
    profile::{ConnectionProfile, CredentialPolicy, import_connection_url},
    runtime::Runtime,
};
use secrecy::{ExposeSecret, SecretString};
use tempfile::TempDir;
use tokio::{sync::mpsc, time::timeout};
use uuid::Uuid;

#[derive(Default)]
struct FakeSecretStore {
    state: Mutex<FakeSecretState>,
}

#[derive(Default)]
struct FakeSecretState {
    values: HashMap<Uuid, SecretString>,
    available_error: Option<SecretStoreError>,
    get_error: Option<SecretStoreError>,
    set_error: Option<SecretStoreError>,
    delete_error: Option<SecretStoreError>,
    available_calls: usize,
    get_calls: usize,
    set_calls: usize,
    delete_calls: usize,
}

impl FakeSecretStore {
    fn seed(&self, profile_id: Uuid, password: &str) {
        self.state
            .lock()
            .unwrap()
            .values
            .insert(profile_id, SecretString::from(password.to_owned()));
    }

    fn set_available_error(&self, error: SecretStoreError) {
        self.state.lock().unwrap().available_error = Some(error);
    }

    fn contains(&self, profile_id: Uuid) -> bool {
        self.state.lock().unwrap().values.contains_key(&profile_id)
    }

    fn matches(&self, profile_id: Uuid, expected: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .values
            .get(&profile_id)
            .is_some_and(|password| password.expose_secret() == expected)
    }

    fn calls(&self) -> (usize, usize, usize, usize) {
        let state = self.state.lock().unwrap();
        (
            state.available_calls,
            state.get_calls,
            state.set_calls,
            state.delete_calls,
        )
    }
}

#[async_trait]
impl SecretStore for FakeSecretStore {
    async fn available(&self) -> Result<(), SecretStoreError> {
        let mut state = self.state.lock().unwrap();
        state.available_calls += 1;
        state.available_error.map_or(Ok(()), Err)
    }

    async fn get(&self, profile_id: Uuid) -> Result<Option<SecretString>, SecretStoreError> {
        let mut state = self.state.lock().unwrap();
        state.get_calls += 1;
        if let Some(error) = state.get_error {
            return Err(error);
        }
        Ok(state.values.get(&profile_id).cloned())
    }

    async fn set(&self, profile_id: Uuid, password: &SecretString) -> Result<(), SecretStoreError> {
        let mut state = self.state.lock().unwrap();
        state.set_calls += 1;
        if let Some(error) = state.set_error {
            return Err(error);
        }
        state.values.insert(profile_id, password.clone());
        Ok(())
    }

    async fn delete(&self, profile_id: Uuid) -> Result<(), SecretStoreError> {
        let mut state = self.state.lock().unwrap();
        state.delete_calls += 1;
        if let Some(error) = state.delete_error {
            return Err(error);
        }
        state.values.remove(&profile_id);
        Ok(())
    }
}

fn postgres_profile(name: &str) -> ConnectionProfile {
    import_connection_url("postgres://localhost/lazydb", Some(name))
        .unwrap()
        .profile
}

fn sqlite_profile(name: &str) -> ConnectionProfile {
    import_connection_url(":memory:", Some(name))
        .unwrap()
        .profile
}

fn submission(profile: ConnectionProfile, credential: CredentialUpdate) -> ProfileSubmission {
    ProfileSubmission::new(profile, credential, 0)
}

fn runtime(
    profiles: Vec<ConnectionProfile>,
    persisted: HashSet<Uuid>,
    profile_store: ProfileStore,
    secret_store: Arc<FakeSecretStore>,
) -> (Runtime, mpsc::UnboundedReceiver<Action>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        Runtime::new(
            profiles,
            persisted,
            HashMap::new(),
            None,
            profile_store,
            secret_store,
            sender,
        ),
        receiver,
    )
}

async fn next_action(receiver: &mut mpsc::UnboundedReceiver<Action>) -> Action {
    timeout(Duration::from_secs(3), receiver.recv())
        .await
        .expect("runtime action timed out")
        .expect("runtime action channel closed")
}

#[tokio::test]
async fn profile_test_discovers_scope_without_mutating_or_persisting_it() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let profile = sqlite_profile("scratch");
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(path.clone()),
        fake,
    );

    let submission = submission(profile, CredentialUpdate::Preserve);
    let expected_fingerprint = submission.discovery_fingerprint;
    runtime.dispatch(Command::TestProfile {
        request_id: 1,
        submission,
    });

    match next_action(&mut receiver).await {
        Action::ProfileTestSucceeded {
            request_id: 1,
            fingerprint,
            server,
            capabilities,
            discovery: Some(Ok(discovery)),
        } => {
            assert_eq!(fingerprint, expected_fingerprint);
            assert_eq!(server.database, ":memory:");
            assert_eq!(
                capabilities.namespace_model,
                NamespaceModel::DatabaseAndSchema
            );
            assert_eq!(
                capabilities.top_level_groups,
                [
                    ObjectGroup::Tables,
                    ObjectGroup::Views,
                    ObjectGroup::Triggers
                ]
            );
            assert!(capabilities.supports_lazy_children);
            assert_eq!(discovery.databases.len(), 1);
            assert_eq!(discovery.databases[0].name, ":memory:");
            assert_eq!(discovery.databases[0].schemas, ["main"]);
        }
        action => panic!("unexpected action: {action:?}"),
    }
    assert!(!path.exists());
    runtime.shutdown().await;
}

#[tokio::test]
async fn pgwire_tls_and_routing_edits_are_connection_changes_even_with_a_rename() {
    for kind in [
        lazydb::profile::DatabaseKind::Postgres,
        lazydb::profile::DatabaseKind::CockroachDb,
    ] {
        let temp = TempDir::new().unwrap();
        let store = ProfileStore::new(temp.path().join("connections.toml"));
        let mut original = postgres_profile("original");
        original.kind = kind;
        original.url_format = lazydb::profile::ConnectionUrlFormat::default_for(kind);
        store.save(vec![original.clone()]).unwrap();
        let (mut runtime, mut receiver) = runtime(
            vec![original.clone()],
            HashSet::from([original.id]),
            store,
            Arc::new(FakeSecretStore::default()),
        );
        for options in [
            lazydb::profile::PgConnectionOptions {
                ssl_root_cert: Some("/test/root.crt".into()),
                ..Default::default()
            },
            lazydb::profile::PgConnectionOptions {
                options: Some("--cluster=test-tenant".into()),
                ..Default::default()
            },
        ] {
            let mut edited = original.clone();
            edited.name = "renamed".into();
            edited.pg_options = Some(options);
            runtime.dispatch(Command::SaveProfile {
                request_id: 1,
                submission: submission(edited.clone(), CredentialUpdate::Preserve),
                connect: false,
            });
            match next_action(&mut receiver).await {
                Action::ProfileSaved {
                    change, profile, ..
                } => {
                    assert!(change.connection_settings_changed);
                    assert_eq!(profile.pg_options, edited.pg_options);
                }
                action => panic!("unexpected action: {action:?}"),
            }
        }
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn ssh_only_changes_require_a_new_connection() {
    let temp = TempDir::new().unwrap();
    let store = ProfileStore::new(temp.path().join("connections.toml"));
    let mut original = postgres_profile("original");
    original.ssh = Some(lazydb::profile::SshOptions {
        host: "bastion-a.example.test".into(),
        port: Some(2222),
        user: Some("alice".into()),
        identity_file: None,
        config_file: None,
        known_hosts_file: None,
        proxy_jump: None,
    });
    store.save(vec![original.clone()]).unwrap();
    let (mut runtime, mut receiver) = runtime(
        vec![original.clone()],
        HashSet::from([original.id]),
        store,
        Arc::new(FakeSecretStore::default()),
    );

    let mut edited = original.clone();
    edited.ssh.as_mut().unwrap().host = "bastion-b.example.test".into();
    runtime.dispatch(Command::SaveProfile {
        request_id: 1,
        submission: submission(edited.clone(), CredentialUpdate::Preserve),
        connect: false,
    });

    match next_action(&mut receiver).await {
        Action::ProfileSaved {
            change, profile, ..
        } => {
            assert_eq!(profile.ssh, edited.ssh);
            assert!(change.connection_settings_changed);
            assert!(!change.catalog_scope_changed);
            assert!(!change.display_only_changed);
            assert!(!change.credentials_changed);
        }
        action => panic!("unexpected action: {action:?}"),
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn snowflake_scope_changes_require_a_new_connection_without_changing_other_drivers() {
    use lazydb::profile::{CatalogSelection, DatabaseKind};
    for url in [
        "snowflake://user@org-account.snowflakecomputing.com/DB?schema=PUBLIC",
        ":memory:",
    ] {
        let temp = TempDir::new().unwrap();
        let store = ProfileStore::new(temp.path().join("connections.toml"));
        let profile = import_connection_url(url, None).unwrap().profile;
        let id = profile.id;
        let original_scope = profile.catalog_scope.clone();
        store.save(std::slice::from_ref(&profile)).unwrap();
        let (mut runtime, mut receiver) = runtime(
            vec![profile.clone()],
            HashSet::from([id]),
            store,
            Arc::new(FakeSecretStore::default()),
        );
        let mut saved = profile;
        let mut expanded_scope = original_scope.clone();
        if let CatalogSelection::Selected(databases) = &mut expanded_scope.databases {
            databases[0].schemas = CatalogSelection::All;
        }
        // Both widening and narrowing must replace Snowflake's captured adapter scope.
        for (request_id, scope) in [(1, expanded_scope), (2, original_scope)] {
            saved.catalog_scope = scope;
            runtime.dispatch(Command::SaveProfile {
                request_id,
                submission: submission(saved.clone(), CredentialUpdate::Preserve),
                connect: false,
            });
            match next_action(&mut receiver).await {
                Action::ProfileSaved {
                    change, profile, ..
                } => {
                    assert!(change.catalog_scope_changed);
                    assert_eq!(
                        change.connection_settings_changed,
                        saved.kind == DatabaseKind::Snowflake
                    );
                    assert!(!change.credentials_changed);
                    assert!(!change.display_only_changed);
                    saved = profile;
                }
                action => panic!("unexpected action: {action:?}"),
            }
        }
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn adapter_read_only_changes_require_reconnect_in_both_directions() {
    for (url, reconnect) in [
        ("opensearch://localhost", true),
        ("elasticsearch://localhost", true),
        ("bigquery://billing-project/analytics", true),
        ("postgresql://localhost/app", true),
        ("cockroachdb://localhost/app", true),
        ("mysql://localhost/app", true),
        ("mariadb://localhost/app", true),
        ("tidb://localhost/app", true),
        ("sqlserver://localhost/app", true),
        ("duckdb:/tmp/warehouse.duckdb", true),
        ("sqlite:///tmp/warehouse.db", true),
        (":memory:", false),
        ("redis://localhost/2", false),
    ] {
        let temp = TempDir::new().unwrap();
        let store = ProfileStore::new(temp.path().join("connections.toml"));
        let mut profile = import_connection_url(url, None).unwrap().profile;
        store.save(vec![profile.clone()]).unwrap();
        let (mut runtime, mut receiver) = runtime(
            vec![profile.clone()],
            HashSet::from([profile.id]),
            store,
            Arc::new(FakeSecretStore::default()),
        );
        for (request_id, read_only) in [(1, true), (2, false)] {
            profile.read_only = read_only;
            runtime.dispatch(Command::SaveProfile {
                request_id,
                submission: submission(profile.clone(), CredentialUpdate::Preserve),
                connect: false,
            });
            match next_action(&mut receiver).await {
                Action::ProfileSaved {
                    change,
                    profile: saved,
                    ..
                } => {
                    assert_eq!(saved.read_only, read_only);
                    assert_eq!(change.connection_settings_changed, reconnect, "{url}");
                    assert_eq!(change.display_only_changed, !reconnect, "{url}");
                    assert!(!change.credentials_changed);
                    assert!(!change.catalog_scope_changed);
                    profile = saved;
                }
                action => panic!("unexpected action: {action:?}"),
            }
        }
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn session_password_is_never_persisted_or_sent_to_keyring() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let profile = postgres_profile("session");
    let profile_id = profile.id;
    let password_text = "session-password-never-persist";
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(path.clone()),
        Arc::clone(&fake),
    );

    runtime.dispatch(Command::SaveProfile {
        request_id: 2,
        submission: submission(
            profile,
            CredentialUpdate::Session(SecretString::from(password_text.to_owned())),
        ),
        connect: false,
    });

    let saved = match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 2,
            profile,
            warning,
            ..
        } => {
            assert!(warning.is_none());
            profile
        }
        action => panic!("unexpected action: {action:?}"),
    };
    assert_eq!(saved.id, profile_id);
    assert_eq!(saved.credential_policy, CredentialPolicy::Prompt);
    assert!(!fake.contains(profile_id));
    assert_eq!(fake.calls(), (0, 0, 0, 0));
    let contents = fs::read_to_string(path).unwrap();
    assert!(!contents.contains(password_text));
    runtime.shutdown().await;
}

#[tokio::test]
async fn remember_writes_keyring_reference_but_never_password_text() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let profile = postgres_profile("remembered");
    let profile_id = profile.id;
    let password_text = "remembered-password-never-persist";
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(path.clone()),
        Arc::clone(&fake),
    );

    runtime.dispatch(Command::SaveProfile {
        request_id: 3,
        submission: submission(
            profile,
            CredentialUpdate::Remember(SecretString::from(password_text.to_owned())),
        ),
        connect: false,
    });

    let saved = match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 3,
            profile,
            warning,
            ..
        } => {
            assert!(warning.is_none());
            profile
        }
        action => panic!("unexpected action: {action:?}"),
    };
    assert_eq!(
        saved.credential_policy.keyring_reference(),
        Some(keyring_ref(profile_id).as_str())
    );
    assert!(fake.matches(profile_id, password_text));
    assert_eq!(fake.calls(), (1, 1, 1, 0));
    let contents = fs::read_to_string(path).unwrap();
    assert!(contents.contains(&keyring_ref(profile_id)));
    assert!(!contents.contains(password_text));
    runtime.shutdown().await;
}

#[tokio::test]
async fn local_encrypted_password_is_persisted_and_resolved_after_restart() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let profile = postgres_profile("local-encrypted");
    let profile_id = profile.id;
    let password = "local-encrypted-password";
    let fake = Arc::new(FakeSecretStore::default());
    let (mut first_runtime, mut first_receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(path.clone()),
        Arc::clone(&fake),
    );

    first_runtime.dispatch(Command::SaveProfile {
        request_id: 31,
        submission: submission(
            profile,
            CredentialUpdate::LocalEncrypted(SecretString::from(password.to_owned())),
        ),
        connect: false,
    });
    let saved = match next_action(&mut first_receiver).await {
        Action::ProfileSaved {
            request_id: 31,
            profile,
            warning,
            ..
        } => {
            assert!(warning.is_none());
            profile
        }
        action => panic!("unexpected action: {action:?}"),
    };
    assert!(matches!(
        saved.credential_policy,
        CredentialPolicy::LocalEncrypted(_)
    ));
    let contents = fs::read_to_string(&path).unwrap();
    assert!(!contents.contains(password));
    first_runtime.shutdown().await;

    let (mut second_runtime, mut second_receiver) = runtime(
        ProfileStore::new(path).load().unwrap().profiles,
        HashSet::from([profile_id]),
        ProfileStore::new(temp.path().join("connections.toml")),
        fake,
    );
    second_runtime.dispatch(Command::Connect {
        profile_id,
        generation: 1,
        console_id: Uuid::new_v4(),
        target: ExecutionTarget {
            profile_id,
            database: "outside-scope".to_owned(),
            schema: None,
        },
    });
    assert!(matches!(
        next_action(&mut second_receiver).await,
        Action::ConnectionFailed {
            profile_id: failed,
            generation,
            message,
        } if failed == profile_id && generation == 1 && message == "Execution target is invalid for this profile"
    ));
    second_runtime.shutdown().await;
}

#[tokio::test]
async fn unavailable_system_store_falls_back_to_local_encryption() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let profile = postgres_profile("system-fallback");
    let fake = Arc::new(FakeSecretStore::default());
    fake.set_available_error(SecretStoreError::Unavailable);
    let (mut runtime, mut receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(path.clone()),
        fake,
    );

    runtime.dispatch(Command::SaveProfile {
        request_id: 32,
        submission: submission(
            profile,
            CredentialUpdate::System(SecretString::from("fallback-password".to_owned())),
        ),
        connect: false,
    });
    match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 32,
            profile,
            warning,
            ..
        } => {
            assert!(matches!(
                profile.credential_policy,
                CredentialPolicy::LocalEncrypted(_)
            ));
            assert!(warning.unwrap().contains("local encryption"));
        }
        action => panic!("unexpected action: {action:?}"),
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn remembered_password_is_resolved_after_runtime_reconstruction() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let profile = postgres_profile("remembered-after-restart");
    let profile_id = profile.id;
    let fake = Arc::new(FakeSecretStore::default());
    let (mut first_runtime, mut first_receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(path.clone()),
        Arc::clone(&fake),
    );

    first_runtime.dispatch(Command::SaveProfile {
        request_id: 30,
        submission: submission(
            profile,
            CredentialUpdate::Remember(SecretString::from("remembered-password".to_owned())),
        ),
        connect: false,
    });
    assert!(matches!(
        next_action(&mut first_receiver).await,
        Action::ProfileSaved {
            request_id: 30,
            warning: None,
            ..
        }
    ));
    first_runtime.shutdown().await;

    let stored_profiles = ProfileStore::new(path.clone()).load().unwrap();
    assert_eq!(
        stored_profiles[0].credential_policy.keyring_reference(),
        Some(keyring_ref(profile_id).as_str())
    );
    let (mut second_runtime, mut second_receiver) = runtime(
        stored_profiles.profiles,
        HashSet::from([profile_id]),
        ProfileStore::new(path),
        Arc::clone(&fake),
    );
    let invalid_target = ExecutionTarget {
        profile_id,
        database: "outside-scope".to_owned(),
        schema: None,
    };

    second_runtime.dispatch(Command::Connect {
        profile_id,
        generation: 1,
        console_id: Uuid::new_v4(),
        target: invalid_target,
    });

    assert!(matches!(
        next_action(&mut second_receiver).await,
        Action::ConnectionFailed {
            profile_id: failed,
            generation: 1,
            message,
        } if failed == profile_id && message == "Execution target is invalid for this profile"
    ));
    assert_eq!(fake.calls(), (1, 2, 1, 0));
    second_runtime.shutdown().await;
}

#[tokio::test]
async fn unavailable_keyring_downgrades_remember_to_session_only() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let profile = postgres_profile("fallback");
    let profile_id = profile.id;
    let fake = Arc::new(FakeSecretStore::default());
    fake.set_available_error(SecretStoreError::Unavailable);
    let (mut runtime, mut receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(path.clone()),
        Arc::clone(&fake),
    );

    runtime.dispatch(Command::SaveProfile {
        request_id: 4,
        submission: submission(
            profile,
            CredentialUpdate::Remember(SecretString::from("temporary".to_owned())),
        ),
        connect: false,
    });

    match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 4,
            profile,
            warning,
            ..
        } => {
            assert_eq!(profile.credential_policy, CredentialPolicy::Prompt);
            assert!(warning.unwrap().contains("session"));
        }
        action => panic!("unexpected action: {action:?}"),
    }
    assert!(!fake.contains(profile_id));
    assert_eq!(fake.calls(), (1, 0, 0, 0));
    assert!(!fs::read_to_string(path).unwrap().contains("temporary"));
    runtime.shutdown().await;
}

#[tokio::test]
async fn prompt_policy_without_a_runtime_password_requests_credentials() {
    let temp = TempDir::new().unwrap();
    let mut profile = postgres_profile("prompt");
    let profile_id = profile.id;
    profile.credential_policy = CredentialPolicy::Prompt;
    let target = ExecutionTarget::from_profile(&profile);
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) = runtime(
        vec![profile],
        HashSet::from([profile_id]),
        ProfileStore::new(temp.path().join("connections.toml")),
        Arc::clone(&fake),
    );

    runtime.dispatch(Command::Connect {
        profile_id,
        generation: 1,
        target,
        console_id: Uuid::new_v4(),
    });

    assert!(matches!(
        next_action(&mut receiver).await,
        Action::CredentialsRequired {
            profile_id: required,
            generation: 1,
            ..
        } if required == profile_id
    ));
    assert_eq!(fake.calls(), (0, 0, 0, 0));
    runtime.shutdown().await;
}

#[tokio::test]
async fn preserve_derives_secret_references_from_runtime_state() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let mut existing = postgres_profile("existing");
    let existing_id = existing.id;
    existing.credential_policy = CredentialPolicy::Keyring(keyring_ref(existing_id));
    let store = ProfileStore::new(path.clone());
    store.save(std::slice::from_ref(&existing)).unwrap();
    let fake = Arc::new(FakeSecretStore::default());
    fake.seed(existing_id, "stored-password");
    let (mut runtime, mut receiver) = runtime(
        vec![existing.clone()],
        HashSet::from([existing_id]),
        store,
        Arc::clone(&fake),
    );

    existing.credential_policy = CredentialPolicy::None;
    runtime.dispatch(Command::SaveProfile {
        request_id: 5,
        submission: submission(existing, CredentialUpdate::Preserve),
        connect: false,
    });
    match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 5,
            profile,
            ..
        } => assert_eq!(
            profile.credential_policy.keyring_reference(),
            Some(keyring_ref(existing_id).as_str())
        ),
        action => panic!("unexpected action: {action:?}"),
    }

    let mut new_profile = postgres_profile("new");
    let new_id = new_profile.id;
    new_profile.credential_policy = CredentialPolicy::Keyring(keyring_ref(new_id));
    runtime.dispatch(Command::SaveProfile {
        request_id: 6,
        submission: submission(new_profile, CredentialUpdate::Preserve),
        connect: false,
    });
    match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 6,
            profile,
            ..
        } => assert_eq!(profile.credential_policy, CredentialPolicy::None),
        action => panic!("unexpected action: {action:?}"),
    }
    assert_eq!(fake.calls(), (0, 0, 0, 0));
    runtime.shutdown().await;
}

#[tokio::test]
async fn edits_preserve_profile_order_and_can_replace_then_forget_a_secret() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let first = postgres_profile("first");
    let mut second = postgres_profile("second");
    second.credential_policy = CredentialPolicy::Keyring(keyring_ref(second.id));
    let second_id = second.id;
    let ids = [first.id, second.id];
    let store = ProfileStore::new(path.clone());
    store.save(&[first.clone(), second.clone()]).unwrap();
    let fake = Arc::new(FakeSecretStore::default());
    fake.seed(second_id, "old-password");
    let (mut runtime, mut receiver) = runtime(
        vec![first, second.clone()],
        HashSet::from(ids),
        store,
        Arc::clone(&fake),
    );

    second.name = "renamed".into();
    runtime.dispatch(Command::SaveProfile {
        request_id: 7,
        submission: submission(
            second,
            CredentialUpdate::Remember(SecretString::from("new-password".to_owned())),
        ),
        connect: false,
    });
    let saved = match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 7,
            profile,
            ..
        } => profile,
        action => panic!("unexpected action: {action:?}"),
    };
    assert!(fake.matches(second_id, "new-password"));
    let loaded = ProfileStore::new(path.clone()).load().unwrap();
    assert_eq!(
        loaded.iter().map(|profile| profile.id).collect::<Vec<_>>(),
        ids
    );
    assert_eq!(loaded[1].name, "renamed");

    runtime.dispatch(Command::SaveProfile {
        request_id: 8,
        submission: submission(saved, CredentialUpdate::Forget),
        connect: false,
    });
    match next_action(&mut receiver).await {
        Action::ProfileSaved {
            request_id: 8,
            profile,
            ..
        } => assert_eq!(profile.credential_policy, CredentialPolicy::None),
        action => panic!("unexpected action: {action:?}"),
    }
    assert!(!fake.contains(second_id));
    runtime.shutdown().await;
}

#[tokio::test]
async fn elasticsearch_auth_and_ca_changes_reconnect_and_store_api_key_encrypted() {
    use lazydb::{
        model::profile_manager::ProfileDraft,
        persistence::local_credentials::LocalCredentialStore,
        profile::{ElasticsearchAuth, ElasticsearchConnectionOptions},
    };
    let temp = TempDir::new().unwrap();
    let store = ProfileStore::new(temp.path().join("connections.toml"));
    let key_path = store.credential_key_path();
    let mut profile = import_connection_url("elasticsearchs://localhost:19201", Some("search"))
        .unwrap()
        .profile;
    profile.elasticsearch_options = Some(ElasticsearchConnectionOptions::default());
    store.save(vec![profile.clone()]).unwrap();
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) = runtime(
        vec![profile.clone()],
        HashSet::from([profile.id]),
        store.clone(),
        Arc::clone(&fake),
    );
    let mut draft = ProfileDraft::edit(&profile, false);
    draft.set_elasticsearch_auth(ElasticsearchAuth::ApiKey);
    draft.set_password("encoded-test-api-key");
    runtime.dispatch(Command::SaveProfile {
        request_id: 80,
        submission: draft.validate(&[]).unwrap(),
        connect: false,
    });
    let saved = match next_action(&mut receiver).await {
        Action::ProfileSaved {
            profile, change, ..
        } => {
            assert!(change.connection_settings_changed);
            assert!(change.credentials_changed);
            profile
        }
        action => panic!("unexpected action: {action:?}"),
    };
    let CredentialPolicy::LocalEncrypted(encrypted) = &saved.credential_policy else {
        panic!("API key was not encrypted");
    };
    let local = LocalCredentialStore::new(key_path, "lazydb");
    assert_eq!(
        local.decrypt(saved.id, encrypted).unwrap().expose_secret(),
        "encoded-test-api-key"
    );
    let serialized = fs::read_to_string(store.path()).unwrap();
    assert!(!serialized.contains("encoded-test-api-key"));
    assert_eq!(store.load().unwrap().profiles[0], saved);
    let mut draft = ProfileDraft::edit(&saved, true);
    draft.ca_cert_path.set("/test/custom-ca.pem");
    runtime.dispatch(Command::SaveProfile {
        request_id: 81,
        submission: draft.validate(&[]).unwrap(),
        connect: false,
    });
    match next_action(&mut receiver).await {
        Action::ProfileSaved {
            profile, change, ..
        } => {
            assert!(change.connection_settings_changed);
            assert!(!change.credentials_changed);
            assert_eq!(profile.credential_policy, saved.credential_policy);
        }
        action => panic!("unexpected action: {action:?}"),
    }
    assert_eq!(fake.calls(), (0, 0, 0, 0));
    runtime.shutdown().await;
}

#[tokio::test]
async fn profile_save_failure_restores_the_previous_keyring_value() {
    let temp = TempDir::new().unwrap();
    let blocked_parent = temp.path().join("blocked");
    fs::write(&blocked_parent, "not a directory").unwrap();
    let mut profile = postgres_profile("rollback");
    let profile_id = profile.id;
    profile.credential_policy = CredentialPolicy::Keyring(keyring_ref(profile_id));
    let fake = Arc::new(FakeSecretStore::default());
    fake.seed(profile_id, "old-password");
    let (mut runtime, mut receiver) = runtime(
        vec![profile.clone()],
        HashSet::from([profile_id]),
        ProfileStore::new(blocked_parent.join("connections.toml")),
        Arc::clone(&fake),
    );

    runtime.dispatch(Command::SaveProfile {
        request_id: 7,
        submission: submission(
            profile,
            CredentialUpdate::Remember(SecretString::from("new-password".to_owned())),
        ),
        connect: false,
    });

    match next_action(&mut receiver).await {
        Action::ProfileSaveFailed {
            request_id: 7,
            message,
        } => assert!(message.contains("Unable to save")),
        action => panic!("unexpected action: {action:?}"),
    }
    assert!(fake.matches(profile_id, "old-password"));
    // The transaction lock fails before any keyring operation is attempted.
    assert_eq!(fake.calls().2, 0);
    runtime.shutdown().await;
}

#[tokio::test]
async fn delete_removes_metadata_and_keyring_value() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let mut profile = postgres_profile("delete");
    let profile_id = profile.id;
    profile.credential_policy = CredentialPolicy::Keyring(keyring_ref(profile_id));
    let store = ProfileStore::new(path.clone());
    store.save(std::slice::from_ref(&profile)).unwrap();
    let fake = Arc::new(FakeSecretStore::default());
    fake.seed(profile_id, "stored-password");
    let (mut runtime, mut receiver) = runtime(
        vec![profile],
        HashSet::from([profile_id]),
        store,
        Arc::clone(&fake),
    );

    runtime.dispatch(Command::DeleteProfile {
        request_id: 8,
        profile_id,
    });

    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileDeleted {
            request_id: 8,
            profile_id: deleted,
            active_connection: None,
        } if deleted == profile_id
    ));
    assert!(!fake.contains(profile_id));
    assert!(ProfileStore::new(path).load().unwrap().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn deleting_multiple_profiles_keeps_disk_and_runtime_in_sync() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let store = ProfileStore::new(path);
    let first = sqlite_profile("first");
    let middle = import_connection_url("redis://localhost:6379/0", Some("middle"))
        .unwrap()
        .profile;
    let last = postgres_profile("last");
    let profiles = vec![first.clone(), middle.clone(), last.clone()];
    store.save(profiles.clone()).unwrap();
    let persisted = profiles.iter().map(|profile| profile.id).collect();
    let (mut runtime, mut receiver) = runtime(
        profiles,
        persisted,
        store.clone(),
        Arc::new(FakeSecretStore::default()),
    );

    for (request_id, deleted, remaining) in [
        (20, middle.id, vec![first.clone(), last.clone()]),
        (21, first.id, vec![last.clone()]),
        (22, last.id, Vec::new()),
    ] {
        runtime.dispatch(Command::DeleteProfile {
            request_id,
            profile_id: deleted,
        });
        assert!(matches!(
            next_action(&mut receiver).await,
            Action::ProfileDeleted {
                request_id: completed,
                profile_id,
                ..
            } if completed == request_id && profile_id == deleted
        ));
        let loaded = store.load().unwrap();
        assert_eq!(loaded.profiles, remaining);
        assert!(!loaded.profiles.iter().any(|profile| profile.id == deleted));
    }

    runtime.shutdown().await;
    assert!(store.load().unwrap().is_empty());
}

#[tokio::test]
async fn delete_persistence_failure_restores_the_keyring_value() {
    let temp = TempDir::new().unwrap();
    let blocked_parent = temp.path().join("blocked");
    fs::write(&blocked_parent, "not a directory").unwrap();
    let mut profile = postgres_profile("delete-rollback");
    let profile_id = profile.id;
    profile.credential_policy = CredentialPolicy::Keyring(keyring_ref(profile_id));
    let fake = Arc::new(FakeSecretStore::default());
    fake.seed(profile_id, "stored-password");
    let (mut runtime, mut receiver) = runtime(
        vec![profile],
        HashSet::from([profile_id]),
        ProfileStore::new(blocked_parent.join("connections.toml")),
        Arc::clone(&fake),
    );

    runtime.dispatch(Command::DeleteProfile {
        request_id: 9,
        profile_id,
    });

    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileDeleteFailed { request_id: 9, .. }
    ));
    assert!(fake.matches(profile_id, "stored-password"));
    runtime.shutdown().await;
}

#[tokio::test]
async fn delete_persistence_failure_preserves_profile_and_can_be_retried() {
    let temp = TempDir::new().unwrap();
    let blocked_parent = temp.path().join("blocked");
    fs::write(&blocked_parent, "not a directory").unwrap();
    let profile = sqlite_profile("retry-delete");
    let profile_id = profile.id;
    let store_path = blocked_parent.join("connections.toml");
    let (mut runtime, mut receiver) = runtime(
        vec![profile.clone()],
        HashSet::from([profile_id]),
        ProfileStore::new(store_path.clone()),
        Arc::new(FakeSecretStore::default()),
    );

    runtime.dispatch(Command::DeleteProfile {
        request_id: 10,
        profile_id,
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileDeleteFailed { request_id: 10, .. }
    ));

    fs::remove_file(&blocked_parent).unwrap();
    let store = ProfileStore::new(store_path);
    store.save(vec![profile.clone()]).unwrap();
    runtime.dispatch(Command::DeleteProfile {
        request_id: 11,
        profile_id,
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileDeleted {
            request_id: 11,
            profile_id: deleted,
            ..
        } if deleted == profile_id
    ));
    assert!(store.load().unwrap().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn deleting_the_active_profile_requests_an_explicit_disconnect() {
    let temp = TempDir::new().unwrap();
    let profile = sqlite_profile("active");
    let profile_id = profile.id;
    let target = ExecutionTarget::from_profile(&profile);
    let store = ProfileStore::new(temp.path().join("connections.toml"));
    store.save(std::slice::from_ref(&profile)).unwrap();
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) =
        runtime(vec![profile], HashSet::from([profile_id]), store, fake);

    runtime.dispatch(Command::Connect {
        profile_id,
        generation: 1,
        target,
        console_id: Uuid::new_v4(),
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ConnectionSucceeded {
            profile_id: connected,
            generation: 1,
            ..
        } if connected == profile_id
    ));

    runtime.dispatch(Command::DeleteProfile {
        request_id: 10,
        profile_id,
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileDeleted {
            request_id: 10,
            profile_id: deleted,
            active_connection: Some(ConnectionIdentity {
                profile_id: active,
                generation: 1,
            }),
        } if deleted == profile_id && active == profile_id
    ));

    runtime.dispatch(Command::Disconnect {
        connection: ConnectionIdentity {
            profile_id,
            generation: 1,
        },
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::DisconnectCompleted {
            connection: ConnectionIdentity {
                profile_id: disconnected,
                generation: 1,
            },
        } if disconnected == profile_id
    ));
    runtime.shutdown().await;
}

#[tokio::test]
async fn deleting_a_profile_invalidates_its_in_flight_connection() {
    let temp = TempDir::new().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let profile = import_connection_url(
        &format!("postgres://127.0.0.1:{port}/lazydb"),
        Some("pending"),
    )
    .unwrap()
    .profile;
    let profile_id = profile.id;
    let target = ExecutionTarget::from_profile(&profile);
    let store = ProfileStore::new(temp.path().join("connections.toml"));
    store.save(std::slice::from_ref(&profile)).unwrap();
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) =
        runtime(vec![profile], HashSet::from([profile_id]), store, fake);
    let (accepted_sender, accepted_receiver) = tokio::sync::oneshot::channel();
    let (release_sender, release_receiver) = std::sync::mpsc::channel();
    let server = tokio::task::spawn_blocking(move || {
        let (socket, _) = listener.accept().unwrap();
        let _ = accepted_sender.send(());
        let _ = release_receiver.recv_timeout(Duration::from_secs(3));
        drop(socket);
    });

    runtime.dispatch(Command::Connect {
        profile_id,
        generation: 1,
        target,
        console_id: Uuid::new_v4(),
    });
    timeout(Duration::from_secs(3), accepted_receiver)
        .await
        .unwrap()
        .unwrap();
    runtime.dispatch(Command::DeleteProfile {
        request_id: 11,
        profile_id,
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileDeleted {
            request_id: 11,
            profile_id: deleted,
            active_connection: None,
        } if deleted == profile_id
    ));

    release_sender.send(()).unwrap();
    server.await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), receiver.recv())
            .await
            .is_err()
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn ad_hoc_profiles_stay_out_of_toml_until_explicitly_saved() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("connections.toml");
    let ad_hoc = sqlite_profile("ad-hoc");
    let saved = sqlite_profile("saved");
    let ad_hoc_id = ad_hoc.id;
    let saved_id = saved.id;
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) = runtime(
        vec![ad_hoc.clone()],
        HashSet::new(),
        ProfileStore::new(path.clone()),
        fake,
    );

    runtime.dispatch(Command::SaveProfile {
        request_id: 11,
        submission: submission(saved, CredentialUpdate::Preserve),
        connect: false,
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileSaved { request_id: 11, .. }
    ));
    let loaded = ProfileStore::new(path.clone()).load().unwrap();
    assert_eq!(
        loaded.iter().map(|profile| profile.id).collect::<Vec<_>>(),
        [saved_id]
    );

    runtime.dispatch(Command::SaveProfile {
        request_id: 12,
        submission: submission(ad_hoc, CredentialUpdate::Preserve),
        connect: false,
    });
    assert!(matches!(
        next_action(&mut receiver).await,
        Action::ProfileSaved { request_id: 12, .. }
    ));
    let loaded = ProfileStore::new(path).load().unwrap();
    assert_eq!(
        loaded.iter().map(|profile| profile.id).collect::<Vec<_>>(),
        [ad_hoc_id, saved_id]
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn app_changes_only_after_runtime_completion_is_applied() {
    let temp = TempDir::new().unwrap();
    let fake = Arc::new(FakeSecretStore::default());
    let (mut runtime, mut receiver) = runtime(
        Vec::new(),
        HashSet::new(),
        ProfileStore::new(temp.path().join("connections.toml")),
        fake,
    );
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let draft = app
        .profile_manager
        .as_mut()
        .unwrap()
        .draft
        .as_mut()
        .unwrap();
    draft.name.set("app-owned");
    draft.database.set("lazydb");
    let commands = app.update(Action::ProfileSave { connect: false });
    assert!(app.profiles.is_empty());
    for command in commands {
        runtime.dispatch(command);
    }

    let completion = next_action(&mut receiver).await;
    assert!(app.profiles.is_empty());
    app.update(completion);
    assert_eq!(app.profiles.len(), 1);
    runtime.shutdown().await;
}

#[tokio::test]
async fn bigquery_option_edits_invalidate_connections() {
    use lazydb::profile::BigQueryOptions;
    let temp = TempDir::new().unwrap();
    let store = ProfileStore::new(temp.path().join("connections.toml"));
    let original = import_connection_url("bigquery://billing-project/analytics", None)
        .unwrap()
        .profile;
    store.save(vec![original.clone()]).unwrap();
    let (mut runtime, mut receiver) = runtime(
        vec![original.clone()],
        HashSet::from([original.id]),
        store,
        Arc::new(FakeSecretStore::default()),
    );
    let defaults = BigQueryOptions::default();
    for (index, options) in [
        BigQueryOptions {
            credentials_file: Some("/test/adc.json".into()),
            ..defaults.clone()
        },
        BigQueryOptions {
            location: Some("EU".into()),
            ..defaults.clone()
        },
        BigQueryOptions {
            data_project: Some("data-project".into()),
            ..defaults.clone()
        },
        BigQueryOptions {
            maximum_bytes_billed: 2_000_000_000,
            ..defaults.clone()
        },
        BigQueryOptions {
            query_timeout_secs: 60,
            ..defaults
        },
    ]
    .into_iter()
    .enumerate()
    {
        // Reset between cases so each option independently proves invalidation.
        for (offset, options) in [Some(options), original.bigquery_options.clone()]
            .into_iter()
            .enumerate()
        {
            let mut edited = original.clone();
            edited.bigquery_options = options;
            runtime.dispatch(Command::SaveProfile {
                request_id: (index * 2 + offset) as u64 + 1,
                submission: submission(edited, CredentialUpdate::Preserve),
                connect: false,
            });
            match next_action(&mut receiver).await {
                Action::ProfileSaved { change, .. } => assert!(change.connection_settings_changed),
                action => panic!("unexpected action: {action:?}"),
            }
        }
    }
    runtime.shutdown().await;
}
