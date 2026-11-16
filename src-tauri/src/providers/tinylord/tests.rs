//! Tests for the tinylord provider.
//!
//! - **Local store** and **merge** logic as pure unit tests.
//! - **wiremock** fakes of the TinyLord REST API (login/refresh token dance,
//!   guarded writes and 412 handling, cursor pagination, push + merge).
//! - A **hand-rolled tokio TCP stub** for the SSE `/subscribe` stream (wiremock
//!   can't hold a streaming response open).
//! - An `#[ignore]`d test that drives two "devices" through the REAL TinyLord
//!   binary — see [`tinylord_real_two_devices_merge`].

use std::collections::HashSet;

use super::client::{normalize_base, ChangeEvent, Guard, Guarded, SseParser, TinyClient, TinyError};
use super::store::{with_suffix, Remote, Store};
use super::sync::{self, Emit, Shared};
use super::*;

use rusqlite::Connection;
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

#[test]
fn provider_metadata_shape() {
    let meta = TinylordProvider.metadata();
    assert_eq!(meta.kind, "tinylord");
    assert!(meta.capabilities.needs_unlock);
    assert!(!meta.capabilities.reveal_in_finder);
    assert!(!meta.capabilities.folder_backed);
    assert_eq!(meta.unlock_label.as_deref(), Some("Sign in"));

    let keys: Vec<&str> = meta.config_fields.iter().map(|f| f.key.as_str()).collect();
    assert_eq!(keys, vec!["name", "url", "database", "username", "password"]);
    // The name field is required (a hosted vault has no folder basename to
    // derive a display name from).
    let name_field = &meta.config_fields[0];
    assert_eq!(name_field.field_type, "text");
    assert!(name_field.required);
    let db_field = &meta.config_fields[2];
    assert_eq!(db_field.default.as_deref(), Some("jaynotes"));
    assert_eq!(meta.config_fields[4].field_type, "password");
}

#[test]
fn sessions_store_get_lock() {
    let s = TinyLordSessions::default();
    assert!(!s.is_unlocked("v1"));
    s.store("v1", "hunter2");
    assert!(s.is_unlocked("v1"));
    assert_eq!(s.get("v1").as_deref(), Some("hunter2"));
    s.lock("v1");
    assert!(!s.is_unlocked("v1"));
    assert_eq!(s.get("v1"), None);
}

#[test]
fn base64_roundtrip_and_reject() {
    for data in [b"".as_slice(), b"a", b"ab", b"abc", b"abcd", &[0u8, 255, 128, 7]] {
        let enc = base64_encode(data);
        assert_eq!(base64_decode(&enc).unwrap(), data, "roundtrip {data:?}");
    }
    assert!(base64_decode("not base64 !!!").is_none());
}

#[test]
fn note_doc_carries_path_title_content_mtime() {
    let doc = note_doc("folder/My Note.md", "# hi");
    assert_eq!(doc["path"], "folder/My Note.md");
    assert_eq!(doc["title"], "My Note");
    assert_eq!(doc["content"], "# hi");
    assert!(doc["mtime"].as_i64().unwrap() > 0);
}

#[test]
fn normalize_base_variants() {
    assert_eq!(normalize_base("https://x.com/"), "https://x.com");
    assert_eq!(normalize_base(" http://x.com//  "), "http://x.com");
    assert_eq!(normalize_base("notes.example.com"), "https://notes.example.com");
}

// ---------------------------------------------------------------------------
// wiremock API fakes
// ---------------------------------------------------------------------------

/// The standard login mock: JSON tokens + both cookies.
fn login_mock() -> Mock {
    Mock::given(method("POST"))
        .and(path("/v1/auth/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header(
                    "set-cookie",
                    "tinylord_refresh=refresh-1; Path=/v1/auth; HttpOnly; SameSite=Strict; Max-Age=2592000",
                )
                .append_header(
                    "set-cookie",
                    "tinylord_csrf=csrf-1; Path=/; SameSite=Strict; Max-Age=2592000",
                )
                .set_body_json(json!({
                    "access_token": "access-1",
                    "token_type": "Bearer",
                    "expires_in": 900,
                    "csrf_token": "csrf-1"
                })),
        )
}

async fn logged_in(server: &MockServer) -> TinyClient {
    TinyClient::login(&server.uri(), "jaynotes", "jay", "pw")
        .await
        .expect("login should succeed")
}

#[tokio::test]
async fn login_success_sends_bearer_on_calls() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/v1/db/jaynotes/collections/notes/query"))
        .and(header("authorization", "Bearer access-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                { "id": "01A", "created_at": 1, "updated_at": 2,
                  "doc": { "path": "a.md", "content": "hello", "mtime": 2 } }
            ],
            "next_cursor": null
        })))
        .mount(&server)
        .await;

    let client = logged_in(&server).await;
    let docs = client.query_all("notes", None).await.unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].id, "01A");
    assert_eq!(docs[0].doc["content"], "hello");
}

