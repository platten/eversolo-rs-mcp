//! HTTP transport tests: launch the server binary with `--http` and speak
//! Streamable HTTP (JSON-RPC over SSE) with reqwest.
//!
//! Covers the Task 4 acceptance surface: bearer credentials on every
//! request, strict Host/Origin allowlists, bounded request bodies, and tool
//! behavior parity with the stdio transport.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_eversolo-rs-mcp");
const TOKEN: &str = "http-test-token-0123456789";

// --- harness --------------------------------------------------------------------

static CONFIG_SEQ: AtomicU32 = AtomicU32::new(0);

fn write_config(contents: &Value) -> std::path::PathBuf {
    let seq = CONFIG_SEQ.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "eversolo-http-test-{}-{seq}.json",
        std::process::id()
    ));
    std::fs::write(&path, contents.to_string()).unwrap();
    path
}

fn example_config() -> Value {
    json!({"devices": [
        {"name": "t10", "host": "192.168.1.64"},
        {"name": "play", "host": "192.168.1.65"}
    ]})
}

struct Server {
    child: Child,
    url: String,
}

impl Server {
    fn start(config: &Value) -> Server {
        Server::start_with_token(config, Some(TOKEN))
    }

    fn start_with_token(config: &Value, token: Option<&str>) -> Server {
        let mut command = Command::new(BIN);
        command
            .arg(write_config(config))
            .arg("--http")
            .env("EVERSOLO_HTTP_PORT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(token) = token {
            command.env("EVERSOLO_HTTP_TOKEN", token);
        }
        let mut child = command.spawn().expect("spawn server binary");
        let mut stderr = BufReader::new(child.stderr.take().expect("stderr pipe"));
        let mut line = String::new();
        stderr.read_line(&mut line).expect("listening line");
        let url = line
            .trim()
            .strip_prefix("listening on ")
            .unwrap_or_else(|| panic!("unexpected startup line: {line}"))
            .to_string();
        Server { child, url }
    }
}

impl Server {
    /// The port the server actually bound (tests pin origins/hosts to it).
    fn port(&self) -> u16 {
        self.url
            .rsplit("://")
            .next()
            .and_then(|authority| authority.split(':').nth(1))
            .and_then(|port| port.split('/').next())
            .and_then(|port| port.parse().ok())
            .expect("port in listening url")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn startup_failure(config: &Value, token: Option<&str>, port: &str) -> String {
    let mut command = Command::new(BIN);
    command
        .arg(write_config(config))
        .arg("--http")
        .env("EVERSOLO_HTTP_PORT", port)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(token) = token {
        command.env("EVERSOLO_HTTP_TOKEN", token);
    }
    let output = command.spawn().expect("spawn").wait_with_output().unwrap();
    assert!(
        !output.status.success(),
        "expected failure, got {:?}",
        output.status
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

// --- HTTP helpers ------------------------------------------------------------------

struct Post<'a> {
    client: reqwest::Client,
    url: &'a str,
    token: Option<&'a str>,
    origin: Option<&'a str>,
    host: Option<&'a str>,
    session: Option<&'a str>,
}

impl<'a> Post<'a> {
    fn to(url: &'a str) -> Post<'a> {
        Post {
            client: reqwest::Client::new(),
            url,
            token: None,
            origin: None,
            host: None,
            session: None,
        }
    }

    fn token(mut self, token: &'a str) -> Self {
        self.token = Some(token);
        self
    }

    fn origin(mut self, origin: &'a str) -> Self {
        self.origin = Some(origin);
        self
    }

    fn host(mut self, host: &'a str) -> Self {
        self.host = Some(host);
        self
    }

    fn session(mut self, session: &'a str) -> Self {
        self.session = Some(session);
        self
    }

    async fn send(self, body: &str) -> Result<reqwest::Response, reqwest::Error> {
        let mut request = self
            .client
            .post(self.url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(token) = self.token {
            request = request.bearer_auth(token);
        }
        if let Some(origin) = self.origin {
            request = request.header("origin", origin);
        }
        if let Some(host) = self.host {
            request = request.header("host", host);
        }
        if let Some(session) = self.session {
            request = request.header("mcp-session-id", session);
        }
        request.send().await
    }
}

/// Collect the JSON payloads of every `data:` line of an SSE response.
fn sse_data(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str(data.trim()).ok())
        .collect()
}

fn event(events: &[Value], id: i64) -> &Value {
    events
        .iter()
        .find(|event| event["id"] == json!(id))
        .unwrap_or_else(|| panic!("no SSE event with id {id}: {events:?}"))
}

fn initialize_body() -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "http-test", "version": "0.0.1"}
        }
    }))
    .unwrap()
}

