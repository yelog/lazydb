use std::{fs, sync::Arc};

use async_trait::async_trait;
use lazydb::agent::policy::WritePolicy;
use lazydb::{
    agent::{context::AgentProjectContext, selection::AgentErrorCode, service::AgentService},
    persistence::{
        credentials::CredentialResolver,
        local_credentials::LocalCredentialStore,
        secrets::{SecretStore, SecretStoreError},
    },
    profile::{ConnectionProfile, Environment, ProfileAccess, import_connection_url},
};
use secrecy::SecretString;
use tempfile::TempDir;
use uuid::Uuid;

#[derive(Default)]
struct EmptySecrets;

#[async_trait]
impl SecretStore for EmptySecrets {
    async fn available(&self) -> Result<(), SecretStoreError> {
        Ok(())
    }
    async fn get(&self, _id: Uuid) -> Result<Option<SecretString>, SecretStoreError> {
        Ok(None)
    }
    async fn set(&self, _id: Uuid, _value: &SecretString) -> Result<(), SecretStoreError> {
        Ok(())
    }
    async fn delete(&self, _id: Uuid) -> Result<(), SecretStoreError> {
        Ok(())
    }
}

fn service(temp: &TempDir, profiles: Vec<ConnectionProfile>) -> AgentService {
    let context = AgentProjectContext::resolve(Some(temp.path())).unwrap();
    let resolver = CredentialResolver::new(
        Arc::new(EmptySecrets),
        LocalCredentialStore::new(temp.path().join("credential.key"), "test"),
    );
    AgentService::new(context, profiles, resolver).with_limits(2, 1024 * 1024)
}

fn sqlite_profile(path: &std::path::Path, name: &str) -> ConnectionProfile {
    import_connection_url(&format!("sqlite://{}", path.display()), Some(name))
        .unwrap()
        .profile
}

fn duckdb_profile(path: &std::path::Path, name: &str) -> ConnectionProfile {
    import_connection_url(&format!("duckdb:{}", path.display()), Some(name))
        .unwrap()
        .profile
}

#[test]
fn bigquery_agent_selection_keeps_billing_project_and_driver_limits() {
    let profile = import_connection_url(
        "bigquery://billing-project/analytics?data_project=data-project&maximum_bytes_billed=123456&query_timeout_secs=45",
        Some("warehouse"),
    ).unwrap().profile;
    let temp = TempDir::new().unwrap();
    let service = service(&temp, vec![profile]);
    let selected = service.select(None).unwrap();
    assert_eq!(
        selected.profile.database.as_deref(),
        Some("billing-project")
    );
    assert_eq!(selected.profile.catalog_database(), Some("data-project"));
    let options = selected.profile.bigquery_options.as_ref().unwrap();
    assert_eq!(options.maximum_bytes_billed, 123456);
    assert_eq!(options.query_timeout_secs, 45);
    assert_eq!(
        service.connections()[0].database.as_deref(),
        Some("billing-project")
    );
    let serialized = serde_json::to_value(&service.connections()[0]).unwrap();
    assert!(serialized.get("credentials_file").is_none());
}

#[test]
fn connection_projection_never_exposes_sql_server_credentials() {
    let mut profile = import_connection_url("sqlserver://db.example.test/app", Some("mssql"))
        .unwrap()
        .profile;
    profile.user = Some("sa".into());
    profile.credential_policy = lazydb::profile::CredentialPolicy::Prompt;
    let temp = TempDir::new().unwrap();
    let service = service(&temp, vec![profile]);
    let serialized = serde_json::to_string(&service.connections()).unwrap();

    assert!(serialized.contains("db.example.test"));
    assert!(serialized.contains("sa"));
    assert!(!serialized.contains("password"));
    assert!(!serialized.contains("credential_policy"));
}

#[tokio::test]
async fn context_lists_current_project_before_global_and_excludes_other_project() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut current = import_connection_url(":memory:", Some("current"))
        .unwrap()
        .profile;
    current.access = ProfileAccess::Projects { roots: vec![root] };
    let global = import_connection_url(":memory:", Some("global"))
        .unwrap()
        .profile;
    let mut other = import_connection_url(":memory:", Some("other"))
        .unwrap()
        .profile;
    other.access = ProfileAccess::Projects {
        roots: vec![temp.path().join("other")],
    };

    let service = service(&temp, vec![current, global, other]);
    let names = service
        .connections()
        .into_iter()
        .map(|profile| profile.name)
        .collect::<Vec<_>>();
    assert_eq!(names, ["current", "global"]);
}

#[tokio::test]
async fn query_returns_typed_rows_and_target_identity() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let db = temp.path().join("app.db");
    let profile = sqlite_profile(&db, "app-dev");
    let setup = lazydb::db::DatabaseConnection::connect(&profile, None)
        .await
        .unwrap();
    setup.execute("CREATE TABLE users (id INTEGER, name TEXT); INSERT INTO users VALUES (1, 'Ada'), (2, NULL);").await.unwrap();
    setup.close().await;

    let service = service(&temp, vec![profile]);
    let result = service
        .query(None, "SELECT id, name FROM users ORDER BY id")
        .await
        .unwrap();
    assert_eq!(result.target.connection.name, "app-dev");
    assert_eq!(
        result.target.connection.environment,
        lazydb::profile::Environment::Development
    );
    assert_eq!(result.outcome.row_count, 2);
    assert!(matches!(
        result.outcome.result_sets[0].rows[1][1],
        lazydb::db::value::CellValue::Null
    ));
    assert!(!result.outcome.truncated);
}

