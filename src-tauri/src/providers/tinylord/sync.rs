//! The sync engine: keeps the local [`Store`] and the TinyLord server in step.
//!
//! One background task per open vault:
//!
//! 1. **Sign in** with the remembered password. Unreachable → status `offline`,
//!    retry with backoff (the vault keeps working from the local copy). Password
//!    rejected → status `signin` and the engine stops until the user signs in.
//! 2. **Open the live streams** (one SSE subscription per collection), then
//!    **reconcile**: list every server document's version and download only what
//!    changed since this device last saw it; drop what the server deleted.
//! 3. **Push** local changes. Every write carries `If-Match: <ver>` (or
//!    `If-None-Match: *` for a new document), so the server refuses it if
//!    another device got there first. A refusal returns the server's copy and we
//!    three-way merge (base = last synced text). Clean merge → push the result;
//!    same lines changed on both sides → keep ours at the path and save theirs
//!    as `name (conflict <date>).md`. Nothing is ever silently overwritten.
//! 4. **Stay live**: apply stream events as they arrive, push whenever the
//!    handle kicks us (and every 30 s as a retry net). A dropped stream or failed
//!    request → back to step 1.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use super::client::{ChangeEvent, DocEnvelope, Guard, Guarded, SseParser, TinyClient, TinyError};
use super::store::{with_suffix, Remote, Row, Store};
use super::{base64_encode, doc_content, doc_path, note_doc, now_ms, ATTACHMENTS, FOLDERS, NOTES};
use crate::index::{self, Index};

pub const COLLS: [&str; 3] = [NOTES, FOLDERS, ATTACHMENTS];

/// Event sink (`app.emit` in the app, a recorder in tests).
pub type Emit = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

/// Login details the engine re-uses on every reconnect.
pub struct Creds {
    pub base: String,
    pub db: String,
    pub username: String,
    pub password: Zeroizing<String>,
}

impl Creds {
    pub async fn login(&self) -> Result<TinyClient, TinyError> {
        TinyClient::login(&self.base, &self.db, &self.username, &self.password).await
    }
}

/// State shared by the handle (local edits) and the engine (sync).
pub struct Shared {
    pub store: Arc<Store>,
    pub index: Arc<Mutex<Option<Index>>>,
    /// The signed-in client while online (lazy attachment downloads use it).
    pub client: Mutex<Option<Arc<TinyClient>>>,
    /// Poked by every local edit so the engine pushes promptly.
    pub kick: Notify,
    /// Poked when the app returns to the foreground: drop the (possibly dead)
    /// connection and reconnect now, skipping any backoff wait.
    pub wake: Notify,
    pub emit: Emit,
    pub vault_id: String,
    status: Mutex<&'static str>,
}

impl Shared {
    pub fn new(store: Arc<Store>, index: Arc<Mutex<Option<Index>>>, emit: Emit, vault_id: &str) -> Self {
        Shared {
            store,
            index,
            client: Mutex::new(None),
            kick: Notify::new(),
            wake: Notify::new(),
            emit,
            vault_id: vault_id.to_string(),
            status: Mutex::new("offline"),
        }
    }

    /// Reports `connected` / `offline` / `signin` to the UI on change.
    fn set_status(&self, status: &'static str) {
        let mut cur = self.status.lock().unwrap();
        if *cur != status {
            *cur = status;
            (self.emit)(
                "tinylord-connection",
                serde_json::json!({ "vaultId": self.vault_id, "status": status }),
            );
        }
    }

    fn changed(&self, paths: Vec<String>) {
        if !paths.is_empty() {
            (self.emit)("vault-changed", serde_json::json!({ "paths": paths }));
        }
    }

    fn with_index(&self, f: impl FnOnce(&Index)) {
        if let Ok(guard) = self.index.lock() {
            if let Some(idx) = guard.as_ref() {
                f(idx);
            }
        }
    }

    pub fn index_upsert(&self, rel: &str, content: &str) {
        if !index::rel_is_hidden(rel) {
            self.with_index(|i| {
                let _ = i.index_file(rel, content);
            });
        }
    }

    pub fn index_remove(&self, rel: &str) {
        self.with_index(|i| {
            let _ = i.remove_file(rel);
        });
    }

