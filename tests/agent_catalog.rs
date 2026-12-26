use std::{fs, sync::Arc};

use async_trait::async_trait;
use lazydb::{
    agent::{context::AgentProjectContext, service::AgentService},
    db::DatabaseConnection,
    persistence::{
        credentials::CredentialResolver,
        local_credentials::LocalCredentialStore,
        secrets::{SecretStore, SecretStoreError},
    },
    profile::import_connection_url,
};
use secrecy::SecretString;
use tempfile::TempDir;
use uuid::Uuid;

struct EmptySecrets;
#[async_trait]
impl SecretStore for EmptySecrets {
    async fn available(&self) -> Result<(), SecretStoreError> {
        Ok(())
    }
    async fn get(&self, _: Uuid) -> Result<Option<SecretString>, SecretStoreError> {
        Ok(None)
    }
    async fn set(&self, _: Uuid, _: &SecretString) -> Result<(), SecretStoreError> {
        Ok(())
    }
    async fn delete(&self, _: Uuid) -> Result<(), SecretStoreError> {
        Ok(())
    }
}

#[tokio::test]
async fn searches_sqlite_catalog_with_target_identity() {
    let temp = TempDir::new().unwrap();
    fs::create_dir(temp.path().join(".git")).unwrap();
    let db = temp.path().join("catalog.db");
    let profile = import_connection_url(&format!("sqlite://{}", db.display()), Some("catalog"))
        .unwrap()
        .profile;
    let connection = DatabaseConnection::connect(&profile, None).await.unwrap();
    connection
        .execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT);")
        .await
        .unwrap();
    connection.close().await;
    let service = AgentService::new(
        AgentProjectContext::resolve(Some(temp.path())).unwrap(),
        vec![profile],
        CredentialResolver::new(
            Arc::new(EmptySecrets),
            LocalCredentialStore::new(temp.path().join("key"), "test"),
        ),
    );

    let result = service
        .search_schema(None, "user".into(), 10)
        .await
        .unwrap();
    assert_eq!(result.target.connection.name, "catalog");
    let hit = result.hits.iter().find(|hit| hit.name == "users").unwrap();
    assert_eq!(
        serde_json::json!(hit).get("comment"),
        Some(&serde_json::Value::Null)
    );
}

#[test]
fn sql_server_profile_is_visible_to_generic_agent_catalog_service() {
    let temp = TempDir::new().unwrap();
    let profile = import_connection_url("sqlserver://db.example.test/app", Some("mssql"))
        .unwrap()
        .profile;
    let service = AgentService::new(
        AgentProjectContext::resolve(Some(temp.path())).unwrap(),
        vec![profile],
        CredentialResolver::new(
            Arc::new(EmptySecrets),
            LocalCredentialStore::new(temp.path().join("key"), "test"),
        ),
    );

    assert_eq!(
        service.connections()[0].kind,
        lazydb::profile::DatabaseKind::SqlServer
    );
}

#[tokio::test]
async fn description_preserves_duckdb_primary_key_memberships_in_constraint_order() {
    let temp = TempDir::new().unwrap();
    let profile = import_connection_url(
        &format!("duckdb:{}", temp.path().join("keys.duckdb").display()),
        Some("keys"),
    )
    .unwrap()
    .profile;
    let connection = DatabaseConnection::connect(&profile, None).await.unwrap();
    connection
        .execute("CREATE TABLE items(a INTEGER, b INTEGER, other TEXT, PRIMARY KEY (b, a))")
        .await
        .unwrap();
    connection.close().await;
    let service = AgentService::new(
        AgentProjectContext::resolve(Some(temp.path())).unwrap(),
        vec![profile],
        CredentialResolver::new(
            Arc::new(EmptySecrets),
            LocalCredentialStore::new(temp.path().join("key"), "test"),
        ),
    );
    let result = service.describe_object(None, "items", false).await.unwrap();
    let column = |name: &str| result.columns.iter().find(|c| c["name"] == name).unwrap();
    assert_eq!(column("a")["primary_key_position"], 2);
    assert_eq!(column("b")["primary_key_position"], 1);
    assert!(column("other").get("primary_key_position").is_none());
}

#[tokio::test]
async fn description_pages_wide_sqlite_tables_and_marks_incomplete_metadata() {
    let temp = TempDir::new().unwrap();
    let profile = import_connection_url(
        &format!("sqlite://{}", temp.path().join("wide.db").display()),
        Some("wide"),
    )
    .unwrap()
    .profile;
    let connection = DatabaseConnection::connect(&profile, None).await.unwrap();
    let columns = (1..=501)
        .map(|i| format!("c{i} INTEGER"))
        .collect::<Vec<_>>()
        .join(", ");
    connection
        .execute(&format!(
            "CREATE TABLE wide_data({columns}, PRIMARY KEY(c501))"
        ))
        .await
        .unwrap();
    connection.close().await;
    let service = AgentService::new(
        AgentProjectContext::resolve(Some(temp.path())).unwrap(),
        vec![profile],
        CredentialResolver::new(
            Arc::new(EmptySecrets),
            LocalCredentialStore::new(temp.path().join("key"), "test"),
        ),
    );
    for ddl in [false, true] {
        let full = service
            .describe_object(None, "wide_data", ddl)
            .await
            .unwrap();
        assert_eq!(full.columns.len(), 501);
        assert_eq!(full.constraints[0]["columns"][0], "c501");
        assert!(!full.truncated);
    }
    let bounded = service
        .with_limits(500, 2048)
        .describe_object(None, "wide_data", false)
        .await
        .unwrap();
    assert!(bounded.truncated);
    assert!(serde_json::to_vec(&bounded).unwrap().len() <= 2048);
}
