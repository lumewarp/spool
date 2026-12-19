use std::fs::OpenOptions;
use std::io::Write;

use serde_json::Value;
use spool::{Etag, EventOp, IfMatch, Precondition, Store, StoreError};
use tempfile::TempDir;

#[tokio::test]
async fn put_get_and_etag_quoting() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();

    assert_eq!(store.get("notes/hello.md").await.unwrap(), None);

    let body = b"# Hello\nworld\n";
    let etag = store
        .put("notes/hello.md", body, Precondition::None)
        .await
        .unwrap();
    assert_eq!(etag, Etag::of_bytes(body));
    assert_eq!(etag.quoted(), format!("\"{}\"", etag.as_str()));
    assert_eq!(Etag::parse_quoted(&etag.quoted()).unwrap(), etag);

    let (got_bytes, got_etag) = store.get("notes/hello.md").await.unwrap().unwrap();
    assert_eq!(got_bytes, body);
    assert_eq!(got_etag, etag);

    // Same-content overwrite is idempotent and does not emit an event.
    let tip_before = store.tip_seq();
    let etag2 = store
        .put("notes/hello.md", body, Precondition::None)
        .await
        .unwrap();
    assert_eq!(etag2, etag);
    assert_eq!(store.tip_seq(), tip_before);
    assert_eq!(store.history("notes/hello.md").await.unwrap().len(), 1);
}

#[tokio::test]
async fn preconditions_412_semantics() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();

    // If-Match: * on missing key fails with current: None.
    let err = store
        .put("doc.md", b"v1", Precondition::if_match_any())
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Precondition { current: None }));

    // If-Match: <etag> on missing key fails with current: None.
    let bogus = Etag::of_bytes(b"other");
    let err = store
        .put("doc.md", b"v1", Precondition::if_match(bogus.clone()))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Precondition { current: None }));

    // If-None-Match: * on missing key succeeds.
    let v1_etag = store
        .put("doc.md", b"v1", Precondition::if_none_match_any())
        .await
        .unwrap();

    // If-None-Match: * on existing key fails and returns current content + etag.
    let err = store
        .put("doc.md", b"v2", Precondition::if_none_match_any())
        .await
        .unwrap_err();
    match err {
        StoreError::Precondition {
            current: Some((bytes, etag)),
        } => {
            assert_eq!(bytes, b"v1");
            assert_eq!(etag, v1_etag);
        }
        other => panic!("expected Precondition with current v1, got {other:?}"),
    }

    // If-Match with mismatched etag fails and returns current content + etag.
    let err = store
        .put("doc.md", b"v2", Precondition::if_match(bogus))
        .await
        .unwrap_err();
    match err {
        StoreError::Precondition {
            current: Some((bytes, etag)),
        } => {
            assert_eq!(bytes, b"v1");
            assert_eq!(etag, v1_etag);
        }
        other => panic!("expected Precondition with current v1, got {other:?}"),
    }

    // If-Match with matching etag (or multiple including match) succeeds.
    let v2_etag = store
        .put(
            "doc.md",
            b"v2",
            Precondition::IfMatch(IfMatch::Etags(vec![
                Etag::of_bytes(b"nope"),
                v1_etag.clone(),
            ])),
        )
        .await
        .unwrap();
    assert_ne!(v2_etag, v1_etag);

    // If-Match: * on existing key succeeds.
    let v3_etag = store
        .put("doc.md", b"v3", Precondition::if_match_any())
        .await
        .unwrap();
    assert_ne!(v3_etag, v2_etag);
}

#[tokio::test]
async fn create_if_absent_concurrent_race() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();

    let s1 = store.clone();
    let s2 = store.clone();
    let (r1, r2) = tokio::join!(
        tokio::spawn(async move { s1.create("race/item.md", b"winner-1").await }),
        tokio::spawn(async move { s2.create("race/item.md", b"winner-2").await }),
    );

    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_ne!(
        r1.is_ok(),
        r2.is_ok(),
        "exactly one concurrent create must win"
    );

    let (winning_etag, loser_err) = match (r1, r2) {
        (Ok(etag), Err(err)) | (Err(err), Ok(etag)) => (etag, err),
        _ => unreachable!(),
    };
    match loser_err {
        StoreError::Precondition {
            current: Some((_, etag)),
        } => assert_eq!(etag, winning_etag),
        other => panic!("expected Precondition carrying winner etag, got {other:?}"),
    }
}