    /// Makes the search index match the local store exactly.
    pub fn rebuild_index(&self) -> Result<usize, String> {
        let notes = self.store.notes(NOTES)?;
        let live: HashSet<&str> = notes.iter().map(|(p, _)| p.as_str()).collect();
        self.with_index(|i| {
            for n in i.list_notes().unwrap_or_default() {
                if !live.contains(n.path.as_str()) {
                    let _ = i.remove_file(&n.path);
                }
            }
        });
        for (path, content) in &notes {
            self.index_upsert(path, content);
        }
        Ok(notes.len())
    }

    /// Mirrors a note's new state into the index; returns the touched paths.
    fn note_changed(&self, old_path: Option<&str>, path: &str, content: &str) -> Vec<String> {
        let mut paths = vec![path.to_string()];
        if let Some(old) = old_path.filter(|o| *o != path) {
            self.index_remove(old);
            paths.push(old.to_string());
        }
        self.index_upsert(path, content);
        paths
    }

    fn apply_collisions(&self, coll: &str) -> Result<Vec<String>, String> {
        let mut paths = Vec::new();
        for (old, new) in self.store.fix_collisions(coll)? {
            if coll == NOTES {
                if let Some(r) = self.store.get_by_path(NOTES, &new)? {
                    paths.extend(self.note_changed(Some(&old), &new, &r.content));
                }
            } else {
                paths.extend([old, new]);
            }
        }
        if !paths.is_empty() {
            self.kick.notify_one();
        }
        Ok(paths)
    }
}

fn local(e: String) -> TinyError {
    TinyError::Api { status: 0, message: e }
}

// ---------------------------------------------------------------------------
// Engine loop
// ---------------------------------------------------------------------------

/// Runs until the handle is dropped (its runtime shuts down) or the password is
/// rejected.
pub async fn run(sh: Arc<Shared>, creds: Creds) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match creds.login().await {
            Ok(client) => {
                let client = Arc::new(client);
                *sh.client.lock().unwrap() = Some(client.clone());
                let result = session(&sh, &client, &mut backoff).await;
                *sh.client.lock().unwrap() = None;
                if let Err(TinyError::Auth(_)) = result {
                    sh.set_status("signin");
                    return;
                }
                // Anything else (network, expired session, server error): the
                // local copy keeps working; sign in again after a pause.
            }
            Err(TinyError::Auth(_)) => {
                sh.set_status("signin");
                return;
            }
            Err(_) => {}
        }
        sh.set_status("offline");
        tokio::select! {
            _ = tokio::time::sleep(backoff) => backoff = (backoff * 2).min(Duration::from_secs(30)),
            _ = sh.wake.notified() => backoff = Duration::from_secs(1),
        }
    }
}

enum Msg {
    Up,
    Down(TinyError),
    Change(&'static str, ChangeEvent),
    Resync,
}

/// Aborts the stream tasks when a session ends, however it ends.
struct Streams(Vec<JoinHandle<()>>);
impl Drop for Streams {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}

async fn session(sh: &Arc<Shared>, c: &Arc<TinyClient>, backoff: &mut Duration) -> Result<(), TinyError> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _streams = Streams(
        COLLS
            .iter()
            .map(|coll| tokio::spawn(stream(c.clone(), coll, tx.clone())))
            .collect(),
    );
    drop(tx);

    // Reconcile only once every stream is live, so nothing that happens after
    // the listing can slip past both. Events before that are covered by it.
    let mut up = 0;
    while up < COLLS.len() {
        let msg = tokio::select! {
            m = rx.recv() => m,
            _ = sh.wake.notified() => return Err(TinyError::Network("app resumed".into())),
        };
        match msg {
            Some(Msg::Up) => up += 1,
            Some(Msg::Down(e)) => return Err(e),
            None => return Err(TinyError::Network("stream closed".into())),
            Some(_) => {}
        }
    }
    reconcile(sh, c).await?;
    sh.store.mark_synced().map_err(local)?;
    push(sh, c).await?;
    sh.set_status("connected");
    *backoff = Duration::from_secs(1);

