use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use spool::config::{Config, ResolvedToken, default_allowed_hosts};
use spool::http::{AppState, router};
use spool::store::Store;
use tempfile::TempDir;
use tokio::net::TcpListener;

struct TestServer {
    base_url: String,
    client: Client,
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
        base_url: format!("http://{addr}"),
        client: Client::new(),
        _dir: dir,
        _handle: handle,
    }
}

#[tokio::test]
async fn healthz_unauthenticated_and_auth_401_403_by_prefix() {
    let srv = spawn_server().await;

    // /healthz requires no auth.
    let resp = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Missing token -> 401 without WWW-Authenticate header.
    let resp = srv
        .client
        .get(format!("{}/o", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().get("www-authenticate").is_none());

    // Wrong token -> 401.
    let resp = srv
        .client
        .get(format!("{}/o", srv.base_url))
        .bearer_auth("wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Scoped token can write under proj/drafts/ but not proj/ or other/.
    let resp = srv
        .client
        .put(format!("{}/o/proj/drafts/r1.md", srv.base_url))
        .bearer_auth("tok-scoped")
        .body("draft 1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = srv
        .client
        .put(format!("{}/o/proj/status.md", srv.base_url))
        .bearer_auth("tok-scoped")
        .body("forbidden")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Admin writes under secret/ and proj/status.md.
    srv.client
        .put(format!("{}/o/secret/keys.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("top secret")
        .send()
        .await
        .unwrap();
    srv.client
        .put(format!("{}/o/proj/status.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("ok")
        .send()
        .await
        .unwrap();

    // Scoped token cannot GET secret/keys.md (403) and list filters to proj/ only.
    let resp = srv
        .client
        .get(format!("{}/o/secret/keys.md", srv.base_url))
        .bearer_auth("tok-scoped")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let list: Vec<Value> = srv
        .client
        .get(format!("{}/o?prefix=", srv.base_url))
        .bearer_auth("tok-scoped")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let keys: Vec<&str> = list.iter().map(|v| v["key"].as_str().unwrap()).collect();
    assert_eq!(keys, vec!["proj/drafts/r1.md", "proj/status.md"]);

    // Scoped token cannot subscribe to /events with unreadable prefix.
    let resp = srv
        .client
        .get(format!("{}/events?prefix=&wait=0", srv.base_url))
        .bearer_auth("tok-scoped")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn conditional_put_get_head_304_412_delete_and_restore() {
    let srv = spawn_server().await;

    // Create-if-absent -> 201 + quoted ETag.
    let resp = srv
        .client
        .put(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .header("If-None-Match", "*")
        .body("version 1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let etag1 = resp
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(etag1.starts_with('"') && etag1.ends_with('"'));

    // Second create-if-absent -> 412 with current ETag and body.
    let resp = srv
        .client
        .put(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .header("If-None-Match", "*")
        .body("version 2")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(resp.headers().get("etag").unwrap().to_str().unwrap(), etag1);
    assert_eq!(resp.text().await.unwrap(), "version 1");

    // GET with matching If-None-Match -> 304.
    let resp = srv
        .client
        .get(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .header("If-None-Match", &etag1)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(resp.headers().get("etag").unwrap().to_str().unwrap(), etag1);

    // HEAD returns 200 with ETag and empty body.
    let resp = srv
        .client
        .head(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("etag").unwrap().to_str().unwrap(), etag1);
    assert!(resp.bytes().await.unwrap().is_empty());

    // Weak tag in If-Match never matches (strong comparison) -> 412.
    let resp = srv
        .client
        .put(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .header("If-Match", format!("W/{etag1}"))
        .body("version 2")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

    // Strong If-Match list with matching ETag -> 200.
    let resp = srv
        .client
        .put(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .header("If-Match", format!("\"dead,beef\", {etag1}"))
        .body("version 2")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let etag2 = resp
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(etag1, etag2);

    // Delete with stale If-Match -> 412.
    let resp = srv
        .client
        .delete(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .header("If-Match", &etag1)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

    // Delete with current If-Match -> 204, then GET -> 404.
    let resp = srv
        .client
        .delete(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .header("If-Match", &etag2)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = srv
        .client
        .get(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // History has 3 entries; restore back to etag1.
    let hist: Vec<Value> = srv
        .client
        .get(format!("{}/history/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hist.len(), 3);

    let resp = srv
        .client
        .post(format!("{}/o/docs/a.md?op=restore", srv.base_url))
        .bearer_auth("tok-admin")
        .json(&json!({ "etag": etag1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = srv
        .client
        .get(format!("{}/o/docs/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "version 1");
}

#[tokio::test]
async fn str_replace_409_412_200_and_frontmatter_422() {
    let srv = spawn_server().await;

    // Bad frontmatter -> 422.
    let resp = srv
        .client
        .put(format!("{}/o/bad.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("---\n- not-a-map\n---\nbody\n")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Seed valid document.
    let resp = srv
        .client
        .put(format!("{}/o/doc.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("one two one\n")
        .send()
        .await
        .unwrap();
    let etag1 = resp
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    // 2 matches -> 409 Conflict with {count, etag, content}.
    let resp = srv
        .client
        .post(format!("{}/o/doc.md?op=str_replace", srv.base_url))
        .bearer_auth("tok-admin")
        .json(&json!({ "old": "one", "new": "ONE" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["count"], 2);
    assert_eq!(body["content"], "one two one\n");

    // 1 match with wrong if_match -> 412.
    let resp = srv
        .client
        .post(format!("{}/o/doc.md?op=str_replace", srv.base_url))
        .bearer_auth("tok-admin")
        .json(&json!({
            "old": "two",
            "new": "TWO",
            "if_match": "0000000000000000000000000000000000000000000000000000000000000000"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);

    // 1 match with right if_match -> 200.
    let resp = srv
        .client
        .post(format!("{}/o/doc.md?op=str_replace", srv.base_url))
        .bearer_auth("tok-admin")
        .json(&json!({ "old": "two", "new": "TWO", "if_match": etag1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ok_json: Value = resp.json().await.unwrap();
    assert!(ok_json["etag"].as_str().unwrap().len() == 64);

    // Append log -> 201 {key, etag}.
    let resp = srv
        .client
        .post(format!("{}/log/proj/drafts", srv.base_url))
        .bearer_auth("tok-scoped")
        .body("log line")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let log_json: Value = resp.json().await.unwrap();
    let log_key = log_json["key"].as_str().unwrap();
    assert!(log_key.starts_with("proj/drafts/") && log_key.ends_with(".md"));
}

#[tokio::test]
async fn events_long_poll_and_sse_replay_plus_live_push() {
    let srv = spawn_server().await;

    // Emit event 1 before subscribing.
    srv.client
        .put(format!("{}/o/proj/drafts/e1.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("e1")
        .send()
        .await
        .unwrap();

    // Long-poll since=0 returns immediately with event 1.
    let lp: Value = srv
        .client
        .get(format!(
            "{}/events?prefix=proj/&since=0&wait=5",
            srv.base_url
        ))
        .bearer_auth("tok-scoped")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lp["cursor"], 1);
    assert_eq!(lp["events"].as_array().unwrap().len(), 1);
    assert_eq!(lp["events"][0]["key"], "proj/drafts/e1.md");

    // Open SSE stream from since=0 (should replay seq 1, then receive live seq 2).
    let sse_resp = srv
        .client
        .get(format!("{}/events?prefix=proj/&since=0", srv.base_url))
        .bearer_auth("tok-scoped")
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut byte_stream = sse_resp.bytes_stream();

    // Read replay chunk containing e1.
    let mut buf = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !buf.contains("proj/drafts/e1.md") {
            let chunk = byte_stream.next().await.unwrap().unwrap();
            buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("timed out waiting for SSE replay event 1");
    assert!(buf.contains("id: 1"));
    assert!(buf.contains("event: put"));

    // Write live event 2 and verify it arrives on the open SSE stream.
    srv.client
        .put(format!("{}/o/proj/drafts/e2.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("e2")
        .send()
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        while !buf.contains("proj/drafts/e2.md") {
            let chunk = byte_stream.next().await.unwrap().unwrap();
            buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("timed out waiting for live SSE event 2");
    assert!(buf.contains("id: 2"));
}
