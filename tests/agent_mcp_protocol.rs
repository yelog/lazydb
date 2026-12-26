use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

use serde_json::{Value, json};
use tempfile::TempDir;

fn empty_profile_file(temp: &TempDir) -> std::path::PathBuf {
    let path = temp.path().join("profiles.toml");
    std::fs::write(&path, "version = 6\nprofiles = []\n").unwrap();
    path
}

fn request(child: &mut std::process::Child, request: serde_json::Value) -> serde_json::Value {
    let stdin = child.stdin.as_mut().unwrap();
    writeln!(stdin, "{}", request).unwrap();
    stdin.flush().unwrap();

    let stdout = child.stdout.as_mut().unwrap();
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn initialize(child: &mut std::process::Child) {
    let initialized = request(
        child,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "lazydb-test-client", "version": "1"}
            }
        }),
    );
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(initialized["result"]["serverInfo"]["name"], "lazydb");
    assert_eq!(
        initialized["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        initialized["result"]["capabilities"]["tools"],
        serde_json::json!({})
    );

    writeln!(
        child.stdin.as_mut().unwrap(),
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        })
    )
    .unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();
}

#[test]
fn stdio_server_negotiates_and_lists_tools_without_database_io() {
    let temp = TempDir::new().unwrap();
    std::fs::create_dir(temp.path().join(".git")).unwrap();
    let profiles = empty_profile_file(&temp);
    let mut child = Command::new(env!("CARGO_BIN_EXE_lazydb"))
        .args([
            "--config",
            profiles.to_str().unwrap(),
            "mcp",
            "serve",
            "--project",
            temp.path().to_str().unwrap(),
            "--write-policy",
            "deny",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    initialize(&mut child);
    let listed = request(
        &mut child,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    let mut names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "describe_object",
            "execute_change",
            "execute_file",
            "get_context",
            "get_data_task",
            "get_relationships",
            "list_connections",
            "list_data_tasks",
            "mongo_describe_collection",
            "mongo_execute_change",
            "mongo_list_collections",
            "mongo_query",
            "plan_data_operation",
            "query",
            "search_schema",
        ]
    );

    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn stdio_server_queries_a_clickhouse_profile_end_to_end() {
    use std::{io::Read, net::TcpListener, thread};

    let fixture = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = fixture.local_addr().unwrap();
    let clickhouse = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = fixture.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 2048];
            loop {
                let count = stream.read(&mut chunk).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let header_end = header_end + 4;
                let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
                let content_length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if request.len() >= header_end + content_length {
                    break;
                }
            }
            let raw = String::from_utf8_lossy(&request);
            let header_end = raw.find("\r\n\r\n").unwrap() + 4;
            let sql = &raw[header_end..];
            let body = if sql.contains("SELECT version()") {
                "version()\tcurrentDatabase()\tcurrentUser()\nString\tString\tString\n25.8.1\tanalytics\tdefault\n"
            } else {
                "answer\nUInt64\n42\n"
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
    });

    let temp = TempDir::new().unwrap();
    std::fs::create_dir(temp.path().join(".git")).unwrap();
    let profiles = temp.path().join("profiles.toml");
    let project_root = temp.path().canonicalize().unwrap();
    let mut profile = lazydb::profile::import_connection_url(
        &format!("clickhouse://127.0.0.1:{}/analytics", address.port()),
        Some("ch-mcp"),
    )
    .unwrap()
    .profile;
    profile.access = lazydb::profile::ProfileAccess::Projects {
        roots: vec![project_root],
    };
    lazydb::persistence::profiles::ProfileStore::new(profiles.clone())
        .save(vec![profile])
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lazydb"))
        .args([
            "--config",
            profiles.to_str().unwrap(),
            "mcp",
            "serve",
            "--project",
            temp.path().to_str().unwrap(),
            "--write-policy",
            "deny",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let initialized = request(
        &mut child,
        serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"lazydb-clickhouse-test", "version":"1"}
            }
        }),
    );
    assert_eq!(initialized["result"]["serverInfo"]["name"], "lazydb");
    writeln!(
        child.stdin.as_mut().unwrap(),
        "{}",
        serde_json::json!({
            "jsonrpc":"2.0", "method":"notifications/initialized"
        })
    )
    .unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();
    let result = request(
        &mut child,
        serde_json::json!({
            "jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{
                "name":"query", "arguments":{"connection":"ch-mcp", "sql":"SELECT 42 AS answer"}
            }
        }),
    );
    let text = result["result"]["content"][0]["text"].as_str().unwrap();
    let value: serde_json::Value = if text.starts_with('{') {
        serde_json::from_str(text).unwrap()
    } else {
        panic!("unexpected MCP response: {result}")
    };
    assert_eq!(value["target"]["connection"]["kind"], "clickhouse");
    assert_eq!(
        value["outcome"]["result_sets"][0]["rows"][0][0]["Unsigned"],
        42
    );
    assert!(text.contains("ch-mcp"));
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    clickhouse.join().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn unsupported_profile_version_is_reported_before_mcp_handshake() {
    let temp = TempDir::new().unwrap();
    std::fs::create_dir(temp.path().join(".git")).unwrap();
    let profiles = temp.path().join("profiles.toml");
    std::fs::write(&profiles, "version = 1\nprofiles = []\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_lazydb"))
        .args([
            "--config",
            profiles.to_str().unwrap(),
            "mcp",
            "serve",
            "--project",
            temp.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("profile file version 1 is not supported"),
        "stderr: {stderr}"
    );
}

