//! The C API native front ends use (feature `ffi`): the same commands the
//! Tauri app invokes, by the same names, with the same camelCase JSON
//! arguments, so a native UI can follow `src/lib/stores/*.ts` call for call.
//!
//! ```c
//! typedef void (*jn_event_cb)(void *ctx, const char *event, const char *payload_json);
//! typedef void (*jn_result_cb)(void *ctx, const char *result_json);
//! int  jn_init(const char *data_dir, void *ctx, jn_event_cb on_event);
//! void jn_call(const char *command, const char *args_json, void *ctx, jn_result_cb done);
//! ```
//!
//! `jn_call` returns at once; `done` runs later on a worker thread with
//! `{"ok": <value>}` or `{"error": "<message>"}`. Events (`vault-changed`,
//! `index-ready`, `ai-open-note`, tinylord sync events, and `ai-event` for
//! the chat stream) arrive on `on_event`, also on worker threads. Strings
//! passed to callbacks are only valid during the call.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::host::{AppHandle, Builder, Channel, Manager};
use crate::index::AppState;
use crate::{ai, index, pdf, providers, transfer, vault, vaults};

pub type EventCallback = extern "C" fn(ctx: *mut c_void, event: *const c_char, payload: *const c_char);
pub type ResultCallback = extern "C" fn(ctx: *mut c_void, result: *const c_char);

struct Core {
    app: AppHandle,
    runtime: tokio::runtime::Runtime,
}

static CORE: OnceLock<Core> = OnceLock::new();

/// The front end's context pointer. It only travels back to the front end's
/// own callbacks, which are responsible for its thread safety.
#[derive(Clone, Copy)]
struct Ctx(*mut c_void);
unsafe impl Send for Ctx {}
unsafe impl Sync for Ctx {}

impl Ctx {
    // A method, so closures capture the whole `Ctx` (which is Send) rather
    // than its raw-pointer field.
    fn ptr(self) -> *mut c_void {
        self.0
    }
}

fn c_string(s: String) -> CString {
    // JSON never contains a NUL byte unescaped; strip one defensively.
    CString::new(s).unwrap_or_else(|e| {
        let mut bytes = e.into_vec();
        bytes.retain(|b| *b != 0);
        CString::new(bytes).unwrap_or_default()
    })
}

/// Starts the backend once: `data_dir` plays the part of Tauri's app-data
/// folder (settings, indexes, chat history). Returns 0 on success, 1 if it
/// was already started, -1 on a bad argument.
///
/// # Safety
/// `data_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn jn_init(data_dir: *const c_char, ctx: *mut c_void, on_event: EventCallback) -> c_int {
    if data_dir.is_null() {
        return -1;
    }
    let Ok(dir) = CStr::from_ptr(data_dir).to_str() else {
        return -1;
    };
    if CORE.get().is_some() {
        return 1;
    }
    let ctx = Ctx(ctx);
    let events: crate::host::EventSink = Arc::new(move |event: &str, payload: Value| {
        let event = c_string(event.to_string());
        let payload = c_string(payload.to_string());
        on_event(ctx.ptr(), event.as_ptr(), payload.as_ptr());
    });
    let _ = std::fs::create_dir_all(dir);
    let builder = Builder::new(PathBuf::from(dir), events)
        .manage(AppState::default())
        .manage(ai::AppAiState::default());
    #[cfg(feature = "encryption")]
    let builder = builder.manage(providers::crypto::SecretsSession::default());
    #[cfg(feature = "provider-tinylord")]
    let builder = builder.manage(providers::tinylord::TinyLordSessions::default());
    let app = builder.build();

    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread().enable_all().build() else {
        return -1;
    };
    // The same startup as the Tauri app's `setup`: open the active vault (if
    // it can be opened without asking) and reload the chat history. Inside
    // the runtime, since some providers start background tasks.
    {
        let _guard = runtime.enter();
        providers::open_active_on_startup(&app, &app.state::<AppState>());
        ai::load_history(&app, &app.state::<ai::AppAiState>());
    }
    if CORE.set(Core { app, runtime }).is_err() {
        return 1;
    }
    0
}

