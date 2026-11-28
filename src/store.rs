use crate::config::AppConfig;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Content type of a stored clipboard entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipKind {
    Text,
    Html,
    Image,
}

impl ClipKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ClipKind::Text => "text",
            ClipKind::Html => "html",
            ClipKind::Image => "image",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "html" => ClipKind::Html,
            "image" => ClipKind::Image,
            _ => ClipKind::Text,
        }
    }
}

/// A persisted clipboard history item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipItem {
    pub id: i64,
    pub kind: ClipKind,
    pub content_hash: String,
    pub text_content: Option<String>,
    pub html_content: Option<String>,
    pub mime_type: String,
    pub blob_path: Option<String>,
    pub pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ClipItem {
    /// Returns a compact preview string suitable for display in a card.
    pub fn preview_text(&self, max_chars: usize) -> String {
        match &self.text_content {
            Some(text) => {
                let normalized = text.trim();
                let mut out = String::new();
                for (count, ch) in normalized.chars().enumerate() {
                    if count >= max_chars {
                        out.push('…');
                        break;
                    }
                    out.push(ch);
                }
                out
            }
            None => match self.kind {
                ClipKind::Image => format!("[Image: {}]", self.mime_type),
                _ => String::new(),
            },
        }
    }
}

/// SQLite-backed clipboard history store with deduplication and blob cleanup.
pub struct ClipStore {
    conn: Connection,
    blobs_dir: PathBuf,
    max_unpinned_items: usize,
}

impl ClipStore {
    /// Opens or initializes the SQLite database at the configured path.
    pub fn open(config: &AppConfig) -> rusqlite::Result<Self> {
        let _ = config.ensure_dirs();
        let conn = Connection::open(&config.db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT NOT NULL,
                content_hash TEXT NOT NULL UNIQUE,
                text_content TEXT,
                html_content TEXT,
                mime_type TEXT NOT NULL,
                blob_path TEXT,
                pinned INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_items_order
                ON items (pinned DESC, updated_at DESC, id DESC);",
        )?;
        Ok(Self {
            conn,
            blobs_dir: config.blobs_dir.clone(),
            max_unpinned_items: config.max_unpinned_items,
        })
    }