#[tokio::test]
async fn sqlite_description_matches_cli_and_honors_catalog_scope() {
    use lazydb::{
        db::DatabaseConnection,
        persistence::profiles::ProfileStore,
        profile::{CatalogScope, ProfileAccess, import_connection_url},
    };

    let temp = TempDir::new().unwrap();
    let root = temp.path();
    std::fs::create_dir(root.join(".git")).unwrap();
    let config = root.join("profiles.toml");
    let profile = |name: &str| {
        let db = root.join(format!("{name}.db"));
        import_connection_url(&format!("sqlite://{}", db.display()), Some(name))
            .unwrap()
            .profile
    };
    let first = profile("first");
    let second = profile("second");
    let db = DatabaseConnection::connect(&second, None).await.unwrap();
    db.execute(
        "CREATE TABLE teams(id INTEGER PRIMARY KEY);
         CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, team_id INTEGER REFERENCES teams(id));
         CREATE INDEX by_team ON users(team_id);
         CREATE VIEW users_archive AS SELECT id FROM users;",
    ).await.unwrap();
    db.close().await;
    let mut hidden = profile("hidden");
    hidden.access = ProfileAccess::Projects {
        roots: vec![root.join("other")],
    };
    let mut limited = second.clone();
    limited.name = "limited".into();
    limited.id = uuid::Uuid::new_v4();
    limited.catalog_scope = CatalogScope::for_profile(
        limited.kind,
        limited.database.as_ref().unwrap(),
        Some("outside"),
    );
    let id = second.id.to_string();
    ProfileStore::new(config.clone())
        .save(vec![first, second, limited, hidden])
        .unwrap();

    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lazydb"));
        cmd.current_dir(root)
            .env("LAZYDB_CONFIG_HOME", root)
            .arg("--config")
            .arg(&config);
        cmd
    };
    let describe = |name: &str, selector: &str| {
        command()
            .args(["agent", "describe", name, "--connection", selector, "--ddl"])
            .output()
            .unwrap()
    };
    for (name, selector) in [
        ("user", "second"),
        ("main.users", "limited"),
        ("other.users", "second"),
        ("users", "hidden"),
    ] {
        let failure = describe(name, selector);
        assert!(!failure.status.success(), "{name} on {selector}");
        assert!(failure.stdout.is_empty());
    }
    let output = describe("main.users", &id);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let description: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(description["target"]["connection"]["id"], id);
    assert_eq!(description["target"]["schema"], "main");
    assert_eq!(description["object"]["kind"], "table");
    assert_eq!(description["metadata_status"]["foreign_keys"], "complete");
    assert_eq!(description["ddl_provenance"], "adapter_generated");
    assert_eq!(description["columns"][1]["native_type"], "TEXT");
    assert_eq!(description["columns"][1]["nullable"], false);
    assert!(description["object"].get("comment").is_none());
    assert!(description["columns"][1].get("comment").is_none());
    assert_eq!(
        description["columns"][1].get("default_expression"),
        Some(&Value::Null)
    );
    assert_eq!(description["truncated"], false);
    assert!(
        description["ddl"]
            .as_str()
            .unwrap()
            .contains("CREATE TABLE users")
    );
    assert!(
        description["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["name"] == "by_team" && i["columns"] == json!(["team_id"]))
    );
    let keys = description["constraints"].as_array().unwrap();
    assert!(
        keys.iter()
            .any(|k| k["kind"] == "primary_key" && k["columns"] == json!(["id"]))
    );
    assert!(
        keys.iter()
            .any(|k| k["kind"] == "unique_constraint" && k["columns"] == json!(["email"]))
    );
    assert!(keys.iter().any(|k| k["kind"] == "foreign_key"
        && k["referenced_relation"]["object"] == "teams"
        && k["referenced_columns"] == json!(["id"])));

    let links = command()
        .args([
            "agent",
            "relationships",
            "teams",
            "--connection",
            &id,
            "--direction",
            "incoming",
        ])
        .output()
        .unwrap();
    assert!(
        links.status.success(),
        "{}",
        String::from_utf8_lossy(&links.stderr)
    );
    let links: Value = serde_json::from_slice(&links.stdout).unwrap();
    assert_eq!(
        links["relationships"][0]["column_pairs"],
        json!([["team_id", "id"]])
    );
    assert_eq!(links["coverage"], json!({"incoming":"complete"}));

    let mut child = command()
        .args(["mcp", "serve", "--connection", "second"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    initialize(&mut child);
    {
        let mut call = tool_caller(&mut child);
        let request = json!({"name":"teams","direction":"incoming"});
        assert_eq!(call("get_relationships", request.clone()).unwrap(), links);
        for selector in ["first", "hidden", "limited"] {
            assert!(
                call(
                    "get_relationships",
                    json!({"connection":selector, "name":"teams"})
                )
                .is_none()
            );
        }
        assert_eq!(call("get_relationships", request).unwrap(), links);
        let outgoing = call("get_relationships", json!({"name":"users"})).unwrap();
        assert_eq!(outgoing["direction"], "both");
        assert_eq!(outgoing["relationships"], links["relationships"]);
        assert!(call("get_relationships", json!({"name":"users","limit":101})).is_none());
        assert_eq!(
            call(
                "describe_object",
                json!({"connection":"second", "name":"users","include_ddl":true})
            )
            .unwrap(),
            description
        );
        let view = call(
            "describe_object",
            json!({"connection":"second","name":"users_archive"}),
        )
        .unwrap();
        assert_eq!(view["object"]["kind"], "view");
        assert!(view.get("ddl").is_none());
        for invalid in ["user", r#"main."users" extra"#, r#""users"; SELECT 1"#] {
            assert!(
                call(
                    "describe_object",
                    json!({"connection":"second","name":invalid})
                )
                .is_none()
            );
        }
    }
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

fn tool_caller(child: &mut std::process::Child) -> impl FnMut(&str, Value) -> Option<Value> + '_ {
    let mut sequence = 1;
    move |name: &str, arguments: Value| {
        sequence += 1;
        let response = request(
            child,
            json!({"jsonrpc":"2.0", "id":sequence, "method":"tools/call",
            "params":{"name":name,"arguments":arguments}}),
        );
        let result = &response["result"];
        if result["isError"] == true {
            return None;
        }
        Some(serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap())
    }
}

#[tokio::test]
async fn mcp_catalog_rechecks_scope_and_project_access_on_each_page() {
    use lazydb::{
        db::DatabaseConnection,
        persistence::profiles::ProfileStore,
        profile::{CatalogScope, ProfileAccess, import_connection_url},
    };
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let config = root.join("profiles.toml");
    let store = ProfileStore::new(config.clone());
    let mut profile = import_connection_url(
        &format!("sqlite://{}", root.join("catalog.db").display()),
        Some("catalog"),
    )
    .unwrap()
    .profile;
    let db = DatabaseConnection::connect(&profile, None).await.unwrap();
    db.execute(
        "CREATE TABLE users(id INTEGER PRIMARY KEY);
         CREATE TABLE links(a REFERENCES users(id), b REFERENCES users(id));",
    )
    .await
    .unwrap();
    db.close().await;
    store.save(vec![profile.clone()]).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lazydb"))
        .current_dir(root)
        .env("LAZYDB_CONFIG_HOME", root)
        .arg("--config")
        .arg(&config)
        .args(["mcp", "serve", "--connection", "catalog"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    initialize(&mut child);
    {
        let mut call = tool_caller(&mut child);
        let first = call("get_relationships", json!({"name":"users","limit":1})).unwrap();
        let next =
            json!({"name":"users","limit":1,"cursor":first["next_cursor"].as_str().unwrap()});
        assert!(call("get_relationships", next.clone()).is_some());

        let mut narrowed = profile.clone();
        narrowed.catalog_scope = CatalogScope::for_profile(
            profile.kind,
            profile.database.as_deref().unwrap(),
            Some("outside"),
        );
        store.save(vec![narrowed]).unwrap();
        assert!(call("get_relationships", next.clone()).is_none());
        assert!(call("describe_object", json!({"name":"users"})).is_none());
        assert!(call("search_schema", json!({"query":"users"})).is_none());

        profile.access = ProfileAccess::Projects {
            roots: vec![root.join("other")],
        };
        store.save(vec![profile]).unwrap();
        assert!(call("get_relationships", next).is_none());
        assert!(
            call(
                "get_relationships",
                json!({"name":"users","connection":"catalog"})
            )
            .is_none()
        );
    }
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn mcp_default_connection_is_visible_and_explicit_overrides_are_request_local() {
    use lazydb::{
        persistence::profiles::ProfileStore,
        profile::{ProfileAccess, import_connection_url},
    };
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    std::fs::create_dir(root.join(".git")).unwrap();
    let config = root.join("profiles.toml");
    let profile = |name: &str| {
        import_connection_url(":memory:", Some(name))
            .unwrap()
            .profile
    };
    let second = profile("second");
    let id = second.id.to_string();
    let mut hidden = profile("hidden");
    hidden.access = ProfileAccess::Projects {
        roots: vec![root.join("other")],
    };
    ProfileStore::new(config.clone())
        .save(vec![profile("first"), second, hidden])
        .unwrap();
    let command = |selector: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lazydb"));
        cmd.current_dir(root)
            .env("LAZYDB_CONFIG_HOME", root)
            .arg("--config")
            .arg(&config)
            .args(["mcp", "serve", "--connection", selector]);
        cmd
    };
    let rejected = command("hidden").output().unwrap();
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    for selector in ["second", &id] {
        let mut child = command(selector)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        initialize(&mut child);
        {
            let mut call = tool_caller(&mut child);
            let context = call("get_context", json!({})).unwrap();
            assert_eq!(context["selected_connection"], id);
            assert_eq!(context["selection_source"], "server_default");
            let by_name = call("get_context", json!({"connection":"second"})).unwrap();
            assert_eq!(by_name["selection_source"], "explicit");
            assert_eq!(context["connections"].as_array().unwrap().len(), 2);
            assert!(call("get_context", json!({"connection":"hidden"})).is_none());
            let explicit = call("query", json!({"connection":"first","sql":"SELECT 1"})).unwrap();
            assert_eq!(explicit["target"]["connection"]["name"], "first");
            assert_eq!(
                call("query", json!({"sql":"SELECT 1"})).unwrap()["target"]["connection"]["id"],
                id
            );
            assert!(call("execute_change", json!({"sql":"DELETE FROM users"})).is_none());
        }
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
}