#[tokio::test]
async fn duckdb_headless_query_search_and_write_use_native_file_profile() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let path = temp.path().join("agent.duckdb");
    let profile = duckdb_profile(&path, "analytics");
    let setup = lazydb::db::DatabaseConnection::connect(&profile, None)
        .await
        .unwrap();
    setup.execute("CREATE TABLE events (id INTEGER PRIMARY KEY, label VARCHAR); INSERT INTO events VALUES (1, 'opened')").await.unwrap();
    setup.close().await;

    let service = service(&temp, vec![profile.clone()]);
    let query = service
        .query(None, "SELECT id, label FROM events")
        .await
        .unwrap();
    assert_eq!(query.outcome.row_count, 1);
    assert_eq!(
        query.target.connection.kind,
        lazydb::profile::DatabaseKind::DuckDb
    );
    let search = service
        .search_schema(None, "events".into(), 10)
        .await
        .unwrap();
    assert!(search.hits.iter().any(|hit| hit.name == "events"));
    let write = service
        .execute(
            None,
            "INSERT INTO events VALUES (2, 'returned')",
            WritePolicy::All,
        )
        .await
        .unwrap();
    assert_eq!(
        write.target.connection.kind,
        lazydb::profile::DatabaseKind::DuckDb
    );
    let verify = lazydb::db::DatabaseConnection::connect(&profile, None)
        .await
        .unwrap();
    let rows = verify.execute("SELECT count(*) FROM events").await.unwrap();
    assert_eq!(
        rows.result_sets[0].rows[0][0],
        lazydb::db::value::CellValue::Integer(2)
    );
    verify.close().await;
}

#[tokio::test]
async fn query_rejects_write_before_database_io() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let db = temp.path().join("missing.db");
    let service = service(&temp, vec![sqlite_profile(&db, "app-dev")]);
    let error = service
        .query(None, "UPDATE users SET name = 'x'")
        .await
        .unwrap_err();
    assert!(error.message.contains("query rejected"));
    assert!(error.message.contains("UPDATE missing outer WHERE"));
    assert!(!error.message.contains("users"));
    assert!(!db.exists());
}

#[tokio::test]
async fn production_denial_reports_the_risky_statement_before_database_io() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("missing.db");
    let mut profile = sqlite_profile(&path, "app-prod");
    profile.read_only = false;
    profile.environment = Environment::Production;
    let service = service(&temp, vec![profile]);
    let error = service
        .execute(
            None,
            "SELECT 1; DELETE FROM orders; SELECT 2",
            WritePolicy::NonProduction,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, AgentErrorCode::PolicyDenied);
    assert!(error.message.contains("--write-policy all"));
    assert!(error.message.contains("#2/3 DELETE missing outer WHERE"));
    assert!(!error.message.contains("orders"));
    assert!(!path.exists());
}

#[tokio::test]
async fn tidb_query_rejects_sequence_writes_and_nested_locks_before_database_io() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let mut profile = import_connection_url("tidb://db.example.test/app", Some("tidb"))
        .unwrap()
        .profile;
    profile.read_only = false;
    let service = service(&temp, vec![profile]);
    for sql in [
        "SELECT NEXTVAL(seq)",
        "SELECT SETVAL(seq, 100)",
        "SELECT (SELECT NEXTVAL(seq))",
        "SELECT (SELECT id FROM t FOR UPDATE)",
    ] {
        let error = service.query(None, sql).await.unwrap_err();
        assert_eq!(error.code, AgentErrorCode::PolicyDenied, "{sql}");
        assert!(error.message.contains("query rejected"), "{sql}: {error}");
    }
}

#[tokio::test]
async fn execute_reports_server_policy_denial_before_database_io() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let db = temp.path().join("missing.db");
    let service = service(&temp, vec![sqlite_profile(&db, "app-dev")]);

    let error = service
        .execute(None, "UPDATE users SET name = 'x'", WritePolicy::Deny)
        .await
        .unwrap_err();

    assert_eq!(error.code, AgentErrorCode::PolicyDenied);
    assert_eq!(
        error.message,
        "write rejected: the MCP server write policy is deny; restart it with --write-policy non-production for writable development or staging connections"
    );
    assert!(!error.message.contains("ServerWritePolicyDenied"));
    assert!(!db.exists());
}

#[tokio::test]
async fn execute_reports_read_only_profile_before_database_io() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let db = temp.path().join("missing.db");
    let mut profile = sqlite_profile(&db, "app-dev");
    profile.read_only = true;
    profile.environment = Environment::Development;
    let service = service(&temp, vec![profile]);

    let error = service
        .execute(None, "UPDATE users SET name = 'x'", WritePolicy::All)
        .await
        .unwrap_err();

    assert_eq!(
        error.message,
        "write rejected: the selected connection is configured as read-only"
    );
    assert!(!db.exists());
}
