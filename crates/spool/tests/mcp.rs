use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::StatusCode;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Map, Value, json};
use spool::config::{Config, ResolvedToken, default_allowed_hosts};
use spool::http::{AppState, router};
use spool::store::Store;
use tempfile::TempDir;
use tokio::net::TcpListener;

struct TestServer {
    mcp_url: String,
    _dir: TempDir,
    _handle: tokio::task::JoinHandle<()>,
}

async fn spawn_server() -> TestServer {
    let dir = TempDir::new().unwrap();
    let config = Arc::new(Config {
        data_dir: dir.path().to_path_buf(),
        bind: "127.0.0.1:0".into(),
        allowed_hosts: default_allowed_hosts(),
        max_body_bytes: 16 * 1024 * 1024,
        tokens: vec![
            ResolvedToken {
                name: "admin".into(),
                secret: "tok-admin".into(),
                read: vec!["".into()],
                write: vec!["".into()],
            },
            ResolvedToken {
                name: "scoped".into(),
                secret: "tok-scoped".into(),
                read: vec!["proj/".into()],
                write: vec!["proj/drafts/".into()],
            },
        ],
    });
    let store = Store::open(dir.path()).unwrap();
    let app = router(AppState { store, config });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    TestServer {
        mcp_url: format!("http://{addr}/mcp"),
        _dir: dir,
        _handle: handle,
    }
}