    loop {
        tokio::select! {
            _ = sh.kick.notified() => push(sh, c).await?,
            _ = sh.wake.notified() => return Err(TinyError::Network("app resumed".into())),
            _ = tokio::time::sleep(Duration::from_secs(30)) => push(sh, c).await?,
            msg = rx.recv() => match msg {
                Some(Msg::Change(coll, ev)) => pull(sh, c, coll, ev).await?,
                Some(Msg::Resync) => reconcile(sh, c).await?,
                Some(Msg::Up) => {}
                Some(Msg::Down(e)) => return Err(e),
                None => return Err(TinyError::Network("stream closed".into())),
            },
        }
    }
}

/// One collection's SSE subscription, forwarded as [`Msg`]s.
async fn stream(c: Arc<TinyClient>, coll: &'static str, tx: mpsc::UnboundedSender<Msg>) {
    let mut resp = match c.open_subscribe(coll, None).await {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.send(Msg::Down(e));
            return;
        }
    };
    let _ = tx.send(Msg::Up);
    let mut parser = SseParser::new();
    // The server sends a keep-alive every 15s, so a silent minute means the
    // connection died without a FIN (phone slept, Wi-Fi to cellular): reconnect.
    while let Ok(Ok(Some(bytes))) =
        tokio::time::timeout(Duration::from_secs(60), resp.chunk()).await
    {
        for frame in parser.feed(&bytes) {
            let msg = match frame.event.as_str() {
                "resync" => Msg::Resync,
                "change" => match serde_json::from_str(&frame.data) {
                    Ok(ev) => Msg::Change(coll, ev),
                    Err(_) => continue,
                },
                _ => continue,
            };
            if tx.send(msg).is_err() {
                return;
            }
        }
    }
    let _ = tx.send(Msg::Down(TinyError::Network("stream closed".into())));
}

// ---------------------------------------------------------------------------
// Pull side
// ---------------------------------------------------------------------------

fn remote_of(env: &DocEnvelope, coll: &str) -> (String, String) {
    let path = doc_path(&env.doc).unwrap_or_default();
    let content = if coll == NOTES { doc_content(&env.doc) } else { String::new() };
    (path, content)
}

/// Stores a server document; returns the paths whose view changed.
fn apply(sh: &Shared, coll: &str, env: &DocEnvelope) -> Result<Vec<String>, TinyError> {
    let (path, content) = remote_of(env, coll);
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let rm = Remote { id: &env.id, path: &path, content: &content, ver: env.updated_at };
    let Some(old) = sh.store.apply_remote(coll, &rm).map_err(local)? else {
        return Ok(Vec::new());
    };
    Ok(match coll {
        NOTES => sh.note_changed(old.as_deref(), &path, &content),
        _ => [Some(path), old].into_iter().flatten().collect(),
    })
}

fn apply_delete(sh: &Shared, coll: &str, id: &str) -> Result<Vec<String>, TinyError> {
    let gone = sh.store.apply_remote_delete(coll, id).map_err(local)?;
    if let (NOTES, Some(p)) = (coll, &gone) {
        sh.index_remove(p);
    }
    Ok(gone.into_iter().collect())
}

/// Full comparison with the server: download changed documents, drop deleted
/// ones. Transfers content only for documents whose version moved.
pub async fn reconcile(sh: &Shared, c: &TinyClient) -> Result<(), TinyError> {
    let mut changed = Vec::new();
    for coll in COLLS {
        let remote = c.query_versions(coll).await?;
        let mine: HashMap<String, (i64, bool)> = sh
            .store
            .versions(coll)
            .map_err(local)?
            .into_iter()
            .map(|(id, ver, dirty)| (id, (ver, dirty)))
            .collect();
        let stale: Vec<&DocEnvelope> = remote
            .iter()
            .filter(|e| match mine.get(&e.id) {
                None => true,
                Some(&(ver, dirty)) => !dirty && ver < e.updated_at,
            })
            .collect();

        if coll == ATTACHMENTS {
            // Metadata only; bytes download when first opened.
            for env in &stale {
                changed.extend(apply(sh, coll, env)?);
            }
        } else if stale.len() > 20 {
            let want: HashSet<&str> = stale.iter().map(|e| e.id.as_str()).collect();
            for env in c.query_all(coll, None).await? {
                if want.contains(env.id.as_str()) {
                    changed.extend(apply(sh, coll, &env)?);
                }
            }
        } else {
            for env in &stale {
                if let Some(full) = c.get_doc(coll, &env.id).await? {
                    changed.extend(apply(sh, coll, &full)?);
                }
            }
        }

        let on_server: HashSet<&str> = remote.iter().map(|e| e.id.as_str()).collect();
        for (id, (ver, _)) in &mine {
            if *ver > 0 && !on_server.contains(id.as_str()) {
                changed.extend(apply_delete(sh, coll, id)?);
            }
        }
        changed.extend(sh.apply_collisions(coll).map_err(local)?);
    }
    sh.changed(changed);
    Ok(())
}

