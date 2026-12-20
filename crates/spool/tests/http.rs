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
        ui: true,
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
            ResolvedToken {
                name: "write-only".into(),
                secret: "tok-write-only".into(),
                read: vec![],
                write: vec!["proj/".into()],
            },
            ResolvedToken {
                name: "proj-no-slash".into(),
                secret: "tok-proj".into(),
                read: vec!["proj".into()],
                write: vec!["proj".into()],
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

#[tokio::test]
async fn long_poll_empty_never_advances_cursor_and_concurrent_writes_are_not_skipped() {
    let srv = spawn_server().await;

    // Write unrelated keys to advance store tip_seq to 2.
    srv.client
        .put(format!("{}/o/other/a.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("a")
        .send()
        .await
        .unwrap();
    srv.client
        .put(format!("{}/o/other/b.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("b")
        .send()
        .await
        .unwrap();

    // Empty long-poll with wait=0 must return initial_cursor (0), NOT tip_seq (2).
    let lp: Value = srv
        .client
        .get(format!(
            "{}/events?prefix=proj/&since=0&wait=0",
            srv.base_url
        ))
        .bearer_auth("tok-scoped")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lp["events"].as_array().unwrap().len(), 0);
    assert_eq!(lp["cursor"], 0);

    // Empty long-poll that hits deadline (wait=1) must also return initial_cursor (0).
    let lp_timeout: Value = srv
        .client
        .get(format!(
            "{}/events?prefix=proj/&since=0&wait=1",
            srv.base_url
        ))
        .bearer_auth("tok-scoped")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lp_timeout["events"].as_array().unwrap().len(), 0);
    assert_eq!(lp_timeout["cursor"], 0);

    // Race test: concurrently write 25 keys under proj/ while polling with wait=0.
    // Every single written key must be delivered without skipping any event.
    let writer_client = srv.client.clone();
    let base_url = srv.base_url.clone();
    let total = 25usize;
    let writer = tokio::spawn(async move {
        for i in 0..total {
            let resp = writer_client
                .put(format!("{base_url}/o/proj/race-{i:02}.md"))
                .bearer_auth("tok-admin")
                .body(format!("payload-{i}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CREATED);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    let mut cursor: u64 = 0;
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while seen.len() < total && tokio::time::Instant::now() < deadline {
        let lp: Value = srv
            .client
            .get(format!(
                "{}/events?prefix=proj/&since={cursor}&wait=0",
                srv.base_url
            ))
            .bearer_auth("tok-scoped")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let events = lp["events"].as_array().unwrap();
        let next_cursor = lp["cursor"].as_u64().unwrap();
        if events.is_empty() {
            assert_eq!(next_cursor, cursor, "empty poll must not advance cursor");
            tokio::time::sleep(Duration::from_millis(5)).await;
        } else {
            let last_seq = events.last().unwrap()["seq"].as_u64().unwrap();
            assert_eq!(next_cursor, last_seq);
            for ev in events {
                seen.push(ev["key"].as_str().unwrap().to_owned());
            }
            cursor = next_cursor;
        }
    }
    writer.await.unwrap();

    let expected: Vec<String> = (0..total).map(|i| format!("proj/race-{i:02}.md")).collect();
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn write_only_token_does_not_receive_content_or_etag_on_412_or_409() {
    let srv = spawn_server().await;

    // Admin seeds a secret document under proj/.
    let resp = srv
        .client
        .put(format!("{}/o/proj/secret.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("super secret content")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let stale_etag = "\"0000000000000000000000000000000000000000000000000000000000000000\"";

    // PUT If-None-Match: * -> 412 with NO ETag and empty body.
    let resp = srv
        .client
        .put(format!("{}/o/proj/secret.md", srv.base_url))
        .bearer_auth("tok-write-only")
        .header("If-None-Match", "*")
        .body("overwrite")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    assert!(resp.headers().get("etag").is_none());
    assert!(resp.bytes().await.unwrap().is_empty());

    // PUT stale If-Match -> 412 with NO ETag and empty body.
    let resp = srv
        .client
        .put(format!("{}/o/proj/secret.md", srv.base_url))
        .bearer_auth("tok-write-only")
        .header("If-Match", stale_etag)
        .body("overwrite")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    assert!(resp.headers().get("etag").is_none());
    assert!(resp.bytes().await.unwrap().is_empty());

    // DELETE stale If-Match -> 412 with NO ETag and empty body.
    let resp = srv
        .client
        .delete(format!("{}/o/proj/secret.md", srv.base_url))
        .bearer_auth("tok-write-only")
        .header("If-Match", stale_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    assert!(resp.headers().get("etag").is_none());
    assert!(resp.bytes().await.unwrap().is_empty());

    // str_replace 0 matches -> 409 with NO ETag and empty body.
    let resp = srv
        .client
        .post(format!("{}/o/proj/secret.md?op=str_replace", srv.base_url))
        .bearer_auth("tok-write-only")
        .json(&json!({ "old": "nonexistent", "new": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(resp.headers().get("etag").is_none());
    assert!(resp.bytes().await.unwrap().is_empty());

    // str_replace stale if_match -> 412 with NO ETag and empty body.
    let resp = srv
        .client
        .post(format!("{}/o/proj/secret.md?op=str_replace", srv.base_url))
        .bearer_auth("tok-write-only")
        .json(&json!({
            "old": "super",
            "new": "x",
            "if_match": "0000000000000000000000000000000000000000000000000000000000000000"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    assert!(resp.headers().get("etag").is_none());
    assert!(resp.bytes().await.unwrap().is_empty());

    // restore with unknown etag -> 404 without leaking content.
    let resp = srv
        .client
        .post(format!("{}/o/proj/secret.md?op=restore", srv.base_url))
        .bearer_auth("tok-write-only")
        .json(&json!({
            "etag": "0000000000000000000000000000000000000000000000000000000000000000"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(resp.headers().get("etag").is_none());
    assert!(!resp.text().await.unwrap().contains("super secret"));
}

#[tokio::test]
async fn segment_boundary_prefix_auth_isolates_proj_from_proj2() {
    let srv = spawn_server().await;

    // Seed both proj/ and proj2/ as admin.
    srv.client
        .put(format!("{}/o/proj/ok.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("allowed")
        .send()
        .await
        .unwrap();
    srv.client
        .put(format!("{}/o/proj2/secret.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("forbidden")
        .send()
        .await
        .unwrap();

    // Token configured with `read: ["proj"], write: ["proj"]` (no trailing slash).
    // Read: proj/ok.md allowed, proj2/secret.md forbidden.
    let resp = srv
        .client
        .get(format!("{}/o/proj/ok.md", srv.base_url))
        .bearer_auth("tok-proj")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = srv
        .client
        .get(format!("{}/o/proj2/secret.md", srv.base_url))
        .bearer_auth("tok-proj")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Write: proj/new.md allowed, proj2/new.md forbidden.
    let resp = srv
        .client
        .put(format!("{}/o/proj/new.md", srv.base_url))
        .bearer_auth("tok-proj")
        .body("ok")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = srv
        .client
        .put(format!("{}/o/proj2/new.md", srv.base_url))
        .bearer_auth("tok-proj")
        .body("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Append log: /log/proj allowed, /log/proj2 forbidden.
    let resp = srv
        .client
        .post(format!("{}/log/proj", srv.base_url))
        .bearer_auth("tok-proj")
        .body("entry")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = srv
        .client
        .post(format!("{}/log/proj2", srv.base_url))
        .bearer_auth("tok-proj")
        .body("entry")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // List: /o?prefix=proj and /o?prefix= must not include proj2/secret.md.
    for url in [
        format!("{}/o?prefix=proj", srv.base_url),
        format!("{}/o?prefix=", srv.base_url),
    ] {
        let list: Vec<Value> = srv
            .client
            .get(url)
            .bearer_auth("tok-proj")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!list.is_empty());
        assert!(list.iter().all(|v| {
            let k = v["key"].as_str().unwrap();
            k == "proj" || k.starts_with("proj/")
        }));
    }

    // Events: /events?prefix=proj2 -> 403; /events?prefix=proj must not leak proj2/ events.
    let resp = srv
        .client
        .get(format!(
            "{}/events?prefix=proj2&since=0&wait=0",
            srv.base_url
        ))
        .bearer_auth("tok-proj")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let lp: Value = srv
        .client
        .get(format!(
            "{}/events?prefix=proj&since=0&wait=0",
            srv.base_url
        ))
        .bearer_auth("tok-proj")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let evs = lp["events"].as_array().unwrap();
    assert!(!evs.is_empty());
    assert!(evs.iter().all(|e| {
        let k = e["key"].as_str().unwrap();
        k == "proj" || k.starts_with("proj/")
    }));

    // SSE with prefix=proj must also filter both replay and live events.
    let sse_resp = srv
        .client
        .get(format!("{}/events?prefix=proj&since=0", srv.base_url))
        .bearer_auth("tok-proj")
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut byte_stream = sse_resp.bytes_stream();

    // Write a proj2/ key then a proj/ key; SSE must deliver proj/live.md and never proj2/live.md.
    srv.client
        .put(format!("{}/o/proj2/live.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("hidden")
        .send()
        .await
        .unwrap();
    srv.client
        .put(format!("{}/o/proj/live.md", srv.base_url))
        .bearer_auth("tok-admin")
        .body("visible")
        .send()
        .await
        .unwrap();

    let mut buf = String::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !buf.contains("proj/live.md") {
            let chunk = byte_stream.next().await.unwrap().unwrap();
            buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("timed out waiting for proj/live.md on SSE");
    assert!(!buf.contains("proj2/"));
}

#[tokio::test]
async fn sse_returns_500_when_initial_replay_fails() {
    let srv = spawn_server().await;

    // Replace events.log with a directory so reading events.log fails with an I/O error.
    let events_log = srv._dir.path().join("events.log");
    let _ = std::fs::remove_file(&events_log);
    std::fs::create_dir(&events_log).unwrap();

    let resp = tokio::time::timeout(
        Duration::from_secs(3),
        srv.client
            .get(format!("{}/events?prefix=&since=0", srv.base_url))
            .bearer_auth("tok-admin")
            .send(),
    )
    .await
    .expect("SSE request hung instead of returning 500")
    .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn key_conflict_returns_409() {
    let srv = spawn_server().await;

    let resp = srv
        .client
        .put(format!("{}/o/a", srv.base_url))
        .bearer_auth("tok-admin")
        .body("parent")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = srv
        .client
        .put(format!("{}/o/a/b", srv.base_url))
        .bearer_auth("tok-admin")
        .body("child")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn ui_is_served_without_auth_with_security_headers() {
    let srv = spawn_server().await;

    for (path, ctype) in [
        ("/ui", "text/html"),
        ("/ui/", "text/html"),
        ("/ui/preview.js", "text/javascript"),
        ("/ui/app.js", "text/javascript"),
        ("/ui/theme.js", "text/javascript"),
        ("/ui/app.css", "text/css"),
        ("/ui/icon.svg", "image/svg+xml"),
        ("/ui/instrument-sans.woff2", "font/woff2"),
    ] {
        let resp = srv
            .client
            .get(format!("{}{path}", srv.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let headers = resp.headers();
        assert!(
            headers["content-type"].to_str().unwrap().starts_with(ctype),
            "{path}"
        );
        let csp = headers["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("script-src 'self'"), "{path}");
        assert!(csp.contains("img-src 'self' blob:"), "{path}");
        assert!(csp.contains("font-src 'self'"), "{path}");
        assert!(!csp.contains("unsafe-inline"), "{path}");
        assert!(csp.contains("frame-ancestors 'none'"), "{path}");
        assert_eq!(headers["x-content-type-options"], "nosniff");
    }

    // The UI does not open the API: data routes still need a token.
    let resp = srv
        .client
        .get(format!("{}/o", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn ui_can_be_disabled() {
    let dir = TempDir::new().unwrap();
    let config = Arc::new(Config {
        data_dir: dir.path().to_path_buf(),
        bind: "127.0.0.1:0".into(),
        allowed_hosts: default_allowed_hosts(),
        max_body_bytes: 1024,
        ui: false,
        tokens: vec![ResolvedToken {
            name: "admin".into(),
            secret: "tok-admin".into(),
            read: vec!["".into()],
            write: vec!["".into()],
        }],
    });
    let store = Store::open(dir.path()).unwrap();
    let app = router(AppState { store, config });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Without the UI routes, /ui falls through to the authenticated router.
    let resp = Client::new()
        .get(format!("http://{addr}/ui"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = Client::new()
        .get(format!("http://{addr}/ui"))
        .bearer_auth("tok-admin")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