#[tokio::test]
async fn login_wrong_password_is_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/auth/login"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(json!({ "error": "invalid username or password" })),
        )
        .mount(&server)
        .await;

    let err = TinyClient::login(&server.uri(), "jaynotes", "jay", "wrong")
        .await
        .expect_err("should fail");
    assert!(matches!(err, TinyError::Auth(_)));
    assert!(err.user_message().contains("Invalid username or password"));
}

#[tokio::test]
async fn unreachable_server_message_names_the_cause() {
    // A port nothing listens on: connection refused → Network.
    let err = TinyClient::login("http://127.0.0.1:1", "jaynotes", "jay", "pw")
        .await
        .expect_err("should fail");
    assert!(matches!(err, TinyError::Network(_)));
    assert!(err.is_transient());
    let msg = err.user_message();
    assert!(
        msg.starts_with("TinyLord unreachable — check the server or your connection ("),
        "{msg}"
    );
    assert!(msg.to_lowercase().contains("refused"), "{msg}");
}

#[tokio::test]
async fn expired_access_token_refreshes_once_and_retries() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;

    // First query with the stale token → 401 (matches only once).
    Mock::given(method("POST"))
        .and(path("/v1/db/jaynotes/collections/notes/query"))
        .and(header("authorization", "Bearer access-1"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({ "error": "expired" })))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    // Refresh requires the cookie + csrf header, rotates everything.
    Mock::given(method("POST"))
        .and(path("/v1/auth/refresh"))
        .and(header("cookie", "tinylord_refresh=refresh-1"))
        .and(header("x-csrf-token", "csrf-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header(
                    "set-cookie",
                    "tinylord_refresh=refresh-2; Path=/v1/auth; HttpOnly",
                )
                .set_body_json(json!({
                    "access_token": "access-2",
                    "token_type": "Bearer",
                    "expires_in": 900,
                    "csrf_token": "csrf-2"
                })),
        )
        .expect(1)
        .mount(&server)
        .await;

    // Retry with the fresh token succeeds.
    Mock::given(method("POST"))
        .and(path("/v1/db/jaynotes/collections/notes/query"))
        .and(header("authorization", "Bearer access-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [], "next_cursor": null
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = logged_in(&server).await;
    let docs = client.query_all("notes", None).await.unwrap();
    assert!(docs.is_empty());
}

#[tokio::test]
async fn failed_refresh_surfaces_session_expired() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/v1/db/jaynotes/collections/notes/query"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({ "error": "expired" })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/auth/refresh"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({ "error": "gone" })))
        .mount(&server)
        .await;

    let client = logged_in(&server).await;
    let err = client.query_all("notes", None).await.expect_err("should fail");
    assert!(matches!(err, TinyError::SessionExpired));
    assert!(err.user_message().contains("unlock"));
}

