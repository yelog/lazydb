use std::{fs, process::Stdio, time::Duration};

use reqwest::{Client, Method, RequestBuilder, StatusCode, Url};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStderr, Command},
    time::timeout,
};

const TOKEN: &str = "test-only-mcp-bearer-token-123456789";
const PASSWORD: &str = "test-only-database-password";
const VERSION: &str = "2025-06-18";
const TIMEOUT: Duration = Duration::from_secs(10);

fn command(root: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lazydb"));
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("LAZYDB_") || name.starts_with("PG") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(root)
        .args(["mcp", "serve", "--transport", "http"])
        .args(["--listen", "127.0.0.1:0", "--project"])
        .arg(root.path())
        .env("LAZYDB_CONFIG_HOME", root.path())
        .env(
            "LAZYDB_DB_URL",
            "postgresql://reader@db.invalid:5432/orders",
        )
        .env("LAZYDB_DB_NAME", "orders")
        .env("LAZYDB_DB_PASSWORD", PASSWORD)
        .env("LAZYDB_MCP_TOKEN", TOKEN)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

fn check_secrets(text: &str) {
    assert!(!text.contains(TOKEN));
    assert!(!text.contains(PASSWORD));
}

async fn send(request: RequestBuilder, expected: StatusCode) -> String {
    let response = request.send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    check_secrets(&body);
    assert_eq!(status, expected, "{body}");
    body
}

struct Server {
    child: Child,
    stderr: BufReader<ChildStderr>,
    client: Client,
    url: Url,
    id: u64,
}

impl Server {
    async fn start(mut cmd: Command) -> Self {
        let mut child = cmd.spawn().unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        timeout(TIMEOUT, stderr.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        check_secrets(&line);
        let url = Url::parse(
            line.trim()
                .strip_prefix("LazyDB MCP listening on ")
                .expect(&line),
        )
        .unwrap();
        assert_eq!(url.path(), "/mcp");
        let client = Client::builder()
            .no_proxy()
            .timeout(TIMEOUT)
            .build()
            .unwrap();
        Self {
            child,
            stderr,
            client,
            url,
            id: 0,
        }
    }

    fn post(&self, body: Value) -> RequestBuilder {
        self.post_version(body, VERSION)
    }

    fn post_version(&self, body: Value, version: &str) -> RequestBuilder {
        self.client
            .post(self.url.clone())
            .bearer_auth(TOKEN)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", version)
            .body(body.to_string())
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let request =
            self.post(json!({"jsonrpc":"2.0", "id":self.id, "method":method, "params":params}));
        let body = send(request, StatusCode::OK).await;
        let response: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["id"], self.id);
        response
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.rpc("tools/call", json!({"name":name,"arguments":arguments}))
            .await
    }

    async fn stop(mut self) {
        self.child.start_kill().unwrap();
        let output = self.child.wait_with_output().await.unwrap();
        check_secrets(&String::from_utf8_lossy(&output.stdout));
        let mut diagnostics = String::new();
        self.stderr.read_to_string(&mut diagnostics).await.unwrap();
        check_secrets(&diagnostics);
    }
}

#[tokio::test]
async fn stateless_clients_can_discover_the_server_without_initialize() {
    let root = TempDir::new().unwrap();
    let server = Server::start(command(&root)).await;
    let version = "2026-07-28";
    let discover = json!({
        "jsonrpc": "2.0", "id": 1, "method": "server/discover",
        "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }}
    });
    let request = server
        .post_version(discover, version)
        .header("Mcp-Method", "server/discover");
    let body = send(request, StatusCode::OK).await;
    let response: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(response["result"]["capabilities"]["tools"], json!({}));
    server.stop().await;
}

#[tokio::test]
async fn only_health_is_public_and_mcp_checks_auth_and_origin_before_dispatch() {
    let root = TempDir::new().unwrap();
    let mut cmd = command(&root);
    cmd.env("LAZYDB_MCP_ALLOWED_HOSTS", "mcp.example.com")
        .env("LAZYDB_MCP_ALLOWED_ORIGINS", "https://app.example.com");
    let server = Server::start(cmd).await;
    let health = server.url.join("/healthz").unwrap();
    send(server.client.get(health), StatusCode::OK).await;
    for method in [Method::GET, Method::POST, Method::DELETE] {
        let request = || server.client.request(method.clone(), server.url.clone());
        send(request(), StatusCode::UNAUTHORIZED).await;
        send(
            request().bearer_auth("wrong-token"),
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }
    let list = || server.post(json!({"jsonrpc":"2.0", "id":1, "method":"tools/list", "params":{}}));
    send(list(), StatusCode::FORBIDDEN).await;
    let proxy = || list().header("Host", "mcp.example.com");
    for origin in ["https://untrusted.invalid", "https://app.example.com:8443"] {
        send(proxy().header("Origin", origin), StatusCode::FORBIDDEN).await;
    }
    send(
        proxy().header("Origin", "https://app.example.com"),
        StatusCode::OK,
    )
    .await;
    server.stop().await;
}

#[tokio::test]
async fn http_uses_only_the_read_only_environment_profile_and_rejects_hidden_tools() {
    let root = TempDir::new().unwrap();
    let profiles = root.path().join("connections.toml");
    let ambient = lazydb::profile::import_connection_url(":memory:", Some("ambient")).unwrap();
    lazydb::persistence::profiles::ProfileStore::new(profiles.clone())
        .save(vec![ambient.profile])
        .unwrap();
    let original = fs::read(&profiles).unwrap();
    let mut cmd = command(&root);
    for (key, value) in [
        ("LAZYDB_MCP_TOKEN", TOKEN),
        ("LAZYDB_DB_PASSWORD", PASSWORD),
    ] {
        let path = root.path().join(key);
        fs::write(&path, format!("{value}\n")).unwrap();
        cmd.env_remove(key).env(format!("{key}_FILE"), path);
    }
    let mut server = Server::start(cmd).await;
    let init = server
        .rpc(
            "initialize",
            json!({
                "protocolVersion": VERSION, "capabilities": {},
                "clientInfo": {"name": "lazydb-http-test", "version": "1"}
            }),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], VERSION);
    assert_eq!(init["result"]["serverInfo"]["name"], "lazydb");
    send(
        server.post(json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
        StatusCode::ACCEPTED,
    )
    .await;

    let listed = server.rpc("tools/list", json!({})).await;
    let mut names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "describe_object",
            "get_context",
            "get_relationships",
            "list_connections",
            "query",
            "search_schema"
        ]
    );

    let result = server.call("get_context", json!({})).await;
    let context: Value =
        serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(context["server_write_policy"], "deny");
    assert_eq!(context["write_capability"]["allowed"], false);
    assert_eq!(context["connections"].as_array().unwrap().len(), 1);
    let profile = &context["connections"][0];
    assert_eq!(profile["name"], "orders");
    assert_eq!(profile["host"], "db.invalid");
    assert_eq!(profile["user"], "reader");
    assert_eq!(profile["database"], "orders");
    assert_eq!(profile["read_only"], true);
    assert_eq!(profile["environment"], "production");
    let hidden = server
        .call("get_context", json!({"connection":"ambient"}))
        .await;
    assert_eq!(hidden["result"]["isError"], true);

    let change = json!({"sql":"DELETE FROM orders"});
    for (name, args) in [
        ("execute_change", change.clone()),
        ("execute_file", json!({"path":"unavailable.sql"})),
        ("plan_data_operation", json!({})),
    ] {
        let denied = server.call(name, args).await;
        assert_eq!(denied["error"]["message"], "tool not found", "{name}");
    }
    let denied = server.call("query", change).await;
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("query rejected")
    );
    server.stop().await;
    assert_eq!(fs::read(profiles).unwrap(), original);
    assert!(!root.path().join("credential.key").exists());
}