// --- tests --------------------------------------------------------------------------

#[tokio::test]
async fn authenticated_tools_match_stdio_behavior() {
    let server = Server::start(&example_config());

    // Handshake: initialize, then the initialized notification.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .expect("session id header")
        .to_string();
    let body = response.text().await.unwrap();
    let events = sse_data(&body);
    let initialize = event(&events, 1);
    assert_eq!(
        initialize["result"]["serverInfo"]["name"],
        "eversolo-rs-mcp"
    );
    assert_eq!(
        initialize["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    let response = Post::to(&server.url)
        .token(TOKEN)
        .session(&session)
        .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await
        .unwrap();
    assert_eq!(response.status(), 202, "notification must be accepted");

    // tools/list: the same registry stdio serves.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .session(&session)
        .send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#)
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let events = sse_data(&response.text().await.unwrap());
    let tools = event(&events, 2)["result"]["tools"]
        .as_array()
        .expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"eversolo_list_devices"));
    assert!(names.contains(&"eversolo_status"));
    assert!(names.contains(&"eversolo_get"));

    // tools/call parity with the stdio expectations: same payload shape.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .session(&session)
        .send(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"eversolo_list_devices","arguments":{}}}"#,
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let events = sse_data(&response.text().await.unwrap());
    let result = &event(&events, 3)["result"];
    assert_ne!(result["isError"], json!(true));
    let text = result["content"][0]["text"].as_str().expect("text content");
    let payload: Value = serde_json::from_str(text).expect("tool payload JSON");
    let devices = payload["devices"].as_array().expect("devices array");
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0]["name"], "t10");
    assert_eq!(devices[0]["host"], "192.168.1.64");
    assert_eq!(devices[1]["name"], "play");

    // Structured errors travel the same path as over stdio.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .session(&session)
        .send(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"eversolo_get","arguments":{"device":"kitchen","query":"model"}}}"#,
        )
        .await
        .unwrap();
    let events = sse_data(&response.text().await.unwrap());
    let result = &event(&events, 4)["result"];
    assert_eq!(result["isError"], json!(true));
    let text = result["content"][0]["text"].as_str().expect("text content");
    let payload: Value = serde_json::from_str(text).expect("tool payload JSON");
    assert_eq!(payload["category"], "unknown_device");
}

#[tokio::test]
async fn missing_and_wrong_credentials_are_rejected() {
    let server = Server::start(&example_config());

    let response = Post::to(&server.url)
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        response
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer")
    );

    let response = Post::to(&server.url)
        .token("wrong-token-0123456789abcdef")
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn origin_must_match_the_bound_host_and_port() {
    let server = Server::start(&example_config());

    // A foreign Origin is forbidden even with valid credentials.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .origin("http://evil.example")
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // Regression: a loopback origin on a *foreign port* is denied too —
    // the allowlist pins the exact bound port, no loopback wildcard.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .origin("http://localhost:5173")
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // An origin on the actual bound host and port passes.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .origin(&format!("http://localhost:{}", server.port()))
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn host_must_match_the_bound_authority() {
    let server = Server::start(&example_config());

    // A foreign Host is forbidden.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .host("evil.example")
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // Regression: the bound host on a foreign port is denied as well.
    let response = Post::to(&server.url)
        .token(TOKEN)
        .host(&format!("127.0.0.1:{}", server.port() + 1))
        .send(&initialize_body())
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
}

#[tokio::test]
async fn oversized_bodies_are_rejected() {
    let server = Server::start(&example_config());

    let oversized = format!(r#"{{"padding":"{}"}}"#, "x".repeat(2 * 1024 * 1024));
    let response = Post::to(&server.url)
        .token(TOKEN)
        .send(&oversized)
        .await
        .unwrap();
    assert_eq!(response.status(), 413);
    // The server drains the excess before answering, so the client always
    // gets to read the rejection — never a reset mid-write.
    let body = response.text().await.unwrap();
    assert!(
        body.contains("1048576"),
        "rejection names the bound: {body}"
    );
}

#[test]
fn http_startup_requires_a_strong_local_token() {
    let stderr = startup_failure(&example_config(), None, "0");
    assert!(stderr.contains("EVERSOLO_HTTP_TOKEN"), "stderr: {stderr}");

    let stderr = startup_failure(&example_config(), Some("short"), "0");
    assert!(stderr.contains("16"), "stderr: {stderr}");

    let stderr = startup_failure(&example_config(), Some(TOKEN), "not-a-port");
    assert!(stderr.contains("EVERSOLO_HTTP_PORT"), "stderr: {stderr}");
}