/// Runs `command` with `args_json` (an object, or null/empty for none) and
/// reports through `done`. Calls before `jn_init` report an error.
///
/// # Safety
/// `command` must be a valid NUL-terminated string; `args_json` may be null
/// or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn jn_call(command: *const c_char, args_json: *const c_char, ctx: *mut c_void, done: ResultCallback) {
    let ctx = Ctx(ctx);
    let reply = move |result: Result<Value, String>| {
        let body = match result {
            Ok(v) => json!({ "ok": v }),
            Err(e) => json!({ "error": e }),
        };
        let s = c_string(body.to_string());
        done(ctx.ptr(), s.as_ptr());
    };
    let command = if command.is_null() { String::new() } else { CStr::from_ptr(command).to_string_lossy().into_owned() };
    let args = if args_json.is_null() { String::new() } else { CStr::from_ptr(args_json).to_string_lossy().into_owned() };
    let Some(core) = CORE.get() else {
        reply(Err("jn_init has not been called".into()));
        return;
    };
    let args: Value = if args.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_str(&args) {
            Ok(v) => v,
            Err(e) => {
                reply(Err(format!("Bad arguments for {command}: {e}")));
                return;
            }
        }
    };
    let app = core.app.clone();
    core.runtime.spawn(async move {
        reply(dispatch(app, &command, args).await);
    });
}

fn arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|e| format!("Argument '{key}': {e}"))
}

fn out<T: Serialize>(r: Result<T, String>) -> Result<Value, String> {
    r.and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
}

