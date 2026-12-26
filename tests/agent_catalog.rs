use std::{fs, sync::Arc};

use async_trait::async_trait;
use lazydb::{
    agent::{
        catalog::{Coverage, RelationshipDirection as Direction},
        context::AgentProjectContext,
        selection::AgentErrorCode,
        service::AgentService,
    },
    db::DatabaseConnection,
    persistence::{
        credentials::CredentialResolver,
        local_credentials::LocalCredentialStore,
        secrets::{SecretStore, SecretStoreError},
    },
    profile::{ConnectionProfile, import_connection_url},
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
    assert_eq!(result.metadata_status.foreign_keys, Coverage::Unsupported);
    let keys = service
        .relationships(None, "items", Direction::Both, 50, None)
        .await
        .unwrap();
    assert_eq!(keys.coverage.outgoing, Some(Coverage::Unsupported));
    assert_eq!(keys.coverage.incoming, Some(Coverage::Unsupported));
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
    assert_eq!(bounded.metadata_status.columns, Coverage::Partial);
    assert!(serde_json::to_vec(&bounded).unwrap().len() <= 2048);
}

fn local_service(temp: &TempDir, profile: ConnectionProfile) -> AgentService {
    AgentService::new(
        AgentProjectContext::resolve(Some(temp.path())).unwrap(),
        vec![profile],
        CredentialResolver::new(
            Arc::new(EmptySecrets),
            LocalCredentialStore::new(temp.path().join("key"), "test"),
        ),
    )
}

async fn sqlite_fixture(temp: &TempDir, sql: &str) -> ConnectionProfile {
    let profile = import_connection_url(
        &format!("sqlite://{}", temp.path().join("orders.test.db").display()),
        Some("orders"),
    )
    .unwrap()
    .profile;
    let db = DatabaseConnection::connect(&profile, None).await.unwrap();
    db.execute(sql).await.unwrap();
    db.close().await;
    profile
}

#[tokio::test]
async fn exact_names_round_trip_even_when_search_is_truncated() {
    let temp = TempDir::new().unwrap();
    let mut ddl = String::from(
        r#"CREATE TABLE main(id INTEGER PRIMARY KEY);
        CREATE TABLE "order.items"("id" INTEGER);
        CREATE TABLE "a""b.c"(id INTEGER);
        CREATE TABLE common(id INTEGER);
        CREATE INDEX ix_expr ON common(abs(id));"#,
    );
    for index in 0..101 {
        ddl.push_str(&format!("CREATE TABLE common_{index}(x TEXT);"));
    }
    let service = local_service(&temp, sqlite_fixture(&temp, &ddl).await);
    let matches = service
        .search_schema(None, "common".into(), 100)
        .await
        .unwrap();
    assert!(matches.truncated);
    for (query, expected) in [
        ("common", "common"),
        ("items", "order.items"),
        ("main", "main"),
        ("b.c", "a\"b.c"),
    ] {
        let hit = service
            .search_schema(None, query.into(), 10)
            .await
            .unwrap()
            .hits
            .into_iter()
            .find(|hit| hit.name == expected && hit.describe_name.is_some())
            .unwrap();
        let result = service
            .describe_object(None, &hit.describe_name.unwrap(), true)
            .await
            .unwrap();
        assert_eq!(result.object["name"], expected);
        assert!(result.ddl_provenance.is_some());
        if expected == "common" {
            assert_eq!(result.metadata_status.indexes, Coverage::Partial);
        }
        assert!(
            result
                .constraints
                .iter()
                .all(|c| c["kind"] != "foreign_key")
        );
        assert_eq!(result.metadata_status.foreign_keys, Coverage::Complete);
    }
}

