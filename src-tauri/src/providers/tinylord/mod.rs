//! The `tinylord` provider: a hosted vault backed by a self-hosted TinyLord
//! document server, **offline-first**.
//!
//! ## Shape (vs. the other providers)
//!
//! Notes live on the server in a `notes` collection (`{path, title, content,
//! mtime}`), empty folders in `folders` (`{path}`), attachments in
//! `attachments` (`{path, bytes_b64, mtime}`). This device keeps a full local
//! copy in a SQLite [`store::Store`]; every handle op reads and writes that copy
//! only, so the vault opens and works with no connection. The [`sync`] engine
//! moves changes both ways in the background and merges when two devices edited
//! the same note (see `sync.rs` for the protocol).
//!
//! ## Search index
//!
//! A **local, unkeyed** SQLite FTS index mirrors the notes so search/tags/quick-
//! switcher work exactly as for a plain vault. It reports `owns_index() == false`
//! (search dispatches through `state.index`) but `owns_reindex() == true` (the
//! rebuild comes from the local store). The store and the index are plaintext —
//! a deliberate tradeoff: the server already stores everything encrypted at
//! rest, and a local plaintext copy is what makes offline use and instant search
//! possible.
//!
//! ## Signing in
//!
//! The first open on a device must sign in and download the vault. After that,
//! a remembered password opens it instantly even offline; the engine signs in
//! in the background and reports `connected` / `offline` / `signin` through the
//! `tinylord-connection` event. Deletes are server deletes once pushed.
//!
//! ## Tokens vs. the keyring (why we remember the *password*)
//!
//! TinyLord's refresh session **rotates on every refresh and expires** (default
//! 30 days) and can be revoked, so a stored refresh token is fragile. The
//! password, by contrast, always re-logs-in cleanly. So — unlike the encrypted
//! providers, which remember derived key material — this provider's "remember"
//! stores the **login password** in the OS keyring. Live access/refresh tokens
//! stay only in memory inside the connected client.

pub mod client;
mod store;
mod sync;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::host::Manager;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::index::{open_unkeyed_index_for_key, title_of, AppState};
use crate::providers::{field, Capabilities, ProviderMeta, VaultHandle, VaultProvider};
use crate::vault::{load_settings, new_id, save_settings, TreeNode, Vault, VaultKind};
use crate::vaults::{dedup_name, VaultInfo, VaultStatus};

use client::{TinyClient, TinyError};
use store::Store;
use sync::{Creds, Emit, Shared};

/// Collection names.
const NOTES: &str = "notes";
const FOLDERS: &str = "folders";
const ATTACHMENTS: &str = "attachments";

/// Keyring service name (account is the vault id). Stores the login password.
const KEYRING_SERVICE: &str = "jaynotes-tinylord";

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

pub struct TinylordProvider;

impl TinylordProvider {
    pub const CAPS: Capabilities = Capabilities {
        reveal_in_finder: false,
        needs_unlock: true,
        // Notes are documents inside a server, not individual local files.
        folder_backed: false,
    };
}