#[tokio::test]
async fn str_replace_zero_one_many_and_if_match() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();

    let e1 = store
        .create("doc.md", b"alpha beta alpha gamma\n")
        .await
        .unwrap();

    // 0 matches
    let err = store
        .str_replace("doc.md", "missing", "x", None)
        .await
        .unwrap_err();
    match err {
        StoreError::Match {
            count: 0,
            current: (bytes, etag),
        } => {
            assert_eq!(bytes, b"alpha beta alpha gamma\n");
            assert_eq!(etag, e1);
        }
        other => panic!("expected Match(0), got {other:?}"),
    }

    // Many matches (2)
    let err = store
        .str_replace("doc.md", "alpha", "ALPHA", None)
        .await
        .unwrap_err();
    match err {
        StoreError::Match {
            count: 2,
            current: (_, etag),
        } => assert_eq!(etag, e1),
        other => panic!("expected Match(2), got {other:?}"),
    }

    // Stale if_match rejected
    let err = store
        .str_replace("doc.md", "beta", "BETA", Some(Etag::of_bytes(b"stale")))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::Precondition {
            current: Some((_, ref etag))
        } if etag == &e1
    ));

    // Exactly 1 match with correct if_match succeeds
    let e2 = store
        .str_replace("doc.md", "beta", "BETA", Some(e1))
        .await
        .unwrap();
    let (bytes, etag) = store.get("doc.md").await.unwrap().unwrap();
    assert_eq!(etag, e2);
    assert_eq!(bytes, b"alpha BETA alpha gamma\n");
}

#[tokio::test]
async fn bad_frontmatter_rejected_and_not_written() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();

    let err = store
        .put(
            "bad.md",
            b"---\n- not-a-mapping\n---\nbody\n",
            Precondition::None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Frontmatter(_)));
    assert_eq!(store.get("bad.md").await.unwrap(), None);
    assert_eq!(store.tip_seq(), 0);
    assert!(store.list("").unwrap().is_empty());

    // Valid frontmatter populates list summary with top-level scalars only.
    store
        .put(
            "good.md",
            b"---\nstatus: open\npriority: 2\ndone: false\nitems:\n  - a\n---\n# Title\n",
            Precondition::None,
        )
        .await
        .unwrap();

    let entries = store.list("").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].key, "good.md");
    assert_eq!(
        entries[0].frontmatter.get("status"),
        Some(&Value::String("open".into()))
    );
    assert_eq!(
        entries[0].frontmatter.get("priority"),
        Some(&Value::from(2))
    );
    assert_eq!(
        entries[0].frontmatter.get("done"),
        Some(&Value::Bool(false))
    );
    assert!(!entries[0].frontmatter.contains_key("items"));
}

#[tokio::test]
async fn delete_history_and_restore() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();

    let e1 = store.create("a/b.md", b"first").await.unwrap();
    let e2 = store
        .put("a/b.md", b"second", Precondition::if_match(e1.clone()))
        .await
        .unwrap();

    // Delete with wrong etag fails.
    let err = store
        .delete("a/b.md", Precondition::if_match(e1.clone()))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Precondition { current: Some(_) }));

    // Delete with matching etag succeeds.
    store
        .delete("a/b.md", Precondition::if_match(e2.clone()))
        .await
        .unwrap();
    assert_eq!(store.get("a/b.md").await.unwrap(), None);
    assert!(store.list("a/").unwrap().is_empty());

    // History contains put(e1), put(e2), delete(None).
    let hist = store.history("a/b.md").await.unwrap();
    assert_eq!(hist.len(), 3);
    assert_eq!(hist[0].etag.as_ref(), Some(&e1));
    assert_eq!(hist[1].etag.as_ref(), Some(&e2));
    assert_eq!(hist[2].etag, None);

    // Restore back to e1.
    let restored = store.restore("a/b.md", &e1).await.unwrap();
    assert_eq!(restored, e1);
    let (bytes, etag) = store.get("a/b.md").await.unwrap().unwrap();
    assert_eq!(bytes, b"first");
    assert_eq!(etag, e1);
    assert_eq!(store.history("a/b.md").await.unwrap().len(), 4);

    // Restore to non-existent hash returns NotFound.
    let unknown = Etag::of_bytes(b"never-stored");
    let err = store.restore("a/b.md", &unknown).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)));
}

#[tokio::test]
async fn reopen_rebuilds_index_and_continues_seq() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_path_buf();

    let (e_a, e_b);
    {
        let store = Store::open(&path).unwrap();
        e_a = store
            .put("p/a.md", b"---\nkind: draft\n---\nA", Precondition::None)
            .await
            .unwrap();
        e_b = store.put("p/b.md", b"B", Precondition::None).await.unwrap();
        store
            .put("p/deleted.md", b"gone", Precondition::None)
            .await
            .unwrap();
        store
            .delete("p/deleted.md", Precondition::None)
            .await
            .unwrap();
        assert_eq!(store.tip_seq(), 4);
    }

    // Reopen the store and verify index, frontmatter, tombstone exclusion, and seq continuation.
    let store = Store::open(&path).unwrap();
    assert_eq!(store.tip_seq(), 4);

    let listed = store.list("p/").unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].key, "p/a.md");
    assert_eq!(listed[0].etag, e_a);
    assert_eq!(
        listed[0].frontmatter.get("kind"),
        Some(&Value::String("draft".into()))
    );
    assert_eq!(listed[1].key, "p/b.md");
    assert_eq!(listed[1].etag, e_b);
    assert_eq!(store.get("p/deleted.md").await.unwrap(), None);

    store.put("p/c.md", b"C", Precondition::None).await.unwrap();
    assert_eq!(store.tip_seq(), 5);
    let events = store.events_after(4, "").await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 5);
    assert_eq!(events[0].key, "p/c.md");
    assert_eq!(events[0].op, EventOp::Put);
}