#[tokio::test]
async fn composite_parallel_and_self_links_are_ordered_paged_and_cursor_bound() {
    let temp = TempDir::new().unwrap();
    let profile = sqlite_fixture(
        &temp,
        "CREATE TABLE customers(id INTEGER, tenant INTEGER, PRIMARY KEY(tenant,id));
        CREATE TABLE orders(id INTEGER PRIMARY KEY, parent REFERENCES orders(id),
            tenant INTEGER, customer_id INTEGER, ship_id INTEGER,
            FOREIGN KEY(tenant, customer_id) REFERENCES customers,
            FOREIGN KEY(tenant, ship_id) REFERENCES customers(tenant,id));
        CREATE TABLE items(order_id REFERENCES orders(id));
        CREATE TABLE no_links(customer_id INTEGER);
        CREATE TABLE unresolved(id REFERENCES no_links);
        CREATE VIEW invalid_data AS SELECT * FROM does_not_exist;",
    )
    .await;
    let service = local_service(&temp, profile.clone());
    // Sampling this view would fail. Relationship discovery only needs the
    // catalog, even when the referenced business relation is unavailable.
    let view = service
        .relationships(None, "invalid_data", Direction::Both, 50, None)
        .await
        .unwrap();
    assert!(view.relationships.is_empty());
    let all = service
        .relationships(None, "orders", Direction::Both, 50, None)
        .await
        .unwrap();
    assert_eq!(all.coverage.incoming, Some(Coverage::Complete));
    assert_eq!(all.relationships.len(), 4);
    assert!(!all.truncated);
    let outgoing = service
        .relationships(None, "orders", Direction::Outgoing, 50, None)
        .await
        .unwrap();
    assert_eq!(outgoing.relationships.len(), 3);
    assert_eq!(outgoing.coverage.incoming, None);
    let incoming = service
        .relationships(None, "orders", Direction::Incoming, 50, None)
        .await
        .unwrap();
    assert_eq!(incoming.relationships.len(), 2);
    assert!(all.relationships.iter().any(|link| link["column_pairs"]
        == serde_json::json!([["tenant", "tenant"], ["customer_id", "id"]])));
    assert_eq!(
        all.relationships
            .iter()
            .filter(|link| link["from"] == link["to"])
            .count(),
        1
    );
    let no_links = service
        .relationships(None, "no_links", Direction::Outgoing, 50, None)
        .await
        .unwrap();
    assert!(no_links.relationships.is_empty());
    assert_eq!(no_links.coverage.outgoing, Some(Coverage::Complete));
    let unresolved = service
        .relationships(None, "unresolved", Direction::Outgoing, 50, None)
        .await
        .unwrap();
    assert_eq!(unresolved.coverage.outgoing, Some(Coverage::Partial));
    assert!(unresolved.relationships[0]["column_pairs"].is_null());

    let mut gathered = Vec::new();
    let mut cursor = None;
    for _ in 0..4 {
        let result = service
            .relationships(None, "orders", Direction::Both, 1, cursor.as_deref())
            .await
            .unwrap();
        assert_eq!(result.relationships.len(), 1);
        assert_eq!(result.truncated, result.next_cursor.is_some());
        cursor = result.next_cursor;
        gathered.extend(result.relationships);
    }
    assert!(cursor.is_none());
    assert_eq!(gathered, all.relationships);
    let first = service
        .relationships(None, "orders", Direction::Both, 1, None)
        .await
        .unwrap();
    let cursor = first.next_cursor.as_deref();
    let mut other_scope = profile.clone();
    other_scope.catalog_scope.databases = lazydb::profile::CatalogSelection::All;
    assert_eq!(
        local_service(&temp, other_scope)
            .relationships(None, "orders", Direction::Both, 1, cursor)
            .await
            .unwrap_err()
            .code,
        AgentErrorCode::InvalidArgument
    );
    let mut other_profile = profile.clone();
    other_profile.id = Uuid::new_v4();
    assert_eq!(
        local_service(&temp, other_profile)
            .relationships(None, "orders", Direction::Both, 1, cursor)
            .await
            .unwrap_err()
            .code,
        AgentErrorCode::InvalidArgument
    );
    for (name, direction) in [
        ("customers", Direction::Both),
        ("orders", Direction::Outgoing),
    ] {
        assert_eq!(
            service
                .relationships(None, name, direction, 1, cursor)
                .await
                .unwrap_err()
                .code,
            AgentErrorCode::InvalidArgument
        );
    }
    for invalid in [0, 101] {
        assert_eq!(
            service
                .relationships(None, "orders", Direction::Both, invalid, None)
                .await
                .unwrap_err()
                .code,
            AgentErrorCode::InvalidArgument
        );
    }
    let db = DatabaseConnection::connect(&profile, None).await.unwrap();
    db.execute("CREATE TABLE changed(id INTEGER)")
        .await
        .unwrap();
    db.close().await;
    assert_eq!(
        service
            .relationships(None, "orders", Direction::Both, 1, cursor)
            .await
            .unwrap_err()
            .code,
        AgentErrorCode::InvalidArgument
    );
    let max_bytes = serde_json::to_vec(&first).unwrap().len() + 1;
    let bounded = local_service(&temp, profile.clone())
        .with_limits(500, max_bytes)
        .relationships(None, "orders", Direction::Both, 50, None)
        .await
        .unwrap();
    assert!(bounded.truncated);
    assert_eq!(bounded.relationships.len(), 1);
    assert!(serde_json::to_vec(&bounded).unwrap().len() <= max_bytes);
    assert_eq!(
        local_service(&temp, profile)
            .with_limits(500, 32)
            .relationships(None, "orders", Direction::Both, 50, None)
            .await
            .unwrap_err()
            .code,
        AgentErrorCode::ResultTooLarge
    );
}