#[tokio::test]
async fn query_all_follows_cursor_pagination() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;

    // Page 2 (cursor present) — mounted first so first-match-wins picks it only
    // when the body actually carries the cursor.
    Mock::given(method("POST"))
        .and(path("/v1/db/jaynotes/collections/notes/query"))
        .and(body_partial_json(json!({ "cursor": "01A" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                { "id": "01B", "created_at": 1, "updated_at": 1,
                  "doc": { "path": "b.md", "content": "two", "mtime": 1 } }
            ],
            "next_cursor": null
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Page 1 (no cursor) reports a next_cursor.
    Mock::given(method("POST"))
        .and(path("/v1/db/jaynotes/collections/notes/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [
                { "id": "01A", "created_at": 1, "updated_at": 1,
                  "doc": { "path": "a.md", "content": "one", "mtime": 1 } }
            ],
            "next_cursor": "01A"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = logged_in(&server).await;
    let docs = client.query_all("notes", None).await.unwrap();
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0].doc["path"], "a.md");
    assert_eq!(docs[1].doc["path"], "b.md");
}

#[tokio::test]
async fn guarded_put_and_delete_send_headers_and_parse_412() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    let doc_url = "/v1/db/jaynotes/collections/notes/documents/n1";

    Mock::given(method("PUT"))
        .and(path(doc_url))
        .and(header("if-none-match", "*"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "n1", "created_at": 5, "updated_at": 5, "doc": { "path": "a.md" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(doc_url))
        .and(header("if-match", "4"))
        .respond_with(ResponseTemplate::new(412).set_body_json(json!({
            "error": { "code": "precondition_failed", "message": "stale", "detail": {
                "current": { "id": "n1", "created_at": 5, "updated_at": 7,
                             "doc": { "path": "a.md", "content": "theirs" } } } }
        })))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(doc_url))
        .and(header("if-match", "7"))
        .respond_with(ResponseTemplate::new(412).set_body_json(json!({
            "error": { "code": "precondition_failed", "message": "stale",
                       "detail": { "current": null } }
        })))
        .mount(&server)
        .await;

    let client = logged_in(&server).await;
    let doc = json!({ "path": "a.md" });
    match client.put_guarded("notes", "n1", &doc, Guard::Absent).await.unwrap() {
        Guarded::Done(env) => assert_eq!(env.updated_at, 5),
        other => panic!("expected Done, got {other:?}"),
    }
    match client.put_guarded("notes", "n1", &doc, Guard::Match(4)).await.unwrap() {
        Guarded::Stale(Some(cur)) => {
            assert_eq!(cur.updated_at, 7);
            assert_eq!(cur.doc["content"], "theirs");
        }
        other => panic!("expected Stale, got {other:?}"),
    }
    // A guarded delete of an already-missing document counts as done.
    assert!(matches!(
        client.delete_guarded("notes", "n1", 7).await.unwrap(),
        Guarded::Done(())
    ));
}

#[tokio::test]
async fn api_error_carries_server_message() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    Mock::given(method("PUT"))
        .and(path("/v1/db/jaynotes/collections/notes/documents/big"))
        .respond_with(
            ResponseTemplate::new(413).set_body_json(json!({ "error": "document too large" })),
        )
        .mount(&server)
        .await;

    let client = logged_in(&server).await;
    let err = client
        .put_guarded("notes", "big", &json!({ "path": "big.md" }), Guard::Absent)
        .await
        .expect_err("should fail");
    match &err {
        TinyError::Api { status, message } => {
            assert_eq!(*status, 413);
            assert_eq!(message, "document too large");
        }
        other => panic!("expected Api error, got {other:?}"),
    }
    assert!(err.user_message().contains("document too large"));
}

#[tokio::test]
async fn ensure_path_index_swallows_forbidden() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/v1/db/jaynotes/collections/notes/indexes"))
        .respond_with(
            ResponseTemplate::new(403).set_body_json(json!({ "error": "requires 'admin'" })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = logged_in(&server).await;
    client.ensure_path_index("notes").await; // must not panic or error
}

// ---------------------------------------------------------------------------
// SSE via a hand-rolled tokio TCP stub
// ---------------------------------------------------------------------------

/// A minimal HTTP/1.1 stub speaking just enough for login + one SSE subscribe:
/// reads a request, answers `/v1/auth/login` with JSON, and answers
/// `/subscribe` with a `text/event-stream` that emits `frames` then closes.
async fn spawn_sse_stub(frames: Vec<String>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let frames = frames.clone();
            tokio::spawn(async move {
                // Read until the header terminator (requests here have small,
                // fully-buffered bodies).
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        Err(_) => return,
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let first_line = req.lines().next().unwrap_or("");

                if first_line.contains("/v1/auth/login") {
                    let body = r#"{"access_token":"access-sse","token_type":"Bearer","expires_in":900,"csrf_token":"csrf-sse"}"#;
                    // `connection: close` so reqwest never tries to reuse this
                    // one-shot connection for the subscribe request.
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nset-cookie: tinylord_refresh=r1; Path=/v1/auth; HttpOnly\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.contains("/subscribe") {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                    // A keep-alive comment first (must be ignored), then frames.
                    let _ = sock.write_all(b": keep-alive\n\n").await;
                    for f in &frames {
                        let _ = sock.write_all(f.as_bytes()).await;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    // Leave briefly open, then close (client sees end-of-stream).
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
        }
    });

    format!("http://{addr}")
}

#[tokio::test]
async fn sse_subscribe_decodes_change_events_over_a_real_socket() {
    let frames = vec![
        // insert, update, delete for the notes collection — the §9 event shape.
        "id: 1\nevent: change\ndata: {\"seq\":1,\"collection\":\"notes\",\"op\":\"insert\",\"id\":\"01A\",\"doc\":{\"path\":\"a.md\",\"content\":\"v1\",\"mtime\":1}}\n\n".to_string(),
        "id: 2\nevent: change\ndata: {\"seq\":2,\"collection\":\"notes\",\"op\":\"update\",\"id\":\"01A\",\"doc\":{\"path\":\"a.md\",\"content\":\"v2\",\"mtime\":2}}\n\n".to_string(),
        "id: 3\nevent: change\ndata: {\"seq\":3,\"collection\":\"notes\",\"op\":\"delete\",\"id\":\"01A\",\"doc\":null}\n\n".to_string(),
        "event: resync\ndata: {}\n\n".to_string(),
    ];
    let base = spawn_sse_stub(frames).await;

    let client = TinyClient::login(&base, "jaynotes", "jay", "pw").await.unwrap();
    let mut resp = client.open_subscribe("notes", None).await.unwrap();

    let mut parser = SseParser::new();
    let mut events: Vec<ChangeEvent> = Vec::new();
    let mut resyncs = 0;
    while let Ok(Some(bytes)) = resp.chunk().await {
        for frame in parser.feed(&bytes) {
            match frame.event.as_str() {
                "change" => events.push(serde_json::from_str(&frame.data).unwrap()),
                "resync" => resyncs += 1,
                _ => {}
            }
        }
    }

    assert_eq!(events.len(), 3);
    assert_eq!(events[0].op, "insert");
    assert_eq!(events[0].doc.as_ref().unwrap()["content"], "v1");
    assert_eq!(events[1].op, "update");
    assert_eq!(events[2].op, "delete");
    assert!(events[2].doc.is_none());
    assert_eq!(resyncs, 1);
}

#[tokio::test]
async fn sse_subscribe_sends_last_event_id_header() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();

    tokio::spawn(async move {
        let mut tx = Some(tx);
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
            }
            let req = String::from_utf8_lossy(&buf).into_owned();
            if req.contains("/v1/auth/login") {
                let body = r#"{"access_token":"a","token_type":"Bearer","expires_in":900,"csrf_token":"c"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else if req.contains("/subscribe") {
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\n")
                    .await;
                if let Some(tx) = tx.take() {
                    let _ = tx.send(req);
                }
            }
        }
    });

    let client = TinyClient::login(&format!("http://{addr}"), "jaynotes", "jay", "pw")
        .await
        .unwrap();
    let _resp = client.open_subscribe("notes", Some(42)).await.unwrap();
    let req = rx.await.unwrap();
    assert!(
        req.to_lowercase().contains("last-event-id: 42"),
        "subscribe request must resume with Last-Event-ID; got:\n{req}"
    );
}

