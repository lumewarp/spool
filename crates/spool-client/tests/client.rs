use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use spool::config::{Config, ResolvedToken, default_allowed_hosts};
use spool::http::{AppState, router};
use spool::store::Store;
use spool_client::{Client, Error, EventOp, Precondition};
use tempfile::TempDir;
use tokio::net::TcpListener;

struct TestServer {
    base_url: String,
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
                secret: "tok-admin-secret".into(),
                read: vec!["".into()],
                write: vec!["".into()],
            },
            ResolvedToken {
                name: "scoped".into(),
                secret: "tok-scoped-secret".into(),
                read: vec!["proj/".into()],
                write: vec!["proj/drafts/".into()],
            },
            ResolvedToken {
                name: "write-only".into(),
                secret: "tok-write-only-secret".into(),
                read: vec![],
                write: vec!["proj/".into()],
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
        _dir: dir,
        _handle: handle,
    }
}

#[test]
fn debug_redacts_token() {
    let client = Client::new("http://127.0.0.1:9999/", "super-secret-token");
    assert_eq!(client.base_url(), "http://127.0.0.1:9999");
    let dbg = format!("{client:?}");
    assert!(dbg.contains("http://127.0.0.1:9999"));
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains("super-secret-token"));
}

#[tokio::test]
async fn crud_conditional_history_restore_list_and_log() {
    let srv = spawn_server().await;
    let admin = Client::new(&srv.base_url, "tok-admin-secret");

    admin.healthz().await.unwrap();

    // Missing object -> get/head return None, str_replace/restore return NotFound, IfMatch returns Conflict(None).
    assert_eq!(admin.get("docs/a.md").await.unwrap(), None);
    assert_eq!(admin.head("docs/a.md").await.unwrap(), None);
    assert!(matches!(
        admin.str_replace("docs/a.md", "x", "y", None).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        admin.restore("docs/a.md", &"0".repeat(64)).await,
        Err(Error::NotFound(_))
    ));
    // Unconditional delete of a missing key is idempotent (204 No Content).
    admin.delete("docs/a.md", None).await.unwrap();
    assert!(matches!(
        admin
            .put("docs/a.md", "nope", Precondition::IfMatch("0".repeat(64)))
            .await,
        Err(Error::Conflict { current: None })
    ));

    // Create succeeds once; second create returns Conflict with current doc.
    let v1 = "---\nstatus: draft\n---\nhello world\n";
    let etag1 = admin.create("docs/a.md", v1).await.unwrap();
    assert_eq!(etag1.len(), 64);

    let err = admin.create("docs/a.md", "overwrite").await.unwrap_err();
    match err {
        Error::Conflict { current: Some(doc) } => {
            assert_eq!(doc.etag, etag1);
            assert_eq!(doc.content, v1);
        }
        other => panic!("expected Conflict with current doc, got {other:?}"),
    }

    // get + head + list (with parsed frontmatter).
    let doc = admin.get("docs/a.md").await.unwrap().unwrap();
    assert_eq!(doc.content, v1);
    assert_eq!(doc.etag, etag1);
    assert_eq!(admin.head("docs/a.md").await.unwrap(), Some(etag1.clone()));

    let entries = admin.list("docs/").await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].key, "docs/a.md");
    assert_eq!(entries[0].etag, etag1);
    assert_eq!(entries[0].frontmatter["status"], "draft");

    // Bad frontmatter -> Invalid (422).
    assert!(matches!(
        admin
            .put(
                "docs/bad.md",
                "---\n- not-a-map\n---\nbody\n",
                Precondition::None
            )
            .await,
        Err(Error::Invalid(_))
    ));

    // Conditional put with right ETag succeeds; stale ETag fails with Conflict(Some(latest)).
    let v2 = "---\nstatus: open\n---\nhello world\n";
    let etag2 = admin
        .put("docs/a.md", v2, Precondition::IfMatch(etag1.clone()))
        .await
        .unwrap();
    assert_ne!(etag1, etag2);

    match admin
        .put("docs/a.md", "stale", Precondition::IfMatch(etag1.clone()))
        .await
        .unwrap_err()
    {
        Error::Conflict { current: Some(cur) } => {
            assert_eq!(cur.etag, etag2);
            assert_eq!(cur.content, v2);
        }
        other => panic!("expected Conflict with v2, got {other:?}"),
    }

    // Delete with stale ETag -> Conflict; with current ETag -> Ok.
    assert!(matches!(
        admin.delete("docs/a.md", Some(&etag1)).await,
        Err(Error::Conflict { current: Some(_) })
    ));
    admin.delete("docs/a.md", Some(&etag2)).await.unwrap();
    assert_eq!(admin.get("docs/a.md").await.unwrap(), None);

    // History records put(v1), put(v2), delete(None); restore brings back v1.
    let hist = admin.history("docs/a.md").await.unwrap();
    assert_eq!(hist.len(), 3);
    assert_eq!(hist[0].etag.as_deref(), Some(etag1.as_str()));
    assert_eq!(hist[1].etag.as_deref(), Some(etag2.as_str()));
    assert_eq!(hist[2].etag, None);

    // Restore with invalid etag -> Invalid (400).
    assert!(matches!(
        admin.restore("docs/a.md", "not-hex").await,
        Err(Error::Invalid(_))
    ));

    let restored = admin.restore("docs/a.md", &etag1).await.unwrap();
    assert_eq!(restored, etag1);
    assert_eq!(admin.get("docs/a.md").await.unwrap().unwrap().content, v1);

    // Append log (with prefix and empty prefix).
    let (log_key, log_etag) = admin.append_log("proj/drafts", "entry 1").await.unwrap();
    assert!(log_key.starts_with("proj/drafts/") && log_key.ends_with(".md"));
    assert_eq!(log_etag.len(), 64);
    assert_eq!(
        admin.get(&log_key).await.unwrap().unwrap().content,
        "entry 1"
    );

    let (root_key, _) = admin.append_log("", "root log").await.unwrap();
    assert!(root_key.ends_with(".md"));
}