#[tokio::test]
async fn sqlite_relationships_resolve_catalog_case_and_reject_missing_column_pairs() {
    let temp = TempDir::new().unwrap();
    let profile = sqlite_fixture(
        &temp,
        "CREATE TABLE Parent(ID INTEGER PRIMARY KEY AUTOINCREMENT);
         CREATE TABLE child(valid REFERENCES parent(id), invalid REFERENCES PARENT(missing),
                            hidden REFERENCES SQLITE_SEQUENCE(name));",
    )
    .await;
    let service = local_service(&temp, profile);
    let parent = service
        .describe_object(None, "Parent", false)
        .await
        .unwrap();
    let incoming = service
        .relationships(None, "Parent", Direction::Incoming, 50, None)
        .await
        .unwrap();
    let outgoing = service
        .relationships(None, "child", Direction::Outgoing, 50, None)
        .await
        .unwrap();
    assert_eq!(incoming.coverage.incoming, Some(Coverage::Partial));
    assert_eq!(outgoing.coverage.outgoing, Some(Coverage::Partial));
    assert_eq!(incoming.relationships, outgoing.relationships);
    assert_eq!(incoming.relationships.len(), 2);
    assert!(
        incoming
            .relationships
            .iter()
            .all(|edge| edge["to"] == parent.object["qualified_path"])
    );
    assert!(
        incoming
            .relationships
            .iter()
            .any(|edge| edge["column_pairs"].is_null())
    );
    assert!(
        incoming
            .relationships
            .iter()
            .any(|edge| edge["column_pairs"] == serde_json::json!([["valid", "ID"]]))
    );
}

#[tokio::test]
async fn reverse_scan_can_resume_after_empty_bounded_scan() {
    let temp = TempDir::new().unwrap();
    let mut sql = String::from(
        "CREATE TABLE parent(id INTEGER PRIMARY KEY); CREATE TABLE z(child REFERENCES parent(id));",
    );
    for i in 0..130 {
        sql.push_str(&format!("CREATE TABLE a_{i}(id INTEGER);"));
    }
    let service = local_service(&temp, sqlite_fixture(&temp, &sql).await);
    let first = service
        .relationships(None, "parent", Direction::Incoming, 50, None)
        .await
        .unwrap();
    assert!(first.truncated && first.relationships.is_empty());
    assert_eq!(first.coverage.incoming, Some(Coverage::Partial));
    let last = service
        .relationships(
            None,
            "parent",
            Direction::Incoming,
            50,
            first.next_cursor.as_deref(),
        )
        .await
        .unwrap();
    assert!(!last.truncated);
    assert_eq!(last.relationships.len(), 1);
    assert_eq!(
        last.relationships[0]["column_pairs"],
        serde_json::json!([["child", "id"]])
    );
}
