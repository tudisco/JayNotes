//! The local copy of a tinylord vault: one SQLite file per vault holding every
//! note, folder and attachment plus the sync state needed to merge with the
//! server later. All handle reads and writes go here, so the vault works with no
//! connection; the sync engine (`sync.rs`) moves rows to and from the server.
//!
//! Per row:
//! - `ver` — the server `updated_at` this row was last synced at (0 = never on
//!   the server). Sent as `If-Match` so a stale write is refused, not clobbering.
//! - `base` / `base_path` — the content/path at `ver`: the common ancestor for a
//!   three-way merge when the server moved on while we edited offline.
//! - `dirty` — local changes not yet on the server. Remote updates never
//!   overwrite a dirty row; the push merges instead.
//! - `deleted` — a local delete waiting to reach the server.
//!
//! Notes keep their text in `content`; attachments keep their bytes in `bytes`
//! (NULL until downloaded — they are fetched lazily); folders use neither.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};

/// One stored document (live or pending-delete).
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub coll: String,
    pub id: String,
    pub path: String,
    pub content: String,
    pub base: String,
    pub base_path: String,
    pub ver: i64,
    pub dirty: bool,
    pub deleted: bool,
}

/// A remote document as the sync engine hands it to the store.
pub struct Remote<'a> {
    pub id: &'a str,
    pub path: &'a str,
    pub content: &'a str,
    pub ver: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

const COLS: &str = "coll, id, path, content, base, base_path, ver, dirty, deleted";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    Ok(Row {
        coll: r.get(0)?,
        id: r.get(1)?,
        path: r.get(2)?,
        content: r.get(3)?,
        base: r.get(4)?,
        base_path: r.get(5)?,
        ver: r.get(6)?,
        dirty: r.get(7)?,
        deleted: r.get(8)?,
    })
}

fn err(e: rusqlite::Error) -> String {
    format!("Local vault store: {e}")
}