async fn assert_rejected(cmd: &mut Command) {
    let output = timeout(TIMEOUT, cmd.output()).await.unwrap().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    check_secrets(&error);
    assert!(!error.is_empty() && !error.contains("listening on"));
}

#[tokio::test]
async fn invalid_http_configuration_fails_before_listening_without_printing_secrets() {
    let root = TempDir::new().unwrap();
    for key in ["LAZYDB_MCP_TOKEN", "LAZYDB_DB_URL", "LAZYDB_DB_PASSWORD"] {
        assert_rejected(command(&root).env_remove(key)).await;
    }
    let embedded = format!("postgresql://reader:{PASSWORD}@db.invalid/orders");
    assert_rejected(command(&root).env("LAZYDB_DB_URL", embedded)).await;
    let path = root.path().join("password");
    fs::write(&path, PASSWORD).unwrap();
    assert_rejected(command(&root).env("LAZYDB_DB_PASSWORD_FILE", path)).await;
    assert_rejected(command(&root).env("LAZYDB_MCP_ALLOWED_HOSTS", "")).await;
    assert_rejected(command(&root).args(["--write-policy", "all"])).await;
    assert_rejected(command(&root).args(["--backup-dir", "."])).await;
    assert_rejected(command(&root).args(["--connection", "ambient"])).await;
    assert_rejected(command(&root).args(["--config", "connections.toml"])).await;
}
