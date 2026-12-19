use crate::config::AppConfig;
use image::imageops::FilterType;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const THUMB_MAX_WIDTH: u32 = 360;
const THUMB_MAX_HEIGHT: u32 = 150;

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

/// A full persisted clipboard history item (loaded on demand when pasting).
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

/// Lightweight clipboard entry used for fast UI list rendering without loading multi-MB payloads.
#[derive(Debug, Clone)]
pub struct ClipSummary {
    pub id: i64,
    pub kind: ClipKind,
    pub content_hash: String,
    pub preview: String,
    pub blob_path: Option<String>,
    pub pinned: bool,
}

/// Pre-hashed text/HTML payload prepared outside the SQLite mutex.
#[derive(Debug, Clone)]
pub struct PreparedText {
    pub kind: ClipKind,
    pub hash: String,
    pub text: String,
    pub html: Option<String>,
    pub mime: &'static str,
}

/// Pre-hashed and persisted image blob + cached thumbnail prepared outside the SQLite mutex.
#[derive(Debug, Clone)]
pub struct PreparedImage {
    pub hash: String,
    pub mime: String,
    pub blob_path: PathBuf,
    pub thumb_path: Option<PathBuf>,
}

/// Formats a compact preview string suitable for display in a card.
pub fn make_preview_text(
    kind: &ClipKind,
    mime_type: &str,
    text: Option<&str>,
    max_chars: usize,
) -> String {
    match text {
        Some(t) => {
            let normalized = t.trim();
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
        None => match kind {
            ClipKind::Image => format!("[Image: {mime_type}]"),
            _ => String::new(),
        },
    }
}

/// Computes hash for a text/HTML payload outside the DB mutex.
pub fn prepare_text(text: &str, html: Option<&str>) -> Option<PreparedText> {
    if text.is_empty() && html.is_none_or(str::is_empty) {
        return None;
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
    let mime = if html.is_some() {
        "text/html"
    } else {
        "text/plain;charset=utf-8"
    };
    Some(PreparedText {
        kind,
        hash,
        text: text.to_string(),
        html: html.map(str::to_string),
        mime,
    })
}

/// Hashes image bytes, writes the blob file, and pre-generates a small PNG thumbnail outside the DB mutex.
pub fn prepare_image_blob(
    blobs_dir: &Path,
    thumbs_dir: &Path,
    mime: &str,
    bytes: &[u8],
) -> Option<PreparedImage> {
    if bytes.is_empty() {
        return None;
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
    let blob_path = blobs_dir.join(format!("{hash}.{ext}"));
    if !blob_path.exists() {
        if let Err(err) = std::fs::create_dir_all(blobs_dir) {
            eprintln!("Failed to create blobs dir {:?}: {err}", blobs_dir);
            return None;
        }
        let tmp_path = blobs_dir.join(format!(".{hash}.{ext}.tmp"));
        if let Err(err) = std::fs::write(&tmp_path, bytes) {
            eprintln!("Failed to write image blob temp {:?}: {err}", tmp_path);
            return None;
        }
        if let Err(err) = std::fs::rename(&tmp_path, &blob_path) {
            let _ = std::fs::remove_file(&tmp_path);
            eprintln!("Failed to finalize image blob {:?}: {err}", blob_path);
            return None;
        }
    }

    let thumb_path = generate_thumbnail_from_bytes(thumbs_dir, &hash, bytes);

    Some(PreparedImage {
        hash,
        mime: mime.to_string(),
        blob_path,
        thumb_path,
    })
}

/// Generates (or returns existing) small thumbnail PNG for an image hash.
pub fn generate_thumbnail_from_bytes(
    thumbs_dir: &Path,
    content_hash: &str,
    bytes: &[u8],
) -> Option<PathBuf> {
    let thumb_path = thumbs_dir.join(format!("{content_hash}.png"));
    if thumb_path.exists() {
        return Some(thumb_path);
    }
    let _ = std::fs::create_dir_all(thumbs_dir);
    let img = image::load_from_memory(bytes).ok()?;
    let thumb = img.resize(THUMB_MAX_WIDTH, THUMB_MAX_HEIGHT, FilterType::Triangle);
    let tmp_path = thumbs_dir.join(format!(".{content_hash}.png.tmp"));
    if thumb
        .save_with_format(&tmp_path, image::ImageFormat::Png)
        .is_ok()
        && std::fs::rename(&tmp_path, &thumb_path).is_ok()
    {
        return Some(thumb_path);
    }
    let _ = std::fs::remove_file(&tmp_path);
    None
}

/// Ensures a thumbnail exists for an already-persisted blob file (used lazily for legacy items).
pub fn ensure_thumbnail_for_blob(
    thumbs_dir: &Path,
    content_hash: &str,
    blob_path: &Path,
) -> Option<PathBuf> {
    let thumb_path = thumbs_dir.join(format!("{content_hash}.png"));
    if thumb_path.exists() {
        return Some(thumb_path);
    }
    let bytes = std::fs::read(blob_path).ok()?;
    generate_thumbnail_from_bytes(thumbs_dir, content_hash, &bytes)
}

/// SQLite-backed clipboard history store with deduplication and blob/thumbnail cleanup.
pub struct ClipStore {
    conn: Connection,
    blobs_dir: PathBuf,
    thumbs_dir: PathBuf,
    max_unpinned_items: usize,
}

impl ClipStore {
    /// Opens or initializes the SQLite database at the configured path.
    pub fn open(config: &AppConfig) -> rusqlite::Result<Self> {
        let _ = config.ensure_dirs();
        let conn = Connection::open(&config.db_path)?;
        conn.pragma_update(None, "busy_timeout", 3000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "wal_autocheckpoint", 200)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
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
        let store = Self {
            conn,
            blobs_dir: config.blobs_dir.clone(),
            thumbs_dir: config.thumbs_dir.clone(),
            max_unpinned_items: config.max_unpinned_items,
        };
        store.checkpoint();
        Ok(store)
    }

    /// Runs a WAL checkpoint to keep history.db-wal compact.
    pub fn checkpoint(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    /// Inserts or promotes a pre-hashed text/HTML clipboard item.
    pub fn upsert_prepared_text(&mut self, prepared: &PreparedText) -> rusqlite::Result<i64> {
        let now = unix_now_ms();
        let id = self.upsert_row(
            prepared.kind.clone(),
            &prepared.hash,
            Some(&prepared.text),
            prepared.html.as_deref(),
            prepared.mime,
            None,
            now,
        )?;
        self.prune_excess()?;
        Ok(id)
    }

    /// Inserts or promotes a text/HTML clipboard item.
    #[allow(dead_code)]
    pub fn upsert_text(&mut self, text: &str, html: Option<&str>) -> rusqlite::Result<Option<i64>> {
        let Some(prepared) = prepare_text(text, html) else {
            return Ok(None);
        };
        self.upsert_prepared_text(&prepared).map(Some)
    }

    /// Inserts or promotes a pre-prepared image clipboard item.
    pub fn upsert_prepared_image(&mut self, prepared: &PreparedImage) -> rusqlite::Result<i64> {
        let now = unix_now_ms();
        let blob_str = prepared.blob_path.to_string_lossy().into_owned();
        let id = self.upsert_row(
            ClipKind::Image,
            &prepared.hash,
            None,
            None,
            &prepared.mime,
            Some(&blob_str),
            now,
        )?;
        self.prune_excess()?;
        Ok(id)
    }

    /// Inserts or promotes an image clipboard item, saving bytes to a blob file.
    #[allow(dead_code)]
    pub fn upsert_image(&mut self, mime: &str, bytes: &[u8]) -> rusqlite::Result<Option<i64>> {
        let Some(prepared) = prepare_image_blob(&self.blobs_dir, &self.thumbs_dir, mime, bytes)
        else {
            return Ok(None);
        };
        self.upsert_prepared_image(&prepared).map(Some)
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

    /// Lists lightweight clipboard summaries ordered with pinned entries first, then most recently used.
    /// Supports full Unicode/Vietnamese case-insensitive search without loading multi-MB HTML payloads.
    pub fn list_summaries(
        &self,
        query: Option<&str>,
        limit: usize,
    ) -> rusqlite::Result<Vec<ClipSummary>> {
        let filter = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);

        let mut items = Vec::new();
        if let Some(q_lower) = filter {
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, content_hash, text_content, mime_type, blob_path, pinned, created_at, updated_at
                 FROM items
                 ORDER BY pinned DESC, updated_at DESC, id DESC",
            )?;
            let rows = stmt.query_map([], |row| {
                let id: i64 = row.get(0)?;
                let kind_str: String = row.get(1)?;
                let content_hash: String = row.get(2)?;
                let text_content: Option<String> = row.get(3)?;
                let mime_type: String = row.get(4)?;
                let blob_path: Option<String> = row.get(5)?;
                let pinned_int: i64 = row.get(6)?;
                let created_at: i64 = row.get(7)?;
                let updated_at: i64 = row.get(8)?;
                Ok((
                    id,
                    ClipKind::from_str(&kind_str),
                    content_hash,
                    text_content,
                    mime_type,
                    blob_path,
                    pinned_int != 0,
                    created_at,
                    updated_at,
                ))
            })?;

            for row in rows {
                let (
                    id,
                    kind,
                    content_hash,
                    text_content,
                    mime_type,
                    blob_path,
                    pinned,
                    created_at,
                    updated_at,
                ) = row?;
                let matched = text_content
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&q_lower))
                    || mime_type.to_lowercase().contains(&q_lower);
                if matched {
                    let preview =
                        make_preview_text(&kind, &mime_type, text_content.as_deref(), 220);
                    let _ = (created_at, updated_at);
                    items.push(ClipSummary {
                        id,
                        kind,
                        content_hash,
                        preview,
                        blob_path,
                        pinned,
                    });
                    if items.len() >= limit {
                        break;
                    }
                }
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, content_hash, SUBSTR(text_content, 1, 320), mime_type, blob_path, pinned, created_at, updated_at
                 FROM items
                 ORDER BY pinned DESC, updated_at DESC, id DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |row| {
                let id: i64 = row.get(0)?;
                let kind_str: String = row.get(1)?;
                let kind = ClipKind::from_str(&kind_str);
                let content_hash: String = row.get(2)?;
                let text_snip: Option<String> = row.get(3)?;
                let mime_type: String = row.get(4)?;
                let blob_path: Option<String> = row.get(5)?;
                let pinned_int: i64 = row.get(6)?;
                let created_at: i64 = row.get(7)?;
                let updated_at: i64 = row.get(8)?;
                let preview = make_preview_text(&kind, &mime_type, text_snip.as_deref(), 220);
                let _ = (created_at, updated_at);
                Ok(ClipSummary {
                    id,
                    kind,
                    content_hash,
                    preview,
                    blob_path,
                    pinned: pinned_int != 0,
                })
            })?;
            for row in rows {
                items.push(row?);
            }
        }
        Ok(items)
    }

    /// Fetches a single full clipboard entry by ID.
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

    /// Deletes a single entry and removes any unreferenced image blob & thumbnail.
    pub fn delete(&self, id: i64) -> rusqlite::Result<()> {
        let row: Option<(Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT blob_path, content_hash FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        self.conn
            .execute("DELETE FROM items WHERE id = ?1", params![id])?;
        if let Some((Some(path), hash)) = row {
            remove_if_unreferenced(&self.conn, Path::new(&path), &self.thumbs_dir, &hash);
        }
        Ok(())
    }

    /// Clears all unpinned entries while keeping pinned items intact.
    pub fn clear_unpinned(&self) -> rusqlite::Result<usize> {
        let mut stmt = self.conn.prepare(
            "SELECT blob_path, content_hash FROM items WHERE pinned = 0 AND blob_path IS NOT NULL",
        )?;
        let entries: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        let deleted = self
            .conn
            .execute("DELETE FROM items WHERE pinned = 0", [])?;
        for (path, hash) in entries {
            remove_if_unreferenced(&self.conn, Path::new(&path), &self.thumbs_dir, &hash);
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
            "SELECT id, blob_path, content_hash FROM items
             WHERE pinned = 0
             ORDER BY updated_at DESC, id DESC
             LIMIT -1 OFFSET ?1",
        )?;
        let stale: Vec<(i64, Option<String>, String)> = stmt
            .query_map(params![self.max_unpinned_items as i64], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);

        for (id, blob, hash) in stale {
            self.conn
                .execute("DELETE FROM items WHERE id = ?1", params![id])?;
            if let Some(path) = blob {
                remove_if_unreferenced(&self.conn, Path::new(&path), &self.thumbs_dir, &hash);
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

fn remove_if_unreferenced(conn: &Connection, path: &Path, thumbs_dir: &Path, hash: &str) {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM items WHERE blob_path = ?1",
            params![path.to_string_lossy()],
            |row| row.get(0),
        )
        .unwrap_or(1);
    if count == 0 {
        let _ = std::fs::remove_file(path);
        let thumb = thumbs_dir.join(format!("{hash}.png"));
        let _ = std::fs::remove_file(thumb);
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
    use image::{ImageBuffer, Rgba};
    use tempfile::TempDir;

    fn temp_config(dir: &TempDir) -> AppConfig {
        let mut cfg = AppConfig::load();
        cfg.data_dir = dir.path().to_path_buf();
        cfg.blobs_dir = dir.path().join("blobs");
        cfg.thumbs_dir = dir.path().join("thumbs");
        cfg.db_path = dir.path().join("history.db");
        cfg.socket_path = dir.path().join("sock");
        cfg.lock_path = dir.path().join("lock");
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

        let items = store.list_summaries(None, 50).unwrap();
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

        let items = store.list_summaries(None, 50).unwrap();
        assert_eq!(items.len(), 4);
        assert!(items.iter().any(|i| i.id == pinned_id));
        assert!(!items.iter().any(|i| i.preview == "one"));
    }

    #[test]
    fn supports_vietnamese_unicode_case_insensitive_search() {
        let tmp = TempDir::new().unwrap();
        let cfg = temp_config(&tmp);
        let mut store = ClipStore::open(&cfg).unwrap();

        store.upsert_text("Hòa Bình Đẹp Quá", None).unwrap();
        store.upsert_text("Hello World", None).unwrap();

        let res = store.list_summaries(Some("đẹp"), 20).unwrap();
        assert_eq!(res.len(), 1);
        assert!(res[0].preview.contains("Hòa Bình"));

        let res2 = store.list_summaries(Some("HÒA"), 20).unwrap();
        assert_eq!(res2.len(), 1);
    }

    #[test]
    fn image_blob_and_thumbnail_created_and_cleaned_up() {
        let tmp = TempDir::new().unwrap();
        let cfg = temp_config(&tmp);
        let mut store = ClipStore::open(&cfg).unwrap();

        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(64, 64, Rgba([255, 0, 128, 255]));
        let mut png_bytes = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();

        let prepared =
            prepare_image_blob(&cfg.blobs_dir, &cfg.thumbs_dir, "image/png", &png_bytes).unwrap();
        assert!(prepared.blob_path.exists());
        let thumb = prepared
            .thumb_path
            .as_ref()
            .expect("thumbnail should be generated");
        assert!(thumb.exists());

        let id = store.upsert_prepared_image(&prepared).unwrap();
        store.delete(id).unwrap();
        assert!(!prepared.blob_path.exists());
        assert!(!thumb.exists());
    }
}