#[tokio::test]
async fn str_replace_match_and_conflict_mapping() {
    let srv = spawn_server().await;
    let admin = Client::new(&srv.base_url, "tok-admin-secret");

    let etag1 = admin
        .put("doc.md", "one two one\n", Precondition::None)
        .await
        .unwrap();

    // 0 matches -> Error::Match { count: 0 }.
    match admin
        .str_replace("doc.md", "missing", "X", None)
        .await
        .unwrap_err()
    {
        Error::Match { count, current } => {
            assert_eq!(count, 0);
            assert_eq!(current.etag, etag1);
            assert_eq!(current.content, "one two one\n");
        }
        other => panic!("expected Match(0), got {other:?}"),
    }

    // 2 matches -> Error::Match { count: 2 }.
    match admin
        .str_replace("doc.md", "one", "ONE", None)
        .await
        .unwrap_err()
    {
        Error::Match { count, current } => {
            assert_eq!(count, 2);
            assert_eq!(current.etag, etag1);
            assert_eq!(current.content, "one two one\n");
        }
        other => panic!("expected Match(2), got {other:?}"),
    }

    // Stale if_match -> Error::Conflict.
    let stale = "0".repeat(64);
    match admin
        .str_replace("doc.md", "two", "TWO", Some(&stale))
        .await
        .unwrap_err()
    {
        Error::Conflict { current: Some(cur) } => {
            assert_eq!(cur.etag, etag1);
            assert_eq!(cur.content, "one two one\n");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    // Exact match + right if_match -> Ok.
    let etag2 = admin
        .str_replace("doc.md", "two", "TWO", Some(&etag1))
        .await
        .unwrap();
    assert_ne!(etag1, etag2);
    assert_eq!(
        admin.get("doc.md").await.unwrap().unwrap().content,
        "one TWO one\n"
    );
}

#[tokio::test]
async fn update_retries_under_concurrent_writer_and_supports_noop() {
    let srv = spawn_server().await;
    let admin = Client::new(&srv.base_url, "tok-admin-secret");

    // Create via update when absent.
    let created = admin
        .update("status.md", |cur| {
            assert!(cur.is_none());
            Some("line0\n".to_owned())
        })
        .await
        .unwrap();
    assert!(created.is_some());

    // Returning None performs no write.
    let noop = admin.update("status.md", |_| None).await.unwrap();
    assert_eq!(noop, None);

    // Concurrent writers: 6 tasks each append a unique line via `update`.
    // Every writer must eventually succeed without losing any line.
    let mut handles = Vec::new();
    for i in 0..6 {
        let c = admin.clone();
        handles.push(tokio::spawn(async move {
            let tag = format!("worker-{i}\n");
            c.update_with_retries("status.md", 32, |cur| {
                let mut next = cur.unwrap_or_default().to_owned();
                if next.contains(&tag) {
                    return None;
                }
                next.push_str(&tag);
                Some(next)
            })
            .await
            .unwrap()
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    let final_doc = admin.get("status.md").await.unwrap().unwrap();
    assert!(final_doc.content.contains("line0\n"));
    for i in 0..6 {
        assert!(
            final_doc.content.contains(&format!("worker-{i}\n")),
            "missing worker-{i} in:\n{}",
            final_doc.content
        );
    }
}

#[tokio::test]
async fn auth_401_and_403_mapping() {
    let srv = spawn_server().await;
    let unauth = Client::new(&srv.base_url, "wrong-token");
    let scoped = Client::new(&srv.base_url, "tok-scoped-secret");
    let admin = Client::new(&srv.base_url, "tok-admin-secret");

    admin
        .put("secret/k.md", "classified", Precondition::None)
        .await
        .unwrap();

    // 401 Unauthorized.
    assert!(matches!(
        unauth.get("secret/k.md").await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(unauth.list("").await, Err(Error::Unauthorized)));
    assert!(matches!(
        unauth.events_poll("", Some(0), Duration::ZERO).await,
        Err(Error::Unauthorized)
    ));

    // 403 Forbidden.
    assert!(matches!(
        scoped.get("secret/k.md").await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        scoped
            .put("proj/status.md", "denied", Precondition::None)
            .await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        scoped.delete("proj/status.md", None).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        scoped.history("secret/k.md").await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        scoped.append_log("secret", "nope").await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        scoped.events_poll("", Some(0), Duration::ZERO).await,
        Err(Error::Forbidden)
    ));

    // Watch surfaces 403 immediately instead of retrying forever.
    let mut forbidden_watch = scoped.watch("", Some(0)).with_wait(Duration::from_secs(1));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), forbidden_watch.next())
            .await
            .unwrap(),
        Err(Error::Forbidden)
    ));

    // Scoped token succeeds within its allowed prefix.
    scoped
        .put("proj/drafts/ok.md", "allowed", Precondition::None)
        .await
        .unwrap();
}

#[tokio::test]
async fn events_poll_and_watch_receive_writes_and_recover_from_transport_errors() {
    let srv = spawn_server().await;
    let admin = Client::new(&srv.base_url, "tok-admin-secret");
    let scoped = Client::new(&srv.base_url, "tok-scoped-secret");

    // Write event 1 before polling.
    let e1_etag = admin
        .put("proj/drafts/e1.md", "v1", Precondition::None)
        .await
        .unwrap();

    let (events, cursor) = scoped
        .events_poll("proj/", Some(0), Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(cursor, 1);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 1);
    assert_eq!(events[0].key, "proj/drafts/e1.md");
    assert_eq!(events[0].etag.as_deref(), Some(e1_etag.as_str()));
    assert_eq!(events[0].op, EventOp::Put);

    // Empty poll with wait=0 returns empty events and preserves cursor.
    let (empty, cursor2) = scoped
        .events_poll("proj/", Some(cursor), Duration::ZERO)
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(cursor2, 1);

    // Watch via EventStream::into_stream from seq 0: replays e1, then receives live put e2 and delete e1.
    let stream = scoped
        .watch("proj/", Some(0))
        .with_wait(Duration::from_secs(2));
    let mut pinned = Box::pin(stream.into_stream());

    let ev1 = tokio::time::timeout(Duration::from_secs(3), pinned.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ev1.seq, 1);
    assert_eq!(ev1.key, "proj/drafts/e1.md");

    let e2_etag = admin
        .put("proj/drafts/e2.md", "v2", Precondition::None)
        .await
        .unwrap();
    admin.delete("proj/drafts/e1.md", None).await.unwrap();

    let ev2 = tokio::time::timeout(Duration::from_secs(3), pinned.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ev2.seq, 2);
    assert_eq!(ev2.key, "proj/drafts/e2.md");
    assert_eq!(ev2.etag.as_deref(), Some(e2_etag.as_str()));
    assert_eq!(ev2.op, EventOp::Put);

    let ev3 = tokio::time::timeout(Duration::from_secs(3), pinned.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ev3.seq, 3);
    assert_eq!(ev3.key, "proj/drafts/e1.md");
    assert_eq!(ev3.etag, None);
    assert_eq!(ev3.op, EventOp::Delete);

    // Transport-error backoff & recovery: reserve a port, start watch BEFORE server binds, then bind.
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reserved_addr = probe.local_addr().unwrap();
    drop(probe);

    let late_client = Client::new(format!("http://{reserved_addr}"), "tok-admin-secret");
    let mut recovering = late_client
        .watch("proj/", Some(0))
        .with_wait(Duration::from_secs(1))
        .with_backoff(Duration::from_millis(25), Duration::from_millis(100));

    let recv_task = tokio::spawn(async move {
        let ev = recovering.next().await.unwrap();
        (ev, recovering.cursor())
    });

    // Let watch hit at least one connection-refused transport error and back off.
    tokio::time::sleep(Duration::from_millis(80)).await;

    let dir = TempDir::new().unwrap();
    let config = Arc::new(Config {
        data_dir: dir.path().to_path_buf(),
        bind: reserved_addr.to_string(),
        allowed_hosts: default_allowed_hosts(),
        max_body_bytes: 16 * 1024 * 1024,
        ui: true,
        tokens: vec![ResolvedToken {
            name: "admin".into(),
            secret: "tok-admin-secret".into(),
            read: vec!["".into()],
            write: vec!["".into()],
        }],
    });
    let store = Store::open(dir.path()).unwrap();
    store
        .put(
            "proj/recovered.md",
            b"back online",
            spool::store::Precondition::None,
        )
        .await
        .unwrap();
    let app = router(AppState { store, config });
    let listener = TcpListener::bind(reserved_addr).await.unwrap();
    let srv_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (ev, final_cursor) = tokio::time::timeout(Duration::from_secs(5), recv_task)
        .await
        .expect("watch did not recover after server came up")
        .unwrap();
    assert_eq!(ev.seq, 1);
    assert_eq!(ev.key, "proj/recovered.md");
    assert_eq!(final_cursor, Some(1));

    srv_handle.abort();
}

#[tokio::test]
async fn event_stream_preserves_cursor_across_empty_polls_and_write_only_conflicts() {
    let srv = spawn_server().await;
    let admin = Client::new(&srv.base_url, "tok-admin-secret");
    let scoped = Client::new(&srv.base_url, "tok-scoped-secret");
    let write_only = Client::new(&srv.base_url, "tok-write-only-secret");

    // Advance store tip_seq with an unrelated key.
    admin
        .put("other/x.md", "unrelated", Precondition::None)
        .await
        .unwrap();

    // Empty poll on proj/ must return cursor 0 (not tip_seq 1).
    let (empty, cur) = scoped
        .events_poll("proj/", Some(0), Duration::ZERO)
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(cur, 0);

    // EventStream watching proj/ from cursor 0 with wait=0 receives events written
    // concurrently without skipping any.
    let mut stream = scoped.watch("proj/", Some(0)).with_wait(Duration::ZERO);
    let writer = admin.clone();
    let write_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        writer
            .put("proj/a.md", "a", Precondition::None)
            .await
            .unwrap();
        writer
            .put("proj/b.md", "b", Precondition::None)
            .await
            .unwrap();
    });

    let ev1 = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .unwrap();
    let ev2 = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .unwrap();
    write_task.await.unwrap();

    assert_eq!(ev1.key, "proj/a.md");
    assert_eq!(ev2.key, "proj/b.md");
    assert_eq!(stream.cursor(), Some(ev2.seq));

    // Write-only token receives bare 412 (Conflict { current: None }) and bare 409 (Http { status: 409 }).
    assert!(matches!(
        write_only.create("proj/a.md", "overwrite").await,
        Err(Error::Conflict { current: None })
    ));
    assert!(matches!(
        write_only.str_replace("proj/a.md", "missing", "x", None).await,
        Err(Error::Http { status: 409, ref body }) if body.is_empty()
    ));
}