// ---------------------------------------------------------------------------
// Local store
// ---------------------------------------------------------------------------

fn remote<'a>(id: &'a str, path: &'a str, content: &'a str, ver: i64) -> Remote<'a> {
    Remote { id, path, content, ver }
}

#[test]
fn store_tracks_local_edits_until_acked() {
    let s = Store::open_in_memory();
    s.write(NOTES, "a.md", "one").unwrap();
    let r = s.get_by_path(NOTES, "a.md").unwrap().unwrap();
    assert!(r.dirty && r.ver == 0);

    // Edited again while the push was in flight: stays dirty after the ack.
    s.write(NOTES, "a.md", "two").unwrap();
    s.ack_push(&r, 10).unwrap();
    let r2 = s.get(NOTES, &r.id).unwrap().unwrap();
    assert_eq!((r2.ver, r2.base.as_str(), r2.dirty), (10, "one", true));

    s.ack_push(&r2, 11).unwrap();
    assert!(s.dirty().unwrap().is_empty());

    // Remote updates never clobber unpushed edits, and never go backwards.
    s.write(NOTES, "a.md", "mine").unwrap();
    assert!(s.apply_remote(NOTES, &remote(&r.id, "a.md", "theirs", 12)).unwrap().is_none());
    s.ack_push(&s.get(NOTES, &r.id).unwrap().unwrap(), 12).unwrap();
    assert!(s.apply_remote(NOTES, &remote(&r.id, "a.md", "old", 12)).unwrap().is_none());
    assert!(s.apply_remote(NOTES, &remote(&r.id, "b.md", "new", 13)).unwrap().is_some());
    let r3 = s.get(NOTES, &r.id).unwrap().unwrap();
    assert_eq!((r3.path.as_str(), r3.content.as_str(), r3.dirty), ("b.md", "new", false));
}

#[test]
fn store_delete_semantics() {
    let s = Store::open_in_memory();
    // Never synced → gone immediately.
    let id = s.insert(NOTES, "draft.md", "x", None).unwrap();
    s.delete(NOTES, &id).unwrap();
    assert!(s.get(NOTES, &id).unwrap().is_none());

    // Synced → hidden but queued for the server delete.
    s.apply_remote(NOTES, &remote("s1", "kept.md", "x", 5)).unwrap();
    s.delete(NOTES, "s1").unwrap();
    assert!(!s.exists(NOTES, "kept.md"));
    assert!(s.dirty().unwrap()[0].deleted);
    s.ack_delete(NOTES, "s1").unwrap();
    assert!(s.get(NOTES, "s1").unwrap().is_none());

    // A server delete loses to an unpushed local edit.
    s.apply_remote(NOTES, &remote("s2", "e.md", "x", 5)).unwrap();
    s.write(NOTES, "e.md", "edited").unwrap();
    assert_eq!(s.apply_remote_delete(NOTES, "s2").unwrap(), None);
    assert!(s.exists(NOTES, "e.md"));
}