/// A new document id, unique across devices without asking the server (so
/// notes can be created offline and pushed later with `If-None-Match: *`).
pub fn new_doc_id() -> String {
    use std::hash::{BuildHasher, RandomState};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // RandomState is randomly seeded per instance: 64 random bits, no new dep.
    let rand = RandomState::new().hash_one(nanos);
    format!("{nanos:x}{rand:016x}")
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Local vault store: {e}"))?;
        }
        Self::init(Connection::open(path).map_err(err)?)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Store {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(conn: Connection) -> Result<Store, String> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS docs (
                 coll TEXT NOT NULL, id TEXT NOT NULL, path TEXT NOT NULL,
                 content TEXT NOT NULL DEFAULT '', base TEXT NOT NULL DEFAULT '',
                 base_path TEXT NOT NULL DEFAULT '', ver INTEGER NOT NULL DEFAULT 0,
                 dirty INTEGER NOT NULL DEFAULT 0, deleted INTEGER NOT NULL DEFAULT 0,
                 bytes BLOB, PRIMARY KEY (coll, id));
             CREATE INDEX IF NOT EXISTS docs_path ON docs (coll, path);
             CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .map_err(err)?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        f(&self.conn.lock().unwrap()).map_err(err)
    }

    // -- meta ---------------------------------------------------------------

    /// True once a full sync with the server has completed on this device.
    pub fn has_synced(&self) -> bool {
        self.with(|c| {
            c.query_row("SELECT 1 FROM meta WHERE k = 'synced'", [], |_| Ok(()))
                .optional()
        })
        .map(|r| r.is_some())
        .unwrap_or(false)
    }

    pub fn mark_synced(&self) -> Result<(), String> {
        self.with(|c| {
            c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('synced', '1')", [])
                .map(|_| ())
        })
    }

    // -- reads --------------------------------------------------------------

    pub fn get(&self, coll: &str, id: &str) -> Result<Option<Row>, String> {
        self.with(|c| {
            c.query_row(
                &format!("SELECT {COLS} FROM docs WHERE coll = ?1 AND id = ?2"),
                params![coll, id],
                row,
            )
            .optional()
        })
    }

    /// The live (not pending-delete) document at `path`. If a sync collision
    /// briefly leaves two, the lowest id wins (see [`Store::fix_collisions`]).
    pub fn get_by_path(&self, coll: &str, path: &str) -> Result<Option<Row>, String> {
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {COLS} FROM docs WHERE coll = ?1 AND path = ?2 AND deleted = 0 \
                     ORDER BY id LIMIT 1"
                ),
                params![coll, path],
                row,
            )
            .optional()
        })
    }

    pub fn exists(&self, coll: &str, path: &str) -> bool {
        matches!(self.get_by_path(coll, path), Ok(Some(_)))
    }

    /// Paths of every live document in `coll`.
    pub fn paths(&self, coll: &str) -> Result<Vec<String>, String> {
        self.with(|c| {
            let mut st =
                c.prepare("SELECT path FROM docs WHERE coll = ?1 AND deleted = 0 ORDER BY path")?;
            let out = st.query_map([coll], |r| r.get(0))?.collect();
            out
        })
    }

    /// Live `(path, content)` pairs for every note (index rebuilds).
    pub fn notes(&self, coll: &str) -> Result<Vec<(String, String)>, String> {
        self.with(|c| {
            let mut st =
                c.prepare("SELECT path, content FROM docs WHERE coll = ?1 AND deleted = 0")?;
            let out = st.query_map([coll], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
            out
        })
    }

    /// Live rows whose path is `prefix` or lies under `prefix/`.
    pub fn under(&self, coll: &str, prefix: &str) -> Result<Vec<Row>, String> {
        let like = format!("{}/%", prefix.replace('%', "\\%").replace('_', "\\_"));
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {COLS} FROM docs WHERE coll = ?1 AND deleted = 0 \
                 AND (path = ?2 OR path LIKE ?3 ESCAPE '\\')"
            ))?;
            let out = st.query_map(params![coll, prefix, like], row)?.collect();
            out
        })
    }

    pub fn dirty(&self) -> Result<Vec<Row>, String> {
        self.with(|c| {
            let mut st = c.prepare(&format!("SELECT {COLS} FROM docs WHERE dirty = 1"))?;
            let out = st.query_map([], row)?.collect();
            out
        })
    }

    /// `(id, ver, dirty)` for every row in `coll` (reconcile bookkeeping).
    pub fn versions(&self, coll: &str) -> Result<Vec<(String, i64, bool)>, String> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, ver, dirty FROM docs WHERE coll = ?1")?;
            let out = st
                .query_map([coll], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect();
            out
        })
    }

    pub fn bytes(&self, coll: &str, id: &str) -> Result<Option<Vec<u8>>, String> {
        self.with(|c| {
            c.query_row(
                "SELECT bytes FROM docs WHERE coll = ?1 AND id = ?2",
                params![coll, id],
                |r| r.get(0),
            )
            .optional()
            .map(Option::flatten)
        })
    }

    pub fn set_bytes(&self, coll: &str, id: &str, bytes: &[u8]) -> Result<(), String> {
        self.with(|c| {
            c.execute(
                "UPDATE docs SET bytes = ?3 WHERE coll = ?1 AND id = ?2",
                params![coll, id, bytes],
            )
            .map(|_| ())
        })
    }

    // -- local edits (always mark dirty) ------------------------------------

    /// Creates a new local document (never on the server yet). Returns its id.
    pub fn insert(
        &self,
        coll: &str,
        path: &str,
        content: &str,
        bytes: Option<&[u8]>,
    ) -> Result<String, String> {
        let id = new_doc_id();
        self.with(|c| {
            c.execute(
                "INSERT INTO docs (coll, id, path, content, dirty, bytes) VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![coll, id, path, content, bytes],
            )
        })?;
        Ok(id)
    }

    /// Writes a note's text, creating the note if `path` is new.
    pub fn write(&self, coll: &str, path: &str, content: &str) -> Result<(), String> {
        match self.get_by_path(coll, path)? {
            Some(r) if r.content == content => Ok(()),
            Some(r) => self.with(|c| {
                c.execute(
                    "UPDATE docs SET content = ?3, dirty = 1 WHERE coll = ?1 AND id = ?2",
                    params![coll, r.id, content],
                )
                .map(|_| ())
            }),
            None => self.insert(coll, path, content, None).map(|_| ()),
        }
    }

    pub fn rename(&self, coll: &str, id: &str, new_path: &str) -> Result<(), String> {
        self.with(|c| {
            c.execute(
                "UPDATE docs SET path = ?3, dirty = 1 WHERE coll = ?1 AND id = ?2",
                params![coll, id, new_path],
            )
            .map(|_| ())
        })
    }

    /// Deletes locally: a never-synced row just disappears; a synced one waits
    /// (`deleted`) until the server delete succeeds.
    pub fn delete(&self, coll: &str, id: &str) -> Result<(), String> {
        self.with(|c| {
            c.execute(
                "DELETE FROM docs WHERE coll = ?1 AND id = ?2 AND ver = 0",
                params![coll, id],
            )?;
            c.execute(
                "UPDATE docs SET deleted = 1, dirty = 1 WHERE coll = ?1 AND id = ?2",
                params![coll, id],
            )
            .map(|_| ())
        })
    }

    // -- sync bookkeeping ---------------------------------------------------

    /// Records a successful push of `pushed` at server version `ver`. The row
    /// stays dirty if it was edited again while the request was in flight.
    pub fn ack_push(&self, pushed: &Row, ver: i64) -> Result<(), String> {
        self.with(|c| {
            c.execute(
                "UPDATE docs SET ver = ?3, base = ?4, base_path = ?5,
                     dirty = (content != ?4 OR path != ?5 OR deleted != 0)
                 WHERE coll = ?1 AND id = ?2",
                params![pushed.coll, pushed.id, ver, pushed.content, pushed.path],
            )
            .map(|_| ())
        })
    }

    /// Removes a row whose server delete went through (or was already gone).
    pub fn ack_delete(&self, coll: &str, id: &str) -> Result<(), String> {
        self.with(|c| {
            c.execute(
                "DELETE FROM docs WHERE coll = ?1 AND id = ?2 AND deleted = 1",
                params![coll, id],
            )
            .map(|_| ())
        })
    }

    /// After a refused push: adopt the server's version as the new base while
    /// keeping (possibly merged) local `content`/`path`, still dirty, so the
    /// next push sends it with `If-Match: ver`. `ver = 0` means the server copy
    /// is gone and the row should be re-created.
    pub fn rebase(&self, r: &Row, content: &str, path: &str, remote: Option<&Remote>) -> Result<(), String> {
        let (ver, base, base_path) = match remote {
            Some(rm) => (rm.ver, rm.content, rm.path),
            None => (0, "", ""),
        };
        self.with(|c| {
            c.execute(
                "UPDATE docs SET content = ?3, path = ?4, ver = ?5, base = ?6, base_path = ?7,
                     dirty = 1, deleted = 0
                 WHERE coll = ?1 AND id = ?2",
                params![r.coll, r.id, content, path, ver, base, base_path],
            )
            .map(|_| ())
        })
    }

    /// Applies a server document unless the local row has unpushed edits (the
    /// push will merge those) or is already at this version. Returns the
    /// row's previous path (`Some(None)` if it was new) when anything changed.
    pub fn apply_remote(&self, coll: &str, rm: &Remote) -> Result<Option<Option<String>>, String> {
        let existing = self.get(coll, rm.id)?;
        match &existing {
            Some(r) if r.dirty || r.ver >= rm.ver => return Ok(None),
            _ => {}
        }
        self.force_remote(coll, rm)?;
        Ok(Some(existing.map(|r| r.path)))
    }

    /// Replaces the local row with the server document, dropping local edits.
    pub fn force_remote(&self, coll: &str, rm: &Remote) -> Result<(), String> {
        self.with(|c| {
            // Cached attachment bytes are stale once the version changes.
            c.execute(
                "INSERT INTO docs (coll, id, path, content, base, base_path, ver, dirty, deleted)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?3, ?5, 0, 0)
                 ON CONFLICT (coll, id) DO UPDATE SET path = ?3, content = ?4, base = ?4,
                     base_path = ?3, ver = ?5, dirty = 0, deleted = 0,
                     bytes = CASE WHEN docs.ver = ?5 THEN docs.bytes END",
                params![coll, rm.id, rm.path, rm.content, rm.ver],
            )
            .map(|_| ())
        })
    }

    /// Drops a document the server deleted, unless it has unpushed local edits
    /// (then the push re-creates it — an edit beats a concurrent delete).
    /// Returns its path if it was live.
    pub fn apply_remote_delete(&self, coll: &str, id: &str) -> Result<Option<String>, String> {
        let Some(r) = self.get(coll, id)? else {
            return Ok(None);
        };
        if r.dirty && !r.deleted {
            return Ok(None);
        }
        self.with(|c| {
            c.execute("DELETE FROM docs WHERE coll = ?1 AND id = ?2", params![coll, id])
        })?;
        Ok((!r.deleted).then_some(r.path))
    }

    /// Two devices can create the same path offline. Every device renames the
    /// same loser (the higher id) to the same deterministic name, so the fix
    /// converges instead of ping-ponging. Returns `(old, new)` paths renamed.
    pub fn fix_collisions(&self, coll: &str) -> Result<Vec<(String, String)>, String> {
        let dupes: Vec<(String, String)> = self.with(|c| {
            let mut st = c.prepare(
                "SELECT d.path, d.id FROM docs d WHERE d.coll = ?1 AND d.deleted = 0 AND EXISTS (
                     SELECT 1 FROM docs o WHERE o.coll = d.coll AND o.path = d.path
                     AND o.deleted = 0 AND o.id < d.id)",
            )?;
            let out = st.query_map([coll], |r| Ok((r.get(0)?, r.get(1)?)))?.collect();
            out
        })?;
        let mut renamed = Vec::new();
        for (path, id) in dupes {
            let tag = &id[id.len().saturating_sub(4)..];
            let new_path = with_suffix(&path, &format!(" ({tag})"));
            self.rename(coll, &id, &new_path)?;
            renamed.push((path, new_path));
        }
        Ok(renamed)
    }
}

/// Inserts `suffix` before the extension of the last path segment:
/// `a/Note.md` + ` (x)` → `a/Note (x).md`.
pub fn with_suffix(path: &str, suffix: &str) -> String {
    let (dir, name) = match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    };
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{dir}{}{suffix}{}", &name[..dot], &name[dot..]),
        _ => format!("{dir}{name}{suffix}"),
    }
}