fn call_params(name: &'static str, args: Value) -> CallToolRequestParams {
    let map: Map<String, Value> = match args {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    CallToolRequestParams::new(name).with_arguments(map)
}

fn first_text(res: &CallToolResult) -> String {
    res.content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .expect("expected text content block")
}

#[tokio::test]
async fn mcp_unauthenticated_returns_401() {
    let srv = spawn_server().await;

    let resp = reqwest::Client::new()
        .post(&srv.mcp_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().get("www-authenticate").is_none());

    // rmcp client without auth header also fails to connect.
    let cfg = StreamableHttpClientTransportConfig::with_uri(srv.mcp_url.as_str());
    let transport = StreamableHttpClientTransport::from_config(cfg);
    assert!(().serve(transport).await.is_err());
}

#[tokio::test]
async fn mcp_all_tools_conflicts_and_permissions() {
    let srv = spawn_server().await;

    // Connect as admin.
    let admin_cfg = StreamableHttpClientTransportConfig::with_uri(srv.mcp_url.as_str())
        .auth_header("tok-admin");
    let admin =
        ().serve(StreamableHttpClientTransport::from_config(admin_cfg))
            .await
            .expect("admin MCP client should connect");

    // List tools and verify all 6 are exposed.
    let tools = admin.list_all_tools().await.unwrap();
    let tool_names: BTreeSet<String> = tools.iter().map(|t| t.name.to_string()).collect();
    let expected: BTreeSet<String> = [
        "list",
        "read",
        "write",
        "create",
        "str_replace",
        "append_log",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(tool_names, expected);

    // 1. create
    let res = admin
        .call_tool(call_params(
            "create",
            json!({ "key": "proj/doc.md", "content": "one two one\n" }),
        ))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));
    let created: Value = serde_json::from_str(&first_text(&res)).unwrap();
    let etag1 = created["etag"].as_str().unwrap().to_owned();

    // Duplicate create -> tool-level conflict error containing current etag & content.
    let res = admin
        .call_tool(call_params(
            "create",
            json!({ "key": "proj/doc.md", "content": "other" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let err_json: Value = serde_json::from_str(&first_text(&res)).unwrap();
    assert_eq!(err_json["etag"], etag1);
    assert_eq!(err_json["content"], "one two one\n");

    // 2. read
    let res = admin
        .call_tool(call_params("read", json!({ "key": "proj/doc.md" })))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));
    let read_val: Value = serde_json::from_str(&first_text(&res)).unwrap();
    assert_eq!(read_val["key"], "proj/doc.md");
    assert_eq!(read_val["etag"], etag1);
    assert_eq!(read_val["content"], "one two one\n");

    // read missing -> tool error.
    let res = admin
        .call_tool(call_params("read", json!({ "key": "proj/missing.md" })))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));

    // 3. str_replace: 2 matches -> conflict error with count, etag, content.
    let res = admin
        .call_tool(call_params(
            "str_replace",
            json!({ "key": "proj/doc.md", "old": "one", "new": "ONE" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let err_json: Value = serde_json::from_str(&first_text(&res)).unwrap();
    assert_eq!(err_json["count"], 2);
    assert_eq!(err_json["etag"], etag1);
    assert_eq!(err_json["content"], "one two one\n");

    // str_replace: 1 match with correct if_match -> success.
    let res = admin
        .call_tool(call_params(
            "str_replace",
            json!({ "key": "proj/doc.md", "old": "two", "new": "TWO", "if_match": etag1 }),
        ))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));
    let rep_val: Value = serde_json::from_str(&first_text(&res)).unwrap();
    let etag2 = rep_val["etag"].as_str().unwrap().to_owned();
    assert_ne!(etag2, etag1);

    // 4. write: stale if_match -> conflict with current etag2 & content.
    let res = admin
        .call_tool(call_params(
            "write",
            json!({ "key": "proj/doc.md", "content": "v3", "if_match": etag1 }),
        ))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    let err_json: Value = serde_json::from_str(&first_text(&res)).unwrap();
    assert_eq!(err_json["etag"], etag2);
    assert_eq!(err_json["content"], "one TWO one\n");

    // write: bad frontmatter -> tool error.
    let res = admin
        .call_tool(call_params(
            "write",
            json!({ "key": "proj/bad.md", "content": "---\n- not-a-map\n---\n" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    assert!(first_text(&res).contains("frontmatter"));

    // write: matching if_match -> success.
    let res = admin
        .call_tool(call_params(
            "write",
            json!({ "key": "proj/doc.md", "content": "v3\n", "if_match": etag2 }),
        ))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));

    // Seed a secret key outside scoped token's read prefix.
    let res = admin
        .call_tool(call_params(
            "create",
            json!({ "key": "secret/private.md", "content": "classified" }),
        ))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));

    // 5. append_log
    let res = admin
        .call_tool(call_params(
            "append_log",
            json!({ "prefix": "proj/log", "content": "log entry" }),
        ))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));
    let log_val: Value = serde_json::from_str(&first_text(&res)).unwrap();
    let log_key = log_val["key"].as_str().unwrap();
    assert!(log_key.starts_with("proj/log/") && log_key.ends_with(".md"));

    // 6. Connect as scoped token and verify prefix read/write enforcement.
    let scoped_cfg = StreamableHttpClientTransportConfig::with_uri(srv.mcp_url.as_str())
        .auth_header("tok-scoped");
    let scoped =
        ().serve(StreamableHttpClientTransport::from_config(scoped_cfg))
            .await
            .expect("scoped MCP client should connect");

    // list filters out secret/private.md.
    let res = scoped
        .call_tool(call_params("list", json!({ "prefix": "" })))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));
    let list_val: Vec<Value> = serde_json::from_str(&first_text(&res)).unwrap();
    let keys: Vec<&str> = list_val
        .iter()
        .map(|v| v["key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"proj/doc.md"));
    assert!(!keys.contains(&"secret/private.md"));

    // read on secret/private.md denied.
    let res = scoped
        .call_tool(call_params("read", json!({ "key": "secret/private.md" })))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    assert!(first_text(&res).contains("permission denied"));

    // write outside proj/drafts/ denied.
    let res = scoped
        .call_tool(call_params(
            "write",
            json!({ "key": "proj/doc.md", "content": "hijack" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.is_error, Some(true));
    assert!(first_text(&res).contains("permission denied"));

    // create inside proj/drafts/ allowed.
    let res = scoped
        .call_tool(call_params(
            "create",
            json!({ "key": "proj/drafts/d1.md", "content": "ok" }),
        ))
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true));

    let _ = admin.cancel().await;
    let _ = scoped.cancel().await;
}