#[test]
fn store_under_matches_prefix_literally() {
    let s = Store::open_in_memory();
    for p in ["a_b/x.md", "a_b.md", "aXb/y.md", "a_b/sub/z.md"] {
        s.write(NOTES, p, "").unwrap();
    }
    let mut got: Vec<String> = s.under(NOTES, "a_b").unwrap().into_iter().map(|r| r.path).collect();
    got.sort();
    assert_eq!(got, vec!["a_b/sub/z.md", "a_b/x.md"]);
}

#[test]
fn collisions_rename_the_higher_id_deterministically() {
    let s = Store::open_in_memory();
    s.apply_remote(NOTES, &remote("aaaa1111", "Untitled.md", "A", 1)).unwrap();
    s.apply_remote(NOTES, &remote("bbbb2222", "Untitled.md", "B", 1)).unwrap();
    let renamed = s.fix_collisions(NOTES).unwrap();
    assert_eq!(renamed, vec![("Untitled.md".to_string(), "Untitled (2222).md".to_string())]);
    assert_eq!(s.get_by_path(NOTES, "Untitled.md").unwrap().unwrap().id, "aaaa1111");
    assert!(s.get(NOTES, "bbbb2222").unwrap().unwrap().dirty, "rename gets pushed");
    assert!(s.fix_collisions(NOTES).unwrap().is_empty());
    assert_eq!(with_suffix("dir/a.b.md", " (x)"), "dir/a.b (x).md");
    assert_eq!(with_suffix("noext", " (x)"), "noext (x)");
}

#[test]
fn doc_ids_are_unique() {
    let ids: HashSet<String> = (0..1000).map(|_| store::new_doc_id()).collect();
    assert_eq!(ids.len(), 1000);
}

// ---------------------------------------------------------------------------
// Push + merge against wiremock
// ---------------------------------------------------------------------------

fn mem_index() -> Arc<Mutex<Option<crate::index::Index>>> {
    let idx = crate::index::Index::from_conn(
        Connection::open_in_memory().unwrap(),
        std::path::Path::new("/tmp"),
    )
    .unwrap();
    Arc::new(Mutex::new(Some(idx)))
}

fn shared(store: Store) -> Shared {
    let noop: Emit = Arc::new(|_, _| {});
    Shared::new(Arc::new(store), mem_index(), noop, "v1")
}

fn stale(id: &str, ver: i64, path_: &str, content: &str) -> ResponseTemplate {
    ResponseTemplate::new(412).set_body_json(json!({
        "error": { "code": "precondition_failed", "message": "stale", "detail": {
            "current": { "id": id, "created_at": 1, "updated_at": ver,
                         "doc": { "path": path_, "content": content } } } }
    }))
}

fn done(id: &str, ver: i64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": id, "created_at": 1, "updated_at": ver, "doc": {}
    }))
}

#[tokio::test]
async fn push_merges_a_refused_edit_and_retries() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    let url = "/v1/db/jaynotes/collections/notes/documents/n1";
    // Our base is v5; the server moved to v7 with an edit to another line.
    Mock::given(method("PUT"))
        .and(path(url))
        .and(header("if-match", "5"))
        .respond_with(stale("n1", 7, "a.md", "one\ntwo\nTHREE\n"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(url))
        .and(header("if-match", "7"))
        .and(body_partial_json(json!({ "content": "ONE\ntwo\nTHREE\n" })))
        .respond_with(done("n1", 8))
        .expect(1)
        .mount(&server)
        .await;

    let store = Store::open_in_memory();
    store.apply_remote(NOTES, &remote("n1", "a.md", "one\ntwo\nthree\n", 5)).unwrap();
    store.write(NOTES, "a.md", "ONE\ntwo\nthree\n").unwrap();
    let sh = shared(store);
    sync::push(&sh, &logged_in(&server).await).await.unwrap();

    let r = sh.store.get(NOTES, "n1").unwrap().unwrap();
    assert_eq!((r.content.as_str(), r.ver, r.dirty), ("ONE\ntwo\nTHREE\n", 8, false));
}

