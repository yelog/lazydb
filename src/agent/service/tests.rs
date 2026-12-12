use super::*;
use crate::profile::{CredentialPolicy, ProfileAccess, import_connection_url};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

fn saved_service(path: &Path, profile: ConnectionProfile) -> AgentService {
    let store = ProfileStore::new(path.join("connections.toml"));
    store.save(std::slice::from_ref(&profile)).unwrap();
    let mut service = AgentService::new(
        AgentProjectContext::resolve(Some(path)).unwrap(),
        vec![profile],
        CredentialResolver::new(
            Arc::new(NativeSecretStore),
            LocalCredentialStore::new(path.join("key"), "test"),
        ),
    );
    service.profile_store = Some(store);
    service
}

#[tokio::test]
async fn mcp_query_rechecks_saved_access_before_resolving_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let mut profile = import_connection_url("postgres://worker@localhost/app", None)
        .unwrap()
        .profile;
    profile.credential_policy = CredentialPolicy::Prompt;
    let service = saved_service(temp.path(), profile.clone()).with_mcp_query_pool();
    let store = service.profile_store.as_ref().unwrap();
    assert_eq!(
        service.query(None, "SELECT 1").await.unwrap_err().code,
        AgentErrorCode::CredentialFailure
    );
    profile.access = ProfileAccess::Projects {
        roots: vec![temp.path().join("elsewhere")],
    };
    store.save(&[profile]).unwrap();
    assert_eq!(
        service.query(None, "SELECT 1").await.unwrap_err().code,
        AgentErrorCode::NoVisibleConnections
    );
}

fn postgres_service(path: &Path) -> Option<AgentService> {
    let url = std::env::var("LAZYDB_TEST_POSTGRES_URL").ok()?;
    let imported = import_connection_url(&url, None).unwrap();
    let password = imported.transient_password?;
    let mut profile = imported.profile;
    if !QueryPool::eligible(&profile) {
        return None;
    }
    let store = LocalCredentialStore::new(path.join("key"), "test");
    profile.credential_policy =
        CredentialPolicy::LocalEncrypted(store.encrypt(profile.id, &password).unwrap());
    Some(saved_service(path, profile))
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database with password authentication"]
async fn mcp_reuses_clean_postgres_sessions_with_limits_and_rechecks_policy() {
    let temp = tempfile::tempdir().unwrap();
    let service =
        postgres_service(temp.path()).expect("password-authenticated PostgreSQL test URL required");
    let service = service.with_limits(2, 1024).with_mcp_query_pool();
    let mut pids = HashSet::new();
    for _ in 0..6 {
        let outcome = service
            .query(
                None,
                "SELECT pg_backend_pid(),
                current_setting('application_name'), current_setting('transaction_read_only'),
                set_config('application_name', 'changed', false)",
            )
            .await
            .unwrap()
            .outcome;
        let row = &outcome.result_sets[0].rows[0];
        pids.insert(row[0].clipboard_text());
        assert_eq!(row[1].clipboard_text(), "lazydb");
        assert_eq!(row[2].clipboard_text(), "on");
        assert_eq!(row[3].clipboard_text(), "changed");
    }
    assert!(pids.len() <= 2, "a clean session must be reused");
    assert_eq!(
        service
            .query(None, "DELETE FROM denied")
            .await
            .unwrap_err()
            .code,
        AgentErrorCode::PolicyDenied
    );
    let result = service
        .query(None, "SELECT n FROM generate_series(1, 5) AS n")
        .await
        .unwrap();
    assert!(result.outcome.truncated);
    assert_eq!(result.outcome.row_count, 2);
    let empty = service
        .query(None, "SELECT 1 AS kept WHERE false")
        .await
        .unwrap();
    assert_eq!(empty.outcome.result_sets[0].columns[0].name, "kept");
    assert!(service.query(None, "SELECT 1 / 0").await.is_err());
    assert!(service.query(None, "SELECT 1").await.is_ok());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(200),
            service.query(None, "SELECT pg_sleep(10)")
        )
        .await
        .is_err()
    );
    assert!(service.query(None, "SELECT 1").await.is_ok());
    service.shutdown().await;
}

#[tokio::test]
#[ignore = "manual PostgreSQL comparison with a password-authenticated LAZYDB_TEST_POSTGRES_URL"]
async fn mcp_postgres_query_latency() {
    async fn sample(service: &AgentService, label: &str) {
        service.query(None, "SELECT 1").await.unwrap();
        let mut elapsed = Vec::new();
        for _ in 0..50 {
            let start = Instant::now();
            service.query(None, "SELECT 1").await.unwrap();
            elapsed.push(start.elapsed());
        }
        elapsed.sort_unstable();
        eprintln!(
            "MCP PostgreSQL SELECT 1 {label} n=50 p50={:?} p95={:?}",
            elapsed[24], elapsed[47]
        );
    }
    let temp = tempfile::tempdir().unwrap();
    let Some(service) = postgres_service(temp.path()) else {
        eprintln!("skipping latency comparison, requires a direct PostgreSQL test profile");
        return;
    };
    sample(&service, "one-shot").await;
    let service = service.with_mcp_query_pool();
    sample(&service, "pooled").await;
    service.shutdown().await;
}