impl VaultProvider for TinylordProvider {
    fn kind(&self) -> &'static str {
        "tinylord"
    }

    fn metadata(&self) -> ProviderMeta {
        ProviderMeta {
            kind: "tinylord".into(),
            display_name: "TinyLord server".into(),
            description: "Notes hosted on your TinyLord server, live-synced across devices.".into(),
            config_fields: vec![
                // A display name for the vault list. Unlike folder-backed
                // providers, a hosted vault has no folder basename to derive a
                // name from, so it must be asked for explicitly (it falls back
                // to "<database> @ <host>" if left blank — see
                // `create_tinylord_vault`).
                field("name", "Vault name", "text", true, "My server vault"),
                field("url", "Server URL", "url", true, "https://notes.example.com"),
                field("database", "Database", "text", true, "jaynotes").with_default("jaynotes"),
                field("username", "Username", "text", true, "your-username"),
                field("password", "Password", "password", true, "your password"),
            ],
            capabilities: Self::CAPS,
            unlock_label: Some("Sign in".into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Session state (Tauri-managed) — remembers the login password per vault
// ---------------------------------------------------------------------------

/// Per-vault login credential held in memory, so switching back to a tinylord
/// vault reconnects silently. `is_unlocked` means "we hold a password to
/// (re)connect with", mirroring the encrypted providers' key-material session.
#[derive(Default)]
pub struct TinyLordSessions {
    passwords: Mutex<HashMap<String, Zeroizing<String>>>,
}

impl TinyLordSessions {
    pub fn store(&self, vault_id: &str, password: &str) {
        self.passwords
            .lock()
            .unwrap()
            .insert(vault_id.to_string(), Zeroizing::new(password.to_string()));
    }

    pub fn get(&self, vault_id: &str) -> Option<String> {
        self.passwords
            .lock()
            .unwrap()
            .get(vault_id)
            .map(|p| p.to_string())
    }

    pub fn is_unlocked(&self, vault_id: &str) -> bool {
        self.passwords.lock().unwrap().contains_key(vault_id)
    }

    pub fn lock(&self, vault_id: &str) {
        self.passwords.lock().unwrap().remove(vault_id);
    }
}

/// Stores the login password in the OS keyring (best-effort). Unlike the
/// encrypted providers this persists the *password*, because TinyLord refresh
/// tokens rotate + expire and a password always re-logs-in cleanly.
fn keyring_store_password(vault_id: &str, password: &str) -> Result<(), String> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, vault_id).map_err(|e| format!("Keyring: {e}"))?;
    entry
        .set_password(password)
        .map_err(|e| format!("Keyring: {e}"))
}

/// Fetches a remembered password from the OS keyring, or `None`.
fn keyring_get_password(vault_id: &str) -> Option<String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, vault_id).ok()?;
    entry.get_password().ok()
}

/// Removes a remembered password (on lock / vault removal). Best-effort.
pub fn keyring_delete(vault_id: &str) {
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, vault_id) {
        let _ = entry.delete_credential();
    }
}

// ---------------------------------------------------------------------------
// Handle
// ---------------------------------------------------------------------------

/// The opened handle for a tinylord vault: the local store plus (for the active
/// vault) the background sync engine.
pub struct TinyLordHandle {
    sh: Arc<Shared>,
    /// Drives the engine and lazy attachment downloads. `Option` so `Drop` can
    /// shut it down in the background (dropping a runtime inline in an async
    /// context would panic).
    rt: Option<Runtime>,
    task: Option<JoinHandle<()>>,
    /// Root name shown for the tree (the database name).
    db: String,
    /// Transfer destinations run no engine; they push once when dropped.
    flush_on_drop: Option<Creds>,
}

impl TinyLordHandle {
    fn store(&self) -> &Store {
        &self.sh.store
    }

    fn kick(&self) {
        self.sh.kick.notify_one();
    }

    /// Blocks on `fut` using the handle's runtime from a scratch thread (a
    /// direct `block_on` inside Tauri's async runtime would panic).
    fn block_on<F>(&self, fut: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        block_on_rt(self.rt.as_ref().expect("runtime present"), fut)
    }

    /// True if a folder is known at `rel`, or anything lives under `rel/`.
    fn dir_exists(&self, rel: &str) -> bool {
        self.store().exists(FOLDERS, rel)
            || [NOTES, FOLDERS].iter().any(|c| {
                self.store()
                    .under(c, rel)
                    .map(|rows| rows.iter().any(|r| r.path != rel))
                    .unwrap_or(false)
            })
    }

    /// Finds a free `Untitled`/`Untitled n` note path inside `dir`.
    fn unique_untitled(&self, dir: &str) -> Result<String, String> {
        let join = |name: &str| {
            if dir.is_empty() {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            }
        };
        (0..10_000)
            .map(|n| join(&if n == 0 { "Untitled.md".to_string() } else { format!("Untitled {n}.md") }))
            .find(|p| !self.store().exists(NOTES, p))
            .ok_or_else(|| "Could not find a free Untitled name".into())
    }