/// Applies one live change event.
async fn pull(sh: &Shared, c: &TinyClient, coll: &str, ev: ChangeEvent) -> Result<(), TinyError> {
    let paths = if ev.op == "delete" {
        apply_delete(sh, coll, &ev.id)?
    } else {
        let row = sh.store.get(coll, &ev.id).map_err(local)?;
        let doc = ev.doc.as_ref();
        let echo = row.as_ref().is_some_and(|r| {
            r.dirty // unpushed edits: the push merges, nothing to pull
                || (doc.and_then(doc_path).as_deref() == Some(r.path.as_str())
                    && (coll != NOTES || doc.map(doc_content).as_deref() == Some(r.content.as_str())))
        });
        if echo {
            return Ok(());
        }
        // The event carries no version, so fetch the envelope (and with it the
        // latest state, which may already be newer than this event).
        match c.get_doc(coll, &ev.id).await? {
            Some(env) => apply(sh, coll, &env)?,
            None => apply_delete(sh, coll, &ev.id)?,
        }
    };
    let mut paths = paths;
    paths.extend(sh.apply_collisions(coll).map_err(local)?);
    sh.changed(paths);
    Ok(())
}

// ---------------------------------------------------------------------------
// Push side
// ---------------------------------------------------------------------------

/// Sends every dirty row. A refused write is merged and retried on the next
/// pass (bounded, then left for the next kick or the 30 s retry). A row the
/// server rejects outright (e.g. 413 too large) stays queued locally without
/// blocking everyone else's changes.
pub async fn push(sh: &Shared, c: &TinyClient) -> Result<(), TinyError> {
    for _ in 0..3 {
        let rows = sh.store.dirty().map_err(local)?;
        let mut again = false;
        for r in &rows {
            match push_row(sh, c, r).await {
                Ok(more) => again |= more,
                Err(TinyError::Api { status, .. })
                    if (400..500).contains(&status) && status != 408 && status != 429 => {}
                Err(e) => return Err(e),
            }
        }
        if !again {
            break;
        }
    }
    Ok(())
}

fn row_doc(sh: &Shared, r: &Row) -> Result<Option<serde_json::Value>, TinyError> {
    Ok(Some(match r.coll.as_str() {
        NOTES => note_doc(&r.path, &r.content),
        ATTACHMENTS => {
            let Some(bytes) = sh.store.bytes(ATTACHMENTS, &r.id).map_err(local)? else {
                return Ok(None); // nothing to upload (should not happen)
            };
            serde_json::json!({ "path": r.path, "bytes_b64": base64_encode(&bytes), "mtime": now_ms() })
        }
        _ => serde_json::json!({ "path": r.path }),
    }))
}