    /// Inserts or promotes a text/HTML clipboard item.
    pub fn upsert_text(&mut self, text: &str, html: Option<&str>) -> rusqlite::Result<Option<i64>> {
        if text.is_empty() && html.is_none_or(str::is_empty) {
            return Ok(None);
        }
        let kind = if html.is_some() {
            ClipKind::Html
        } else {
            ClipKind::Text
        };
        let mut hasher = Sha256::new();
        hasher.update(kind.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(text.as_bytes());
        if let Some(h) = html {
            hasher.update(b"\0");
            hasher.update(h.as_bytes());
        }
        let hash = hex::encode(hasher.finalize());
        let now = unix_now_ms();
        let mime = if html.is_some() {
            "text/html"
        } else {
            "text/plain;charset=utf-8"
        };

        let id = self.upsert_row(
            kind,
            &hash,
            Some(text),
            html,
            mime,
            None,
            now,
        )?;
        self.prune_excess()?;
        Ok(Some(id))
    }

    /// Inserts or promotes an image clipboard item, saving bytes to a blob file.
    pub fn upsert_image(&mut self, mime: &str, bytes: &[u8]) -> rusqlite::Result<Option<i64>> {
        if bytes.is_empty() {
            return Ok(None);
        }
        let mut hasher = Sha256::new();
        hasher.update(b"image\0");
        hasher.update(mime.as_bytes());
        hasher.update(b"\0");
        hasher.update(bytes);
        let hash = hex::encode(hasher.finalize());

        let ext = match mime {
            "image/jpeg" | "image/jpg" => "jpg",
            "image/webp" => "webp",
            _ => "png",
        };
        let blob_path = self.blobs_dir.join(format!("{hash}.{ext}"));
        if !blob_path.exists() {
            let _ = std::fs::create_dir_all(&self.blobs_dir);
            if std::fs::write(&blob_path, bytes).is_err() {
                return Ok(None);
            }
        }

        let now = unix_now_ms();
        let blob_str = blob_path.to_string_lossy().into_owned();
        let id = self.upsert_row(
            ClipKind::Image,
            &hash,
            None,
            None,
            mime,
            Some(&blob_str),
            now,
        )?;
        self.prune_excess()?;
        Ok(Some(id))
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_row(
        &self,
        kind: ClipKind,
        hash: &str,
        text: Option<&str>,
        html: Option<&str>,
        mime: &str,
        blob_path: Option<&str>,
        now: i64,
    ) -> rusqlite::Result<i64> {
        let existing_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM items WHERE content_hash = ?1",
                params![hash],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(id) = existing_id {
            self.conn.execute(
                "UPDATE items SET updated_at = ?1 WHERE id = ?2",
                params![now, id],
            )?;
            return Ok(id);
        }

        self.conn.execute(
            "INSERT INTO items (kind, content_hash, text_content, html_content, mime_type, blob_path, pinned, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
            params![kind.as_str(), hash, text, html, mime, blob_path, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Lists clipboard items ordered with pinned entries first, then most recently used.
    pub fn list(&self, query: Option<&str>, limit: usize) -> rusqlite::Result<Vec<ClipItem>> {
        let filter = query.map(str::trim).filter(|q| !q.is_empty());
        let mut items = Vec::new();
        if let Some(q) = filter {
            let like = format!("%{}%", q.to_lowercase());
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, content_hash, text_content, html_content, mime_type, blob_path, pinned, created_at, updated_at
                 FROM items
                 WHERE LOWER(COALESCE(text_content, '')) LIKE ?1 OR LOWER(mime_type) LIKE ?1
                 ORDER BY pinned DESC, updated_at DESC, id DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![like, limit as i64], map_row)?;
            for row in rows {
                items.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, content_hash, text_content, html_content, mime_type, blob_path, pinned, created_at, updated_at
                 FROM items
                 ORDER BY pinned DESC, updated_at DESC, id DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], map_row)?;
            for row in rows {
                items.push(row?);
            }
        }
        Ok(items)
    }

    /// Fetches a single clipboard entry by ID.
    pub fn get(&self, id: i64) -> rusqlite::Result<Option<ClipItem>> {
        self.conn
            .query_row(
                "SELECT id, kind, content_hash, text_content, html_content, mime_type, blob_path, pinned, created_at, updated_at
                 FROM items WHERE id = ?1",
                params![id],
                map_row,
            )
            .optional()
    }

    /// Updates `updated_at` when an item is re-selected for pasting.
    pub fn touch(&self, id: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE items SET updated_at = ?1 WHERE id = ?2",
            params![unix_now_ms(), id],
        )?;
        Ok(())
    }

    /// Toggles the pinned status of an entry and returns the new pinned state.
    pub fn toggle_pin(&self, id: i64) -> rusqlite::Result<Option<bool>> {
        let current: Option<i64> = self
            .conn
            .query_row(
                "SELECT pinned FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(curr) = current else {
            return Ok(None);
        };
        let next = if curr == 0 { 1 } else { 0 };
        self.conn.execute(
            "UPDATE items SET pinned = ?1 WHERE id = ?2",
            params![next, id],
        )?;
        Ok(Some(next == 1))
    }

    /// Deletes a single entry and removes any unreferenced image blob.
    pub fn delete(&self, id: i64) -> rusqlite::Result<()> {
        let blob: Option<String> = self
            .conn
            .query_row(
                "SELECT blob_path FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        self.conn.execute("DELETE FROM items WHERE id = ?1", params![id])?;
        if let Some(path) = blob {
            remove_if_unreferenced(&self.conn, Path::new(&path));
        }
        Ok(())
    }

    /// Clears all unpinned entries while keeping pinned items intact.
    pub fn clear_unpinned(&self) -> rusqlite::Result<usize> {
        let mut stmt = self
            .conn
            .prepare("SELECT blob_path FROM items WHERE pinned = 0 AND blob_path IS NOT NULL")?;
        let paths: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        let deleted = self
            .conn
            .execute("DELETE FROM items WHERE pinned = 0", [])?;
        for path in paths {
            remove_if_unreferenced(&self.conn, Path::new(&path));
        }
        Ok(deleted)
    }

    /// Returns total count of stored items.
    pub fn count(&self) -> rusqlite::Result<usize> {
        let c: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))?;
        Ok(c.max(0) as usize)
    }

    fn prune_excess(&self) -> rusqlite::Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT id, blob_path FROM items
             WHERE pinned = 0
             ORDER BY updated_at DESC, id DESC
             LIMIT -1 OFFSET ?1",
        )?;
        let stale: Vec<(i64, Option<String>)> = stmt
            .query_map(params![self.max_unpinned_items as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        for (id, blob) in stale {
            self.conn.execute("DELETE FROM items WHERE id = ?1", params![id])?;
            if let Some(path) = blob {
                remove_if_unreferenced(&self.conn, Path::new(&path));
            }
        }
        Ok(())
    }
}

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipItem> {
    let kind_str: String = row.get(1)?;
    let pinned_int: i64 = row.get(7)?;
    Ok(ClipItem {
        id: row.get(0)?,
        kind: ClipKind::from_str(&kind_str),
        content_hash: row.get(2)?,
        text_content: row.get(3)?,
        html_content: row.get(4)?,
        mime_type: row.get(5)?,
        blob_path: row.get(6)?,
        pinned: pinned_int != 0,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn remove_if_unreferenced(conn: &Connection, path: &Path) {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM items WHERE blob_path = ?1",
            params![path.to_string_lossy()],
            |row| row.get(0),
        )
        .unwrap_or(1);
    if count == 0 {
        let _ = std::fs::remove_file(path);
    }
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn temp_config(dir: &TempDir) -> AppConfig {
        let mut cfg = AppConfig::load();
        cfg.data_dir = dir.path().to_path_buf();
        cfg.blobs_dir = dir.path().join("blobs");
        cfg.db_path = dir.path().join("history.db");
        cfg.socket_path = dir.path().join("sock");
        cfg.max_unpinned_items = 3;
        cfg
    }

    #[test]
    fn deduplicates_and_preserves_pinned_on_clear() {
        let tmp = TempDir::new().unwrap();
        let cfg = temp_config(&tmp);
        let mut store = ClipStore::open(&cfg).unwrap();

        let id1 = store.upsert_text("hello", None).unwrap().unwrap();
        let id2 = store.upsert_text("world", None).unwrap().unwrap();
        let id1_again = store.upsert_text("hello", None).unwrap().unwrap();
        assert_eq!(id1, id1_again);

        assert_eq!(store.toggle_pin(id2).unwrap(), Some(true));
        store.clear_unpinned().unwrap();

        let items = store.list(None, 50).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, id2);
        assert!(items[0].pinned);
    }

    #[test]
    fn prunes_oldest_unpinned_items_only() {
        let tmp = TempDir::new().unwrap();
        let cfg = temp_config(&tmp);
        let mut store = ClipStore::open(&cfg).unwrap();

        let pinned_id = store.upsert_text("keep-me", None).unwrap().unwrap();
        store.toggle_pin(pinned_id).unwrap();
        store.upsert_text("one", None).unwrap();
        store.upsert_text("two", None).unwrap();
        store.upsert_text("three", None).unwrap();
        store.upsert_text("four", None).unwrap();

        let items = store.list(None, 50).unwrap();
        assert_eq!(items.len(), 4); // 1 pinned + 3 unpinned
        assert!(items.iter().any(|i| i.id == pinned_id));
        assert!(!items.iter().any(|i| i.text_content.as_deref() == Some("one")));
    }
}