#[tokio::test]
async fn truncated_events_log_last_line_tolerated() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_path_buf();

    {
        let store = Store::open(&path).unwrap();
        store.put("a.md", b"1", Precondition::None).await.unwrap();
        store.put("b.md", b"2", Precondition::None).await.unwrap();
        assert_eq!(store.tip_seq(), 2);
    }

    // Simulate a crash mid-write leaving a truncated JSON line at the end of events.log.
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(path.join("events.log"))
            .unwrap();
        f.write_all(b"{\"seq\":3,\"key\":\"c.md\",\"et").unwrap();
        f.sync_all().unwrap();
    }

    let store = Store::open(&path).unwrap();
    assert_eq!(store.tip_seq(), 2);
    let existing = store.events_after(0, "").await.unwrap();
    assert_eq!(existing.len(), 2);

    // Subsequent writes should append cleanly at seq 3 and remain readable.
    store.put("c.md", b"3", Precondition::None).await.unwrap();
    assert_eq!(store.tip_seq(), 3);
    let all = store.events_after(0, "").await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[2].seq, 3);
    assert_eq!(all[2].key, "c.md");
}

#[tokio::test]
async fn second_open_of_same_dir_fails() {
    let dir = TempDir::new().unwrap();
    let _first = Store::open(dir.path()).unwrap();

    let err = Store::open(dir.path()).unwrap_err();
    assert!(matches!(err, StoreError::Locked(_)));
}

#[tokio::test]
async fn events_after_prefix_append_log_and_watch() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(dir.path()).unwrap();

    let mut rx = store.subscribe();
    assert_eq!(*rx.borrow(), 0);

    store
        .put("proj/batches/b1/status.md", b"ok", Precondition::None)
        .await
        .unwrap();
    rx.changed().await.unwrap();
    assert_eq!(*rx.borrow_and_update(), 1);

    let (log_key, log_etag) = store
        .append_log("proj/batches/b1/log", b"entry 1")
        .await
        .unwrap();
    assert!(log_key.starts_with("proj/batches/b1/log/"));
    assert!(log_key.ends_with(".md"));
    rx.changed().await.unwrap();
    assert_eq!(*rx.borrow_and_update(), 2);

    store
        .put("other/doc.md", b"other", Precondition::None)
        .await
        .unwrap();
    rx.changed().await.unwrap();
    assert_eq!(*rx.borrow_and_update(), 3);

    store
        .delete("proj/batches/b1/status.md", Precondition::None)
        .await
        .unwrap();
    rx.changed().await.unwrap();
    assert_eq!(*rx.borrow_and_update(), 4);

    let proj_events = store.events_after(0, "proj/batches/b1/").await.unwrap();
    assert_eq!(proj_events.len(), 3);
    assert_eq!(proj_events[0].seq, 1);
    assert_eq!(proj_events[0].op, EventOp::Put);
    assert_eq!(proj_events[1].seq, 2);
    assert_eq!(proj_events[1].key, log_key);
    assert_eq!(proj_events[1].etag.as_ref(), Some(&log_etag));
    assert_eq!(proj_events[2].seq, 4);
    assert_eq!(proj_events[2].op, EventOp::Delete);
    assert_eq!(proj_events[2].etag, None);

    let after_2 = store.events_after(2, "proj/").await.unwrap();
    assert_eq!(after_2.len(), 1);
    assert_eq!(after_2[0].seq, 4);
}

#[tokio::test]
async fn events_log_unterminated_valid_json_recovers_and_continues() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_path_buf();

    // Write one event, then strip its trailing '\n' (H1 repro).
    {
        let store = Store::open(&path).unwrap();
        store.put("a.md", b"one", Precondition::None).await.unwrap();
        assert_eq!(store.tip_seq(), 1);
    }

    let events_path = path.join("events.log");
    let raw = std::fs::read(&events_path).unwrap();
    assert!(raw.ends_with(b"\n"));
    std::fs::write(&events_path, &raw[..raw.len() - 1]).unwrap();

    // Reopen repairs the missing newline; subsequent append starts on a new line at seq 2.
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.tip_seq(), 1);
        store.put("b.md", b"two", Precondition::None).await.unwrap();
        assert_eq!(store.tip_seq(), 2);
    }

    // Reopen again and verify both events survived and seq continues cleanly.
    let store = Store::open(&path).unwrap();
    assert_eq!(store.tip_seq(), 2);
    let events = store.events_after(0, "").await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].seq, 1);
    assert_eq!(events[0].key, "a.md");
    assert_eq!(events[1].seq, 2);
    assert_eq!(events[1].key, "b.md");

    store
        .put("c.md", b"three", Precondition::None)
        .await
        .unwrap();
    assert_eq!(store.tip_seq(), 3);
}