#[tokio::test]
async fn push_skips_a_rejected_row_and_sends_the_rest() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    Mock::given(method("PUT"))
        .and(body_partial_json(json!({ "path": "big.md" })))
        .respond_with(ResponseTemplate::new(413).set_body_json(json!({ "error": "too large" })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(body_partial_json(json!({ "path": "ok.md" })))
        .respond_with(done("x", 3))
        .expect(1)
        .mount(&server)
        .await;

    let store = Store::open_in_memory();
    store.write(NOTES, "big.md", "huge").unwrap();
    store.write(NOTES, "ok.md", "fine").unwrap();
    let sh = shared(store);
    sync::push(&sh, &logged_in(&server).await).await.unwrap();
    let left: Vec<String> = sh.store.dirty().unwrap().into_iter().map(|r| r.path).collect();
    assert_eq!(left, vec!["big.md"], "rejected row stays queued, the other synced");
}

#[tokio::test]
async fn push_conflict_keeps_ours_and_saves_theirs_as_a_copy() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;
    let url = "/v1/db/jaynotes/collections/notes/documents/n1";
    Mock::given(method("PUT"))
        .and(path(url))
        .and(header("if-match", "5"))
        .respond_with(stale("n1", 7, "a.md", "theirs\n"))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(url))
        .and(header("if-match", "7"))
        .and(body_partial_json(json!({ "content": "ours\n" })))
        .respond_with(done("n1", 8))
        .expect(1)
        .mount(&server)
        .await;
    // The conflict copy is a brand-new document.
    Mock::given(method("PUT"))
        .and(path_regex(r"^/v1/db/jaynotes/collections/notes/documents/[0-9a-f]+$"))
        .and(header("if-none-match", "*"))
        .and(body_partial_json(json!({ "content": "theirs\n" })))
        .respond_with(done("copy", 9))
        .expect(1)
        .mount(&server)
        .await;

    let store = Store::open_in_memory();
    store.apply_remote(NOTES, &remote("n1", "a.md", "base\n", 5)).unwrap();
    store.write(NOTES, "a.md", "ours\n").unwrap();
    let sh = shared(store);
    sync::push(&sh, &logged_in(&server).await).await.unwrap();

    assert_eq!(sh.store.get_by_path(NOTES, "a.md").unwrap().unwrap().content, "ours\n");
    let notes = sh.store.notes(NOTES).unwrap();
    let copy = notes.iter().find(|(p, _)| p.starts_with("a (conflict ")).expect("conflict copy");
    assert_eq!(copy.1, "theirs\n");
    assert!(sh.store.dirty().unwrap().is_empty(), "both pushed");
}

// ---------------------------------------------------------------------------
// Cross-vault transfer INTO a tinylord destination
// ---------------------------------------------------------------------------

use crate::providers::plain::PlainHandle;
use crate::transfer::transfer_core;

/// A tinylord destination `Vault` pointing at `url` (username in config, as it
/// is stored at creation — the transfer unlock only supplies the password).
fn tinylord_vault(url: &str) -> Vault {
    let mut config = serde_json::Map::new();
    config.insert("database".into(), json!("jaynotes"));
    config.insert("username".into(), json!("jay"));
    Vault {
        id: "dest-tl".into(),
        name: "Dest server".into(),
        path: url.to_string(),
        kind: VaultKind::Tinylord,
        config,
    }
}

fn transfer_temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "jaynotes-tl-xfer-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Regression for the "Creating…" hang: a sign-in against an unreachable
/// server from **inside an async runtime** (as the async Tauri commands call
/// it) must return a clean `Err`, not panic dropping the inner runtime.
#[tokio::test(flavor = "multi_thread")]
async fn sign_in_errors_without_panicking_in_async_context() {
    let vault = tinylord_vault("http://127.0.0.1:1");
    let sessions = TinyLordSessions::default();
    let err = unlock_session_only(&sessions, &vault, "jay", "pw", false).unwrap_err();
    assert!(err.contains("unreachable"), "expected a network error, got: {err}");
    assert!(!sessions.is_unlocked("dest-tl"));
}