async fn dispatch(app: AppHandle, command: &str, a: Value) -> Result<Value, String> {
    let h = &app;
    let st = || h.state::<AppState>();
    let ai_st = || h.state::<ai::AppAiState>();
    match command {
        // Vaults.
        "get_vault" => out(vault::get_vault(app.clone()).await),
        "set_vault" => out(vault::set_vault(app.clone(), st(), arg(&a, "path")?).await),
        "list_vaults" => out(vaults::list_vaults(app.clone(), st()).await),
        "add_vault" => out(vaults::add_vault(app.clone(), arg(&a, "path")?).await),
        "create_vault" => out(vaults::create_vault(app.clone(), arg(&a, "parentPath")?, arg(&a, "name")?).await),
        "remove_vault" => out(vaults::remove_vault(app.clone(), st(), arg(&a, "id")?).await),
        "rename_vault" => out(vaults::rename_vault(app.clone(), arg(&a, "id")?, arg(&a, "name")?).await),
        "switch_vault" => out(vaults::switch_vault(app.clone(), st(), arg(&a, "id")?).await),
        "list_providers" => out(providers::list_providers().await),
        "active_capabilities" => out(providers::active_capabilities(st()).await),
        "resume_vault" => out(providers::resume_vault(st()).await),
        "import_shared" => out(crate::share::import_shared(app.clone(), st()).await),
        #[cfg(feature = "provider-encrypted-db")]
        "create_encrypted_vault" => out(
            providers::encrypted_db::create_encrypted_vault(
                app.clone(),
                st(),
                h.state(),
                arg(&a, "location")?,
                arg(&a, "name")?,
                arg(&a, "password")?,
                arg(&a, "remember")?,
            )
            .await,
        ),
        #[cfg(feature = "provider-encrypted-files")]
        "create_encrypted_files_vault" => out(
            providers::encrypted_files::create_encrypted_files_vault(
                app.clone(),
                st(),
                h.state(),
                arg(&a, "location")?,
                arg(&a, "name")?,
                arg(&a, "password")?,
                arg(&a, "password2")?,
                arg(&a, "remember")?,
            )
            .await,
        ),
        #[cfg(feature = "provider-tinylord")]
        "create_tinylord_vault" => out(
            providers::tinylord::create_tinylord_vault(
                app.clone(),
                st(),
                h.state(),
                arg(&a, "name")?,
                arg(&a, "url")?,
                arg(&a, "database")?,
                arg(&a, "username")?,
                arg(&a, "password")?,
                arg(&a, "remember")?,
            )
            .await,
        ),
        #[cfg(feature = "provider-tinylord")]
        "tinylord_has_remembered" => out(providers::tinylord::tinylord_has_remembered(arg(&a, "id")?).await),
        #[cfg(feature = "provider-tinylord")]
        "tinylord_unlock_saved" => out(providers::tinylord::tinylord_unlock_saved(app.clone(), st(), arg(&a, "id")?).await),
        #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
        "vault_needs_unlock" => out(providers::unlock::vault_needs_unlock(app.clone(), arg(&a, "id")?).await),
        #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
        "unlock_vault" => out(
            providers::unlock::unlock_vault(
                app.clone(),
                st(),
                arg(&a, "id")?,
                arg(&a, "password")?,
                arg(&a, "extra")?,
                arg(&a, "remember")?,
            )
            .await,
        ),
        #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
        "unlock_remembered" => out(providers::unlock::unlock_remembered(app.clone(), st(), arg(&a, "id")?).await),
        #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
        "lock_vault" => out(providers::unlock::lock_vault(app.clone(), st(), arg(&a, "id")?).await),

        // Notes and files in the active vault.
        "scan_vault" => out(vault::scan_vault(st()).await),
        "read_note" => out(vault::read_note(st(), arg(&a, "relPath")?).await),
        "write_note" => out(vault::write_note(st(), arg(&a, "relPath")?, arg(&a, "content")?).await),
        "create_note" => out(vault::create_note(st(), arg(&a, "relPath")?).await),
        "create_folder" => out(vault::create_folder(st(), arg(&a, "relPath")?).await),
        "rename_path" => out(vault::rename_path(st(), arg(&a, "oldRel")?, arg(&a, "newRel")?).await),
        "trash_path" => out(vault::trash_path(st(), arg(&a, "relPath")?).await),
        "save_attachment" => out(vault::save_attachment(st(), arg(&a, "fileName")?, arg(&a, "data")?).await),
        "read_attachment_data_url" => out(vault::read_attachment_data_url(st(), arg(&a, "relPath")?).await),
        "resolve_note" => out(vault::resolve_note(st(), arg(&a, "name")?).await),
        "resolve_or_create_note" => out(vault::resolve_or_create_note(st(), arg(&a, "name")?).await),
        "reveal_in_finder" => out(vault::reveal_in_finder(st(), arg(&a, "relPath")?).await),
        "transfer_note" => out(
            transfer::transfer_note(
                app.clone(),
                st(),
                arg(&a, "notePath")?,
                arg(&a, "destVaultId")?,
                arg(&a, "destFolder")?,
            )
            .await,
        ),
        "list_vault_folders" => out(transfer::list_vault_folders(app.clone(), arg(&a, "id")?).await),
        #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
        "unlock_transfer_dest" => out(
            transfer::unlock_transfer_dest(
                app.clone(),
                arg(&a, "id")?,
                arg(&a, "password")?,
                arg(&a, "extra")?,
                arg(&a, "remember")?,
            )
            .await,
        ),
        // The native app picks the destination with its own save panel.
        "export_note_pdf_to" => {
            let rel: String = arg(&a, "relPath")?;
            let dest: String = arg(&a, "dest")?;
            out(pdf::export_note_pdf_to(&st(), &rel, std::path::Path::new(&dest)))
        }

        // Search index.
        "reindex_vault" => out(index::reindex_vault(st()).await),
        "index_status" => out(index::index_status(st()).await),
        "search_notes" => out(index::search_notes(st(), arg(&a, "query")?, arg(&a, "limit")?).await),
        "list_notes" => out(index::list_notes(st()).await),
        "list_tags" => out(index::list_tags(st()).await),
        "notes_by_tag" => out(index::notes_by_tag(st(), arg(&a, "tag")?, arg(&a, "limit")?).await),

        // AI assistant. The chat stream arrives as `ai-event` events.
        "get_ai_settings" => out(ai::settings::get_ai_settings(app.clone()).await),
        "set_ai_settings" => out(
            ai::settings::set_ai_settings(
                app.clone(),
                arg(&a, "preset")?,
                arg(&a, "baseUrl")?,
                arg(&a, "apiKey")?,
                arg(&a, "model")?,
                arg(&a, "temperature")?,
                arg(&a, "visionModel")?,
            )
            .await,
        ),
        "list_ai_models" => {
            out(ai::settings::list_ai_models(app.clone(), arg(&a, "baseUrl")?, arg(&a, "apiKey")?).await)
        }
        "ai_chat_send" => {
            use crate::host::Emitter;
            let events = app.clone();
            let channel = Channel::new(move |event: Value| {
                let _ = events.emit("ai-event", event);
            });
            out(ai::ai_chat_send(
                app.clone(),
                st(),
                ai_st(),
                arg(&a, "userMessage")?,
                arg(&a, "currentNote")?,
                channel,
            )
            .await)
        }
        "ai_cancel" => out(ai::ai_cancel(ai_st()).await),
        "ai_new_chat" => out(ai::ai_new_chat(app.clone(), ai_st()).await),
        "ai_get_history" => out(ai::ai_get_history(ai_st()).await),
        "ai_permission_respond" => {
            out(ai::ai_permission_respond(ai_st(), arg(&a, "requestId")?, arg(&a, "approved")?).await)
        }
        "ai_list_revisions" => out(ai::ai_list_revisions(app.clone(), st(), arg(&a, "path")?).await),
        "ai_revert" => out(ai::ai_revert(app.clone(), st(), arg(&a, "revisionId")?).await),

        // Properties bar helpers (the Svelte UI does these with the `yaml`
        // package; native front ends use serde_yaml here instead).
        "parse_frontmatter" => Ok(crate::frontmatter::parse(&arg::<String>(&a, "block")?)),
        "serialize_frontmatter" => out(crate::frontmatter::serialize(arg(&a, "tags")?, arg(&a, "fields")?)),

        _ => Err(format!("Unknown command: {command}")),
    }
}