/// Pushes one row; returns true if it needs another pass.
async fn push_row(sh: &Shared, c: &TinyClient, r: &Row) -> Result<bool, TinyError> {
    if r.deleted {
        match c.delete_guarded(&r.coll, &r.id, r.ver).await? {
            Guarded::Done(()) => sh.store.ack_delete(&r.coll, &r.id).map_err(local)?,
            // Edited elsewhere after we last synced: the edit wins, restore it.
            Guarded::Stale(Some(cur)) => {
                let (path, content) = remote_of(&cur, &r.coll);
                let rm = Remote { id: &cur.id, path: &path, content: &content, ver: cur.updated_at };
                sh.store.force_remote(&r.coll, &rm).map_err(local)?;
                if r.coll == NOTES {
                    sh.changed(sh.note_changed(None, &path, &content));
                } else {
                    sh.changed(vec![path]);
                }
            }
            Guarded::Stale(None) => sh.store.ack_delete(&r.coll, &r.id).map_err(local)?,
        }
        return Ok(false);
    }
    let Some(doc) = row_doc(sh, r)? else {
        return Ok(false);
    };
    let guard = if r.ver == 0 { Guard::Absent } else { Guard::Match(r.ver) };
    match c.put_guarded(&r.coll, &r.id, &doc, guard).await? {
        Guarded::Done(env) => {
            sh.store.ack_push(r, env.updated_at).map_err(local)?;
            Ok(false)
        }
        // Deleted on the server while we edited: re-create it.
        Guarded::Stale(None) => {
            sh.store.rebase(r, &r.content, &r.path, None).map_err(local)?;
            Ok(true)
        }
        Guarded::Stale(Some(cur)) => {
            resolve(sh, r, &cur)?;
            Ok(true)
        }
    }
}

/// Merges our refused row with the server's current copy.
fn resolve(sh: &Shared, r: &Row, cur: &DocEnvelope) -> Result<(), TinyError> {
    let (their_path, theirs) = remote_of(cur, &r.coll);
    let rm = Remote { id: &cur.id, path: &their_path, content: &theirs, ver: cur.updated_at };
    // A rename on only one side wins; both renamed → ours.
    let path = if r.ver > 0 && r.path == r.base_path && !their_path.is_empty() {
        their_path.clone()
    } else {
        r.path.clone()
    };
    if r.coll != NOTES {
        return sh.store.rebase(r, &r.content, &path, Some(&rm)).map_err(local);
    }
    let base = if r.ver == 0 { "" } else { r.base.as_str() };
    match diffy::merge(base, &r.content, &theirs) {
        Ok(merged) => {
            sh.store.rebase(r, &merged, &path, Some(&rm)).map_err(local)?;
            if merged != r.content || path != r.path {
                sh.changed(sh.note_changed(Some(&r.path), &path, &merged));
            }
        }
        Err(_) => {
            // Same lines changed on both sides: keep ours, save theirs beside it.
            sh.store.rebase(r, &r.content, &path, Some(&rm)).map_err(local)?;
            let copy = conflict_path(&sh.store, &path);
            sh.store.insert(NOTES, &copy, &theirs, None).map_err(local)?;
            let mut paths = sh.note_changed(Some(&r.path), &path, &r.content);
            paths.extend(sh.note_changed(None, &copy, &theirs));
            sh.changed(paths);
        }
    }
    Ok(())
}

/// `Note.md` → `Note (conflict 2026-11-13 1645).md`, numbered if taken.
fn conflict_path(store: &Store, path: &str) -> String {
    let stamp = utc_stamp(now_ms() / 1000);
    let first = with_suffix(path, &format!(" (conflict {stamp})"));
    let mut cand = first.clone();
    let mut n = 2;
    while store.exists(NOTES, &cand) {
        cand = with_suffix(path, &format!(" (conflict {stamp} {n})"));
        n += 1;
    }
    cand
}

/// `YYYY-MM-DD HHMM` (UTC) without a date crate (civil-from-days).
fn utc_stamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}{:02}", rem / 3600, rem % 3600 / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamp_formats_known_instants() {
        assert_eq!(utc_stamp(0), "1970-01-01 0000");
        assert_eq!(utc_stamp(1_794_595_500), "2026-11-13 1845");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29 0000");
    }

    #[test]
    fn merge_of_separate_edits_is_clean() {
        let base = "# Title\n\none\n\ntwo\n";
        let ours = "# Title\n\nONE\n\ntwo\n";
        let theirs = "# Title\n\none\n\nTWO\n";
        assert_eq!(diffy::merge(base, ours, theirs).unwrap(), "# Title\n\nONE\n\nTWO\n");
        assert!(diffy::merge(base, "# Title\n\nA\n\ntwo\n", "# Title\n\nB\n\ntwo\n").is_err());
        // Retried create: both sides identical with no base.
        assert_eq!(diffy::merge("", "same\n", "same\n").unwrap(), "same\n");
    }
}
