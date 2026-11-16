//! "Share to JayNotes" (Android share sheet). `MainActivity.kt` appends each
//! shared item as one JSON line `{"subject","text"}` to
//! `<app_data>/share-inbox.jsonl`; [`import_shared`] turns them into notes in
//! the active vault. Items wait in the inbox until a vault is open.

use std::fs;
use std::io::Write;

use serde::Deserialize;

use crate::host::Manager;
use crate::index::AppState;
use crate::vault::with_active;

const INBOX: &str = "share-inbox.jsonl";

#[derive(Deserialize)]
struct SharedItem {
    #[serde(default)]
    subject: String,
    #[serde(default)]
    text: String,
}

/// Creates a note for every queued shared item. Returns the created paths.
/// Items that can't be saved yet (no vault open/unlocked) stay queued.
#[cfg_attr(feature = "tauri-app", tauri::command)]
pub async fn import_shared(
    app: crate::host::AppHandle,
    state: crate::host::State<'_, AppState>,
) -> Result<Vec<String>, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let inbox = dir.join(INBOX);
    // Claim the inbox first: shares arriving meanwhile start a fresh file, and
    // a concurrent call finds nothing to claim.
    let taking = dir.join(format!("{INBOX}.taking"));
    if fs::rename(&inbox, &taking).is_err() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&taking).unwrap_or_default();
    let st = state.inner();
    let mut created = Vec::new();
    let mut keep = String::new();
    for line in raw.lines() {
        let Ok(item) = serde_json::from_str::<SharedItem>(line) else { continue };
        if item.text.trim().is_empty() {
            continue;
        }
        match with_active(st, |h| {
            let rel = create_unique(st, h, &note_name(&item.subject, &item.text))?;
            h.write_note(st, &rel, &format!("{}\n", item.text.trim_end()))?;
            Ok(rel)
        }) {
            Ok(rel) => created.push(rel),
            Err(_) => {
                keep.push_str(line);
                keep.push('\n');
            }
        }
    }
    if !keep.is_empty() {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&inbox)
            .and_then(|mut f| f.write_all(keep.as_bytes()))
            .map_err(|e| e.to_string())?;
    }
    let _ = fs::remove_file(&taking);
    Ok(created)
}

/// `name.md`, else `name 2.md`, … (create_note refuses existing files).
fn create_unique(
    st: &AppState,
    h: &dyn crate::providers::VaultHandle,
    name: &str,
) -> Result<String, String> {
    let mut last = String::new();
    for n in 1..=20 {
        let candidate = if n == 1 { format!("{name}.md") } else { format!("{name} {n}.md") };
        match h.create_note(st, &candidate) {
            Ok(rel) => return Ok(rel),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// A file-safe title: the share subject, else the text's first line, with
/// path/wikilink-hostile characters dropped and the length capped.
fn note_name(subject: &str, text: &str) -> String {
    let source = if subject.trim().is_empty() {
        text.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
    } else {
        subject
    };
    let cleaned: String = source
        .chars()
        .map(|c| if "/\\:*?\"<>|#^[]".contains(c) || c.is_control() { ' ' } else { c })
        .collect();
    let name: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(60).collect();
    let name = name.trim_end_matches(['.', ' ']).trim_start_matches('.').to_string();
    if name.is_empty() { "Shared note".into() } else { name }
}

#[cfg(test)]
mod tests {
    use super::note_name;

    #[test]
    fn note_names_are_file_safe() {
        assert_eq!(note_name("Rust: the book", "https://x"), "Rust the book");
        assert_eq!(note_name("", "\n  first line here\nsecond"), "first line here");
        assert_eq!(note_name("", "https://a.com/b?c"), "https a.com b c");
        assert_eq!(note_name(" ", "../.."), "Shared note");
        assert_eq!(note_name(&"x".repeat(100), ""), "x".repeat(60));
    }
}