    fn unique_attachment(&self, base: &str, ext: &str) -> Result<String, String> {
        (0..100_000)
            .map(|n| {
                if n == 0 {
                    format!("attachments/{base}.{ext}")
                } else {
                    format!("attachments/{base}-{n}.{ext}")
                }
            })
            .find(|p| !self.store().exists(ATTACHMENTS, p))
            .ok_or_else(|| "Could not find a free attachment name".into())
    }
}

impl Drop for TinyLordHandle {
    fn drop(&mut self) {
        if let Some(t) = &self.task {
            t.abort();
        }
        if let (Some(creds), Some(rt)) = (self.flush_on_drop.take(), self.rt.as_ref()) {
            // Best-effort upload of what a transfer wrote; anything left stays
            // queued in the local store and syncs when the vault next opens.
            let sh = self.sh.clone();
            let _ = block_on_rt(rt, async move {
                tokio::time::timeout(Duration::from_secs(30), async {
                    let c = creds.login().await?;
                    sync::push(&sh, &c).await
                })
                .await
            });
        }
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl VaultHandle for TinyLordHandle {
    fn capabilities(&self) -> Capabilities {
        TinylordProvider::CAPS
    }

    fn resume(&self) {
        self.sh.wake.notify_one();
    }

    fn scan_tree(&self) -> Result<TreeNode, String> {
        let mut root = TreeNode {
            name: self.db.clone(),
            path: String::new(),
            is_dir: true,
            children: Vec::new(),
        };
        // Hidden (dot-prefixed) paths — e.g. AI `.revisions/` documents — stay
        // out of the tree, matching every other provider's scanner.
        for (coll, is_dir) in [(FOLDERS, true), (NOTES, false)] {
            for path in self.store().paths(coll)? {
                if !crate::index::rel_is_hidden(&path) {
                    crate::vault::insert_node(&mut root, std::path::Path::new(&path), is_dir);
                }
            }
        }
        crate::vault::sort_tree(&mut root);
        Ok(root)
    }

    fn read_note(&self, rel: &str) -> Result<String, String> {
        self.store()
            .get_by_path(NOTES, rel)?
            .map(|r| r.content)
            .ok_or_else(|| format!("Note does not exist: {rel}"))
    }

    fn write_note(&self, _state: &AppState, rel: &str, content: &str) -> Result<(), String> {
        self.store().write(NOTES, rel, content)?;
        self.sh.index_upsert(rel, content);
        self.kick();
        Ok(())
    }

    fn create_note(&self, state: &AppState, rel: &str) -> Result<String, String> {
        let created = if rel.is_empty() || self.dir_exists(rel) {
            self.unique_untitled(rel.trim_matches('/'))?
        } else {
            let mut r = rel.to_string();
            if !is_markdown_name(rel.rsplit('/').next().unwrap_or(rel)) {
                r.push_str(".md");
            }
            if self.store().exists(NOTES, &r) {
                return Err(format!("A note named '{r}' already exists"));
            }
            r
        };
        self.write_note(state, &created, "")?;
        Ok(created)
    }

    fn create_folder(&self, rel: &str) -> Result<(), String> {
        let rel = rel.trim();
        if rel.is_empty() {
            return Err("Folder name cannot be empty".into());
        }
        if self.dir_exists(rel) || self.store().exists(NOTES, rel) {
            return Err(format!("'{rel}' already exists"));
        }
        self.store().insert(FOLDERS, rel, "", None)?;
        self.kick();
        Ok(())
    }

    fn rename(&self, _state: &AppState, old_rel: &str, new_rel: &str) -> Result<(), String> {
        if self.store().exists(NOTES, new_rel) || self.dir_exists(new_rel) {
            return Err(format!("'{new_rel}' already exists"));
        }
        if let Some(r) = self.store().get_by_path(NOTES, old_rel)? {
            self.store().rename(NOTES, &r.id, new_rel)?;
            self.sh.index_remove(old_rel);
            self.sh.index_upsert(new_rel, &r.content);
        } else {
            // Folder rename: move every note/folder under the prefix.
            for coll in [NOTES, FOLDERS] {
                for r in self.store().under(coll, old_rel)? {
                    let new_p = format!("{new_rel}{}", &r.path[old_rel.len()..]);
                    self.store().rename(coll, &r.id, &new_p)?;
                    if coll == NOTES {
                        self.sh.index_remove(&r.path);
                        self.sh.index_upsert(&new_p, &r.content);
                    }
                }
            }
        }
        self.kick();
        Ok(())
    }

    fn trash(&self, _state: &AppState, rel: &str) -> Result<(), String> {
        if let Some(r) = self.store().get_by_path(NOTES, rel)? {
            self.store().delete(NOTES, &r.id)?;
            self.sh.index_remove(rel);
        } else {
            // Folder: delete the folder doc plus everything under it.
            for coll in [NOTES, FOLDERS] {
                for r in self.store().under(coll, rel)? {
                    self.store().delete(coll, &r.id)?;
                    if coll == NOTES {
                        self.sh.index_remove(&r.path);
                    }
                }
            }
        }
        self.kick();
        Ok(())
    }

    fn save_attachment(
        &self,
        _state: &AppState,
        file_name: &str,
        data: &[u8],
    ) -> Result<String, String> {
        let (base, ext) = crate::vault::sanitize_attachment_name(file_name)?;
        let rel = self.unique_attachment(&base, &ext)?;
        self.store().insert(ATTACHMENTS, &rel, "", Some(data))?;
        self.kick();
        Ok(rel)
    }

    fn read_attachment(&self, rel: &str) -> Result<Vec<u8>, String> {
        let r = self
            .store()
            .get_by_path(ATTACHMENTS, rel)?
            .ok_or_else(|| format!("Attachment does not exist: {rel}"))?;
        if let Some(bytes) = self.store().bytes(ATTACHMENTS, &r.id)? {
            return Ok(bytes);
        }
        // Not downloaded yet: fetch once while online, then keep it locally.
        let client = self.sh.client.lock().unwrap().clone().ok_or_else(|| {
            format!("Attachment '{rel}' hasn't been downloaded yet — it will load once the server is reachable")
        })?;
        let env = self
            .block_on(client.get_doc(ATTACHMENTS, &r.id))
            .map_err(String::from)?
            .ok_or_else(|| format!("Attachment does not exist: {rel}"))?;
        let bytes = env
            .doc
            .get("bytes_b64")
            .and_then(|v| v.as_str())
            .and_then(base64_decode)
            .ok_or_else(|| format!("Attachment '{rel}' is corrupt"))?;
        if env.updated_at == r.ver {
            self.store().set_bytes(ATTACHMENTS, &r.id, &bytes)?;
        }
        Ok(bytes)
    }

    fn reveal_in_finder(&self, _rel: &str) -> Result<(), String> {
        Err("This vault's notes live on a TinyLord server — there's nothing to reveal in Finder".into())
    }

    fn owns_index(&self) -> bool {
        false
    }
    fn owns_reindex(&self) -> bool {
        true
    }

    /// Rebuilds the search index from the local copy and asks for a sync.
    fn reindex(&self) -> Result<usize, String> {
        let n = self.sh.rebuild_index()?;
        self.kick();
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// Document helpers
// ---------------------------------------------------------------------------

fn note_doc(rel: &str, content: &str) -> serde_json::Value {
    serde_json::json!({
        "path": rel,
        "title": title_of(rel),
        "content": content,
        "mtime": now_ms(),
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn is_markdown_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".md")
}

fn doc_path(doc: &serde_json::Value) -> Option<String> {
    doc.get("path").and_then(|v| v.as_str()).map(str::to_string)
}

fn doc_content(doc: &serde_json::Value) -> String {
    doc.get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------------------------
// Activation
// ---------------------------------------------------------------------------

/// Runs `fut` on `rt` from a scratch thread (see `TinyLordHandle::block_on`).
fn block_on_rt<F>(rt: &Runtime, fut: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    std::thread::scope(|s| s.spawn(|| rt.block_on(fut)).join().unwrap())
}

/// Owns a freshly-built [`Runtime`] until it is [`take`](RtGuard::take)n into a
/// handle. If it is instead dropped — an early `?`/error return before the
/// handle is assembled — it shuts the runtime down **in the background**:
/// dropping a `Runtime` inside an async Tauri command panics, and a panicking
/// command never rejects its IPC promise (the frontend would hang).
struct RtGuard(Option<Runtime>);

impl RtGuard {
    fn new() -> Result<Self, String> {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map(|rt| RtGuard(Some(rt)))
            .map_err(|e| format!("Could not start network runtime: {e}"))
    }
    fn rt(&self) -> &Runtime {
        self.0.as_ref().expect("runtime present")
    }
    fn take(mut self) -> Runtime {
        self.0.take().expect("runtime present")
    }
}

impl Drop for RtGuard {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

fn database_of(vault: &Vault) -> String {
    vault
        .config
        .get("database")
        .and_then(|v| v.as_str())
        .unwrap_or("jaynotes")
        .to_string()
}

fn username_of(vault: &Vault) -> String {
    vault
        .config
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// A stable index/store key for a vault (URL + database).
fn index_key(vault: &Vault, database: &str) -> String {
    format!("tinylord:{}:{}", client::normalize_base(&vault.path), database)
}

fn creds_for(vault: &Vault, username: &str, password: &str) -> Creds {
    Creds {
        base: client::normalize_base(&vault.path),
        db: database_of(vault),
        username: username.to_string(),
        password: Zeroizing::new(password.to_string()),
    }
}

/// Opens this vault's local store (`<app data>/tinylord/<hash>.db`).
fn open_store(app: &crate::host::AppHandle, vault: &Vault) -> Result<Arc<Store>, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Could not resolve app data dir: {e}"))?
        .join("tinylord");
    let key = index_key(vault, &database_of(vault));
    Ok(Arc::new(Store::open(
        &dir.join(format!("{}.db", crate::index::hash_path(&key))),
    )?))
}

/// Opens the vault from its local copy and starts the sync engine.
///
/// - First open on this device (nothing local yet): signs in and downloads the
///   vault before returning, so a wrong password or unreachable server errors.
/// - Otherwise opens instantly, even offline. With `verify`, a password the
///   server *rejects* still errors (an explicit sign-in should catch typos);
///   an unreachable server does not.
fn open_and_activate(
    app: &crate::host::AppHandle,
    state: &AppState,
    vault: &Vault,
    username: &str,
    password: &str,
    verify: bool,
) -> Result<(), String> {
    let database = database_of(vault);
    let creds = creds_for(vault, username, password);
    let store = open_store(app, vault)?;
    let rt = RtGuard::new()?;

    if store.has_synced() {
        if verify {
            if let Err(TinyError::Auth(m)) = block_on_rt(rt.rt(), creds.login()) {
                return Err(m);
            }
        }
    }

    let app_emit = app.clone();
    let emit: Emit = Arc::new(move |event, payload| {
        use crate::host::Emitter;
        let _ = app_emit.emit(event, payload);
    });
    let idx = open_unkeyed_index_for_key(app, &index_key(vault, &database))?;
    *state.index.lock().unwrap() = Some(idx);
    let sh = Arc::new(Shared::new(store, state.index.clone(), emit, &vault.id));

    if !sh.store.has_synced() {
        let first = block_on_rt(rt.rt(), async {
            let c: TinyClient = creds.login().await?;
            c.ensure_path_index(NOTES).await;
            c.ensure_path_index(FOLDERS).await;
            c.ensure_path_index(ATTACHMENTS).await;
            sync::reconcile(&sh, &c).await
        });
        if let Err(e) = first.map_err(String::from).and_then(|()| sh.store.mark_synced()) {
            *state.index.lock().unwrap() = None;
            return Err(e);
        }
    }
    // The index may predate the store (upgrades) or have drifted: match it up.
    sh.rebuild_index()?;

    let rt = rt.take();
    let task = rt.spawn(sync::run(sh.clone(), creds));
    let handle = TinyLordHandle {
        sh,
        rt: Some(rt),
        task: Some(task),
        db: database,
        flush_on_drop: None,
    };
    *state.watcher.lock().unwrap() = None;
    *state.active.lock().unwrap() = Some(Box::new(handle));
    Ok(())
}

/// Opens a **secondary handle** for a cross-vault transfer (see
/// [`crate::transfer`]) using a remembered password (session or keyring), never
/// prompting. When none is available the vault is locked, signalled by the
/// sentinel error `"dest-locked"` so the frontend can prompt a sign-in and retry.
///
/// Writes land in the destination's local store; the handle pushes them when
/// dropped (or they sync the next time that vault is opened here).
pub fn open_secondary(
    app: &crate::host::AppHandle,
    vault: &Vault,
) -> Result<Box<dyn VaultHandle>, String> {
    let session = app.state::<TinyLordSessions>();
    let password = session
        .get(&vault.id)
        .or_else(|| keyring_get_password(&vault.id))
        .ok_or_else(|| "dest-locked".to_string())?;
    let store = open_store(app, vault)?;
    Ok(Box::new(secondary_handle(vault, store, &password)?))
}

fn secondary_handle(vault: &Vault, store: Arc<Store>, password: &str) -> Result<TinyLordHandle, String> {
    let rt = RtGuard::new()?;
    let noop: Emit = Arc::new(|_, _| {});
    Ok(TinyLordHandle {
        sh: Arc::new(Shared::new(store, Arc::new(Mutex::new(None)), noop, &vault.id)),
        rt: Some(rt.take()),
        task: None,
        db: database_of(vault),
        flush_on_drop: Some(creds_for(vault, &username_of(vault), password)),
    })
}

/// Unlocks a tinylord vault into the session **only** (a transfer destination,
/// the source vault stays active): verifies the login, then caches the password
/// in the session and, if `remember`, the OS keyring.
pub fn unlock_session_only(
    session: &TinyLordSessions,
    vault: &Vault,
    username: &str,
    password: &str,
    remember: bool,
) -> Result<(), String> {
    let rt = RtGuard::new()?;
    block_on_rt(rt.rt(), creds_for(vault, username, password).login()).map_err(String::from)?;
    session.store(&vault.id, password);
    if remember {
        let _ = keyring_store_password(&vault.id, password);
    }
    Ok(())
}

/// Opens the vault silently from a remembered password (session or keyring).
/// Never prompts; works offline once the vault has synced here. Returns true on
/// success.
///
/// On Android a remembered password is only used after a fingerprint/PIN
/// check in the UI ([`unlock_saved`]), so only the in-memory session counts here.
pub fn auto_open(app: &crate::host::AppHandle, state: &AppState, vault: &Vault) -> bool {
    open_saved(app, state, vault, cfg!(not(target_os = "android")))
}

/// Opens from the session password, or (if `use_keyring`) the remembered one.
fn open_saved(app: &crate::host::AppHandle, state: &AppState, vault: &Vault, use_keyring: bool) -> bool {
    let session = app.state::<TinyLordSessions>();
    let password = session
        .get(&vault.id)
        .or_else(|| use_keyring.then(|| keyring_get_password(&vault.id)).flatten());
    if let Some(pw) = password {
        if open_and_activate(app, state, vault, &username_of(vault), &pw, false).is_ok() {
            session.store(&vault.id, &pw);
            return true;
        }
    }
    false
}

/// Whether a password is remembered for `id` (Android then offers a
/// fingerprint unlock instead of typing it).
#[cfg_attr(feature = "tauri-app", tauri::command)]
pub async fn tinylord_has_remembered(id: String) -> Result<bool, String> {
    Ok(keyring_get_password(&id).is_some())
}

/// Opens a vault with its remembered password. The UI calls this only after
/// its biometric (or device PIN) check passed. Returns true on success.
#[cfg_attr(feature = "tauri-app", tauri::command)]
pub async fn tinylord_unlock_saved(
    app: crate::host::AppHandle,
    state: crate::host::State<'_, AppState>,
    id: String,
) -> Result<bool, String> {
    let settings = load_settings(&app)?;
    let vault = settings.vaults.iter().find(|v| v.id == id).ok_or("No such vault")?;
    Ok(open_saved(&app, &state, vault, true))
}

/// Unlocks a tinylord vault with an explicit sign-in, installing it as active.
/// On success the password is cached in the session and (if `remember`) the
/// OS keyring. Called by the shared unlock command.
pub fn unlock_with_login(
    app: &crate::host::AppHandle,
    state: &AppState,
    session: &TinyLordSessions,
    vault: &Vault,
    username: &str,
    password: &str,
    remember: bool,
) -> Result<(), String> {
    open_and_activate(app, state, vault, username, password, true)?;
    session.store(&vault.id, password);
    if remember {
        let _ = keyring_store_password(&vault.id, password);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Create command
// ---------------------------------------------------------------------------

/// Creates a new tinylord vault: verifies the login, stores the vault (URL +
/// database + username; **no password** persisted in settings), connects it as
/// active, and optionally remembers the password. On a failed connect the vault
/// entry is rolled back so a broken vault never lingers.
#[cfg_attr(feature = "tauri-app", tauri::command)]
pub async fn create_tinylord_vault(
    app: crate::host::AppHandle,
    state: crate::host::State<'_, AppState>,
    session: crate::host::State<'_, TinyLordSessions>,
    name: String,
    url: String,
    database: String,
    username: String,
    password: String,
    remember: bool,
) -> Result<VaultInfo, String> {
    let base = client::normalize_base(&url);
    if base.is_empty() || !base.contains("://") {
        return Err("A valid server URL is required".into());
    }
    let database = if database.trim().is_empty() {
        "jaynotes".to_string()
    } else {
        database.trim().to_string()
    };
    if username.trim().is_empty() {
        return Err("A username is required".into());
    }
    if password.is_empty() {
        return Err("A password is required".into());
    }

    let mut settings = load_settings(&app)?;
    // Same server + database = same local store/index key; a second entry would
    // fight the first over that store, so refuse instead.
    if let Some(existing) = settings.vaults.iter().find(|v| {
        v.kind == VaultKind::Tinylord
            && client::normalize_base(&v.path) == base
            && database_of(v) == database
    }) {
        return Err(format!(
            "This TinyLord vault already exists as \"{}\" — open it from the vault list instead",
            existing.name
        ));
    }
    let id = new_id();
    let host = base.split("://").nth(1).unwrap_or(&base);
    // Use the given name; fall back to "<database> @ <host>" when left blank,
    // since a hosted vault has no folder basename to derive one from.
    let name = name.trim();
    let display_name = if name.is_empty() {
        format!("{database} @ {host}")
    } else {
        name.to_string()
    };
    let mut config = serde_json::Map::new();
    config.insert("database".into(), serde_json::Value::String(database.clone()));
    config.insert("username".into(), serde_json::Value::String(username.clone()));
    let vault = Vault {
        id: id.clone(),
        name: dedup_name(&display_name, &settings.vaults),
        path: base,
        kind: VaultKind::Tinylord,
        config,
    };

    let prev_active = settings.active_vault_id.clone();
    settings.vaults.push(vault.clone());
    settings.active_vault_id = Some(id.clone());
    save_settings(&app, &settings)?;

    // Connect. On failure, roll the settings back so no broken vault persists.
    if let Err(e) = open_and_activate(&app, &state, &vault, &username, &password, true) {
        let mut settings = load_settings(&app)?;
        settings.vaults.retain(|v| v.id != id);
        settings.active_vault_id = prev_active;
        let _ = save_settings(&app, &settings);
        return Err(e);
    }

    session.store(&id, &password);
    if remember {
        let _ = keyring_store_password(&id, &password);
    }

    Ok(VaultInfo {
        id: vault.id,
        name: vault.name,
        path: vault.path,
        kind: vault.kind,
        status: VaultStatus::Ok,
    })
}

// ---------------------------------------------------------------------------
// Base64 (standard alphabet) — self-contained, no dep in the main crate
// ---------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = val(c)?;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}