#[tokio::test]
async fn dot_tmp_keys_survive_reopen() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_path_buf();

    let (e1, e2);
    {
        let store = Store::open(&path).unwrap();
        e1 = store
            .put(".tmp.legit", b"top-level", Precondition::None)
            .await
            .unwrap();
        e2 = store
            .put("dir/.tmp.nested/doc.md", b"nested", Precondition::None)
            .await
            .unwrap();
    }

    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.get(".tmp.legit").await.unwrap(),
        Some((b"top-level".to_vec(), e1.clone()))
    );
    assert_eq!(
        store.get("dir/.tmp.nested/doc.md").await.unwrap(),
        Some((b"nested".to_vec(), e2.clone()))
    );

    let keys: Vec<String> = store.list("").unwrap().into_iter().map(|e| e.key).collect();
    assert_eq!(keys, vec![".tmp.legit", "dir/.tmp.nested/doc.md"]);
}

#[tokio::test]
async fn segment_length_limit_and_key_conflicts() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_path_buf();

    let store = Store::open(&path).unwrap();

    // 255-byte segment is allowed; 256-byte segment is rejected.
    let ok_seg = "a".repeat(255);
    let too_long_seg = "a".repeat(256);
    store
        .put(&ok_seg, b"fits", Precondition::None)
        .await
        .unwrap();
    let err = store
        .put(&too_long_seg, b"nope", Precondition::None)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidKey(_)));

    // File -> child dir collision (`a` then `a/b`) returns KeyConflict.
    store.put("a", b"parent", Precondition::None).await.unwrap();
    let tip_before = store.tip_seq();
    let err = store
        .put("a/b", b"child", Precondition::None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::KeyConflict(_)),
        "expected KeyConflict, got {err:?}"
    );
    assert_eq!(store.tip_seq(), tip_before);
    assert_eq!(store.get("a").await.unwrap().unwrap().0, b"parent");

    // Dir -> file collision (`x/y` then `x`) returns KeyConflict.
    store
        .put("x/y", b"child", Precondition::None)
        .await
        .unwrap();
    let tip_before = store.tip_seq();
    let err = store
        .put("x", b"parent", Precondition::None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::KeyConflict(_)),
        "expected KeyConflict, got {err:?}"
    );
    assert_eq!(store.tip_seq(), tip_before);
    assert_eq!(store.get("x/y").await.unwrap().unwrap().0, b"child");

    // Deleted key still occupies refs/<key> with a tombstone, so child key conflicts cleanly.
    store.put("d", b"temp", Precondition::None).await.unwrap();
    store.delete("d", Precondition::None).await.unwrap();
    let err = store
        .put("d/sub", b"child", Precondition::None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::KeyConflict(_)),
        "expected KeyConflict after tombstone, got {err:?}"
    );
}

#[tokio::test]
async fn reopen_reconciles_stale_ref_and_truncated_reflog_from_events() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_path_buf();

    let (e1, e2);
    {
        let store = Store::open(&path).unwrap();
        e1 = store
            .put("doc.md", b"v1", Precondition::None)
            .await
            .unwrap();
        e2 = store
            .put("doc.md", b"v2", Precondition::None)
            .await
            .unwrap();
    }

    // Simulate a crash after events.log synced seq 2: revert ref to e1 and corrupt/truncate reflog.
    std::fs::write(path.join("refs/doc.md"), format!("{e1}\n")).unwrap();
    let reflog_p = path.join("reflog/doc.md");
    let reflog_raw = std::fs::read_to_string(&reflog_p).unwrap();
    let first_line = reflog_raw.lines().next().unwrap();
    std::fs::write(&reflog_p, format!("{first_line}\n2 partial")).unwrap();

    let store = Store::open(&path).unwrap();
    assert_eq!(store.tip_seq(), 2);
    let (bytes, etag) = store.get("doc.md").await.unwrap().unwrap();
    assert_eq!(bytes, b"v2");
    assert_eq!(etag, e2);

    let hist = store.history("doc.md").await.unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist[0].seq, 1);
    assert_eq!(hist[0].etag.as_ref(), Some(&e1));
    assert_eq!(hist[1].seq, 2);
    assert_eq!(hist[1].etag.as_ref(), Some(&e2));
}