/// plain → tinylord: the transfer writes into the destination's local store,
/// and dropping the handle uploads the note and its attachment as new
/// documents (`If-None-Match: *`). The source note is trashed.
#[tokio::test]
async fn transfer_plain_to_tinylord_creates_docs_and_trashes_source() {
    let server = MockServer::start().await;
    login_mock().mount(&server).await;

    let png_bytes = vec![0x89u8, b'P', b'N', b'G', 1, 0x0a];
    Mock::given(method("PUT"))
        .and(path_regex(r"^/v1/db/jaynotes/collections/attachments/documents/[0-9a-f]+$"))
        .and(header("if-none-match", "*"))
        .and(body_partial_json(
            json!({ "path": "attachments/img.png", "bytes_b64": base64_encode(&png_bytes) }),
        ))
        .respond_with(done("att1", 5))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex(r"^/v1/db/jaynotes/collections/notes/documents/[0-9a-f]+$"))
        .and(header("if-none-match", "*"))
        .and(body_partial_json(json!({
            "path": "secret.md",
            "title": "secret",
            "content": "# Passwords\n\n![shot](attachments/img.png)\n"
        })))
        .respond_with(done("note1", 6))
        .expect(1)
        .mount(&server)
        .await;

    let src = transfer_temp_dir("happy");
    std::fs::write(src.join("secret.md"), "# Passwords\n\n![shot](attachments/img.png)\n").unwrap();
    std::fs::create_dir_all(src.join("attachments")).unwrap();
    std::fs::write(src.join("attachments/img.png"), &png_bytes).unwrap();

    let vault = tinylord_vault(&server.uri());
    let src2 = src.clone();
    let rel = tokio::task::spawn_blocking(move || {
        let dest = secondary_handle(&vault, Arc::new(Store::open_in_memory()), "pw").unwrap();
        let source = PlainHandle::new(&src2.canonicalize().unwrap());
        transfer_core(&source, &AppState::default(), &dest, "secret.md", "")
        // `dest` drops here and pushes.
    })
    .await
    .unwrap()
    .unwrap();

    assert_eq!(rel, "secret.md");
    assert!(!src.join("secret.md").is_file(), "source note trashed");
    assert!(src.join("attachments/img.png").is_file(), "source attachment kept");
    std::fs::remove_dir_all(&src).ok();
    // `.expect(1)` on both document mocks is verified when `server` drops.
}

/// A name clash in the destination aborts the transfer before any mutation.
#[tokio::test]
async fn transfer_collision_keeps_source() {
    let src = transfer_temp_dir("coll");
    std::fs::write(src.join("note.md"), "source body\n").unwrap();

    // Unreachable server: the collision is decided locally, nothing uploads.
    let vault = tinylord_vault("http://127.0.0.1:1");
    let store = Store::open_in_memory();
    store.write(NOTES, "note.md", "theirs").unwrap();
    let src2 = src.clone();
    let err = tokio::task::spawn_blocking(move || {
        let dest = secondary_handle(&vault, Arc::new(store), "pw").unwrap();
        let source = PlainHandle::new(&src2.canonicalize().unwrap());
        transfer_core(&source, &AppState::default(), &dest, "note.md", "")
    })
    .await
    .unwrap()
    .unwrap_err();

    assert!(err.contains("already exists"), "got: {err}");
    assert!(src.join("note.md").is_file(), "source note untouched on collision");
    std::fs::remove_dir_all(&src).ok();
}

// ---------------------------------------------------------------------------
// Two devices against the REAL TinyLord binary (opt-in)
// ---------------------------------------------------------------------------

