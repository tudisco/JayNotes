mod ai;
#[cfg(all(target_os = "android", any(feature = "encryption", feature = "provider-tinylord")))]
mod android_keyring;
#[cfg(feature = "ffi")]
mod ffi;
mod frontmatter;
mod host;
mod index;
mod pdf;
mod providers;
mod share;
mod transfer;
mod vault;
mod vaults;
mod watcher;

/// HTTP client builder for every outgoing request. On Android, reqwest's
/// rustls-platform-verifier needs JNI setup we never do, so every HTTPS call
/// failed; trust the system CA store files directly instead.
pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    #[cfg(target_os = "android")]
    {
        let certs = android_cas();
        if !certs.is_empty() {
            return builder.tls_certs_only(certs.iter().cloned());
        }
    }
    builder
}

/// The device's trusted roots, read once. The updatable Conscrypt (APEX) store
/// wins over the frozen /system copy, which can still hold since-revoked roots.
/// Each cert is checked on its own: rustls only parses them at `build()`, and
/// one it rejects would otherwise fail every client.
// ponytail: user-installed CAs ignored.
#[cfg(target_os = "android")]
fn android_cas() -> &'static [reqwest::Certificate] {
    static CAS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    CAS.get_or_init(|| {
        let load = |dir: &str| -> Vec<reqwest::Certificate> {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .filter_map(|e| std::fs::read(e.ok()?.path()).ok())
                .filter_map(|pem| reqwest::Certificate::from_pem(&pem).ok())
                .filter(|c| reqwest::Client::builder().tls_certs_only([c.clone()]).build().is_ok())
                .collect()
        };
        let apex = load("/apex/com.android.conscrypt/cacerts");
        if apex.is_empty() { load("/system/etc/security/cacerts") } else { apex }
    })
}

#[cfg(all(feature = "tauri-app", feature = "ffi"))]
compile_error!("features `tauri-app` and `ffi` are exclusive: build ffi with --no-default-features");

#[cfg(feature = "tauri-app")]
use ai::AppAiState;
#[cfg(feature = "tauri-app")]
use index::AppState;
#[cfg(feature = "tauri-app")]
use tauri::Manager;

#[cfg(feature = "tauri-app")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .manage(AppAiState::default());

    // The unlock-session state exists only when an encrypted provider is built.
    #[cfg(feature = "encryption")]
    let builder = builder.manage(providers::crypto::SecretsSession::default());

    // Fingerprint/PIN check before using a remembered password (Android).
    #[cfg(target_os = "android")]
    let builder = builder.plugin(tauri_plugin_biometric::init());

    // The tinylord login-session state exists only when that provider is built.
    #[cfg(feature = "provider-tinylord")]
    let builder = builder.manage(providers::tinylord::TinyLordSessions::default());

    builder
        .setup(|app| {
            // On startup, open the active vault's backend (plain always; an
            // encrypted vault only if it can be unlocked silently). Non-fatal:
            // the app still runs without a backend.
            let handle = app.handle().clone();
            #[cfg(all(target_os = "android", any(feature = "encryption", feature = "provider-tinylord")))]
            android_keyring::install(handle.path().app_data_dir()?.join("secrets"));
            let state = handle.state::<AppState>();
            providers::open_active_on_startup(&handle, &state);
            // Rehydrate the AI chat history from disk.
            let ai_state = handle.state::<AppAiState>();
            ai::load_history(&handle, &ai_state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            vault::pick_vault,
            vault::get_vault,
            vault::set_vault,
            vaults::list_vaults,
            vaults::add_vault,
            vaults::create_vault,
            vaults::remove_vault,
            vaults::rename_vault,
            vaults::switch_vault,
            providers::list_providers,
            providers::active_capabilities,
            providers::resume_vault,
            share::import_shared,
            #[cfg(feature = "provider-encrypted-db")]
            providers::encrypted_db::create_encrypted_vault,
            #[cfg(feature = "provider-encrypted-files")]
            providers::encrypted_files::create_encrypted_files_vault,
            #[cfg(feature = "provider-tinylord")]
            providers::tinylord::create_tinylord_vault,
            #[cfg(feature = "provider-tinylord")]
            providers::tinylord::tinylord_has_remembered,
            #[cfg(feature = "provider-tinylord")]
            providers::tinylord::tinylord_unlock_saved,
            // Shared unlock/lock commands (present whenever any needs-unlock
            // provider is built), dispatching by vault kind.
            #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
            providers::unlock::vault_needs_unlock,
            #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
            providers::unlock::unlock_vault,
            #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
            providers::unlock::unlock_remembered,
            #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
            providers::unlock::lock_vault,
            vault::scan_vault,
            vault::read_note,
            vault::write_note,
            vault::create_note,
            vault::create_folder,
            vault::rename_path,
            vault::trash_path,
            vault::save_attachment,
            vault::read_attachment_data_url,
            vault::resolve_note,
            vault::resolve_or_create_note,
            vault::reveal_in_finder,
            transfer::transfer_note,
            transfer::list_vault_folders,
            #[cfg(any(feature = "encryption", feature = "provider-tinylord"))]
            transfer::unlock_transfer_dest,
            pdf::export_note_pdf,
            index::reindex_vault,
            index::index_status,
            index::search_notes,
            index::list_notes,
            index::list_tags,
            index::notes_by_tag,
            ai::settings::get_ai_settings,
            ai::settings::set_ai_settings,
            ai::settings::list_ai_models,
            ai::ai_chat_send,
            ai::ai_cancel,
            ai::ai_new_chat,
            ai::ai_get_history,
            ai::ai_permission_respond,
            ai::ai_list_revisions,
            ai::ai_revert,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