/// Two devices syncing through a real TinyLord server: create → download,
/// separate offline edits merge cleanly, same-line edits produce a conflict
/// copy, and a delete propagates.
///
/// Ignored by default because it builds and runs an external server binary
/// (needs If-Match support). Run with:
///
/// ```sh
/// TINYLORD_REPO=/path/to/TinyLord cargo test tinylord_real -- --ignored --nocapture
/// ```
#[tokio::test]
#[ignore = "runs a real TinyLord server; see doc comment"]
async fn tinylord_real_two_devices_merge() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    let repo = std::env::var("TINYLORD_REPO")
        .unwrap_or_else(|_| "/Volumes/WorkDrive/Hot/Jason3/TinyLord".into());

    struct Guard(Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let status = Command::new("cargo").args(["build"]).current_dir(&repo).status().unwrap();
    assert!(status.success(), "TinyLord build failed");
    let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| format!("{repo}/target"));
    let binary = format!("{target}/debug/tinylord");

    let dir = std::env::temp_dir().join(format!("jaynotes-tl-2dev-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config_path = dir.join("tinylord.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nbind = \"127.0.0.1:{port}\"\ndata_dir = \"{d}/data\"\nsnapshot_dir = \"{d}/snapshots\"\n\n\
             [auth]\npublic_registration = true\nsecure_cookies = false\n\n\
             [encryption]\nenabled = true\nkey_source = \"key_file\"\nkey_file = \"{d}/tinylord.key\"\n",
            d = dir.display()
        ),
    )
    .unwrap();
    let cfg = config_path.to_str().unwrap();
    assert!(Command::new(&binary)
        .args(["--config", cfg, "keygen", "--out"])
        .arg(dir.join("tinylord.key"))
        .status()
        .unwrap()
        .success());
    let mut child = Command::new(&binary)
        .args(["--config", cfg, "serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let _guard = Guard(child);
    let admin = BufReader::new(stdout)
        .lines()
        .map_while(Result::ok)
        .map(|l| l.trim().to_string())
        .find(|t| t.len() > 20 && !t.contains(' ') && !t.contains('='))
        .expect("bootstrap admin token printed");

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    for i in 0.. {
        if http.get(format!("{base}/health")).send().await.is_ok_and(|r| r.status().is_success()) {
            break;
        }
        assert!(i < 100, "server never became healthy");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let auth = format!("Bearer {admin}");
    let r = http.post(format!("{base}/v1/admin/databases")).header("authorization", &auth)
        .json(&json!({ "name": "jaynotes" })).send().await.unwrap();
    assert!(r.status().is_success());
    let tokens: serde_json::Value = http.post(format!("{base}/v1/auth/register"))
        .json(&json!({ "username": "jay", "password": "integration-password" }))
        .send().await.unwrap().json().await.unwrap();
    let me: serde_json::Value = http.get(format!("{base}/v1/auth/me"))
        .header("authorization", format!("Bearer {}", tokens["access_token"].as_str().unwrap()))
        .send().await.unwrap().json().await.unwrap();
    let r = http.post(format!("{base}/v1/admin/grants")).header("authorization", &auth)
        .json(&json!({ "principal_id": me["id"], "database": "jaynotes", "role": "write" }))
        .send().await.unwrap();
    assert!(r.status().is_success());

    let login = || TinyClient::login(&base, "jaynotes", "jay", "integration-password");
    let (ca, cb) = (login().await.unwrap(), login().await.unwrap());
    let (a, b) = (shared(Store::open_in_memory()), shared(Store::open_in_memory()));
    let content = |sh: &Shared, p: &str| sh.store.get_by_path(NOTES, p).unwrap().map(|r| r.content);

    // A creates; B downloads it.
    a.store.write(NOTES, "n.md", "one\ntwo\nthree\n").unwrap();
    sync::push(&a, &ca).await.unwrap();
    sync::reconcile(&b, &cb).await.unwrap();
    assert_eq!(content(&b, "n.md").as_deref(), Some("one\ntwo\nthree\n"));

    // Separate lines edited "offline" on both → clean merge everywhere.
    a.store.write(NOTES, "n.md", "ONE\ntwo\nthree\n").unwrap();
    b.store.write(NOTES, "n.md", "one\ntwo\nTHREE\n").unwrap();
    sync::push(&a, &ca).await.unwrap();
    sync::push(&b, &cb).await.unwrap(); // refused, merged, re-pushed
    sync::reconcile(&a, &ca).await.unwrap();
    assert_eq!(content(&a, "n.md").as_deref(), Some("ONE\ntwo\nTHREE\n"));
    assert_eq!(content(&b, "n.md").as_deref(), Some("ONE\ntwo\nTHREE\n"));

    // Same line on both → B keeps its text, A's lands as a conflict copy.
    a.store.write(NOTES, "n.md", "ONE\nfrom a\nTHREE\n").unwrap();
    b.store.write(NOTES, "n.md", "ONE\nfrom b\nTHREE\n").unwrap();
    sync::push(&a, &ca).await.unwrap();
    sync::push(&b, &cb).await.unwrap();
    sync::reconcile(&a, &ca).await.unwrap();
    assert_eq!(content(&a, "n.md").as_deref(), Some("ONE\nfrom b\nTHREE\n"));
    let copies: Vec<_> = a.store.notes(NOTES).unwrap().into_iter()
        .filter(|(p, _)| p.starts_with("n (conflict ")).collect();
    assert_eq!(copies.len(), 1, "one conflict copy");
    assert_eq!(copies[0].1, "ONE\nfrom a\nTHREE\n");

    // A delete propagates.
    let id = a.store.get_by_path(NOTES, "n.md").unwrap().unwrap().id;
    a.store.delete(NOTES, &id).unwrap();
    sync::push(&a, &ca).await.unwrap();
    sync::reconcile(&b, &cb).await.unwrap();
    assert!(content(&b, "n.md").is_none());

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn wake_skips_the_reconnect_backoff() {
    // Login keeps failing (503), so the engine sits in its doubling backoff.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/auth/login"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let sh = Arc::new(shared(Store::open_in_memory()));
    let creds = sync::Creds {
        base: server.uri(),
        db: "jaynotes".into(),
        username: "jay".into(),
        password: zeroize::Zeroizing::new("pw".into()),
    };
    let engine = tokio::spawn(sync::run(sh.clone(), creds));
    let logins = || async { server.received_requests().await.unwrap().len() };

    // Attempts at t=0 and t=1s; the next is due at t=3s.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(logins().await, 2);
    sh.wake.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(logins().await, 3, "wake should retry at once");
    engine.abort();
}
