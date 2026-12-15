//! SQLite access layer.
//!
//! - Every query goes through [`Db::run`] into `spawn_blocking`, so tokio worker threads are never blocked;
//! - A poisoned Mutex is recovered directly (`into_inner`), so a single panicking request can't take down the whole service.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;

use crate::web::AppError;

/// List endpoints return only the first N chars of a text item as a preview; the full text is served by `GET /api/items/{b}/{id}/text`.
pub const PREVIEW_CHARS: usize = 500;

/// Columns used by list queries: text is selected as the first PREVIEW_CHARS+1 chars so truncation can be detected.
const ITEM_COLS: &str = "id, board, kind, name, mime, size, x, y, z, w, h, expires, created, \
                         substr(text, 1, 501) AS text";

const SCHEMA: &str = "
    PRAGMA journal_mode=WAL;
    PRAGMA synchronous=NORMAL;
    CREATE TABLE IF NOT EXISTS boards (
        id      TEXT PRIMARY KEY,
        name    TEXT NOT NULL,
        created INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS items (
        id      TEXT PRIMARY KEY,
        board   TEXT NOT NULL,
        kind    TEXT NOT NULL,
        name    TEXT NOT NULL,
        mime    TEXT NOT NULL,
        size    INTEGER NOT NULL DEFAULT 0,
        x       REAL NOT NULL DEFAULT 60,
        y       REAL NOT NULL DEFAULT 60,
        z       INTEGER NOT NULL DEFAULT 0,
        w       REAL NOT NULL DEFAULT 0,
        h       REAL NOT NULL DEFAULT 0,
        expires INTEGER NOT NULL DEFAULT 0,
        created INTEGER NOT NULL,
        text    TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_items_board   ON items(board);
    CREATE INDEX IF NOT EXISTS idx_items_expires ON items(expires) WHERE expires > 0;
";

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    /// Run a database operation on the blocking thread pool.
    pub async fn run<T, F>(&self, f: F) -> Result<T, AppError>
    where
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            f(&mut guard)
        })
        .await
        .map_err(|e| AppError::internal(format!("db task: {e}")))?
        .map_err(AppError::from)
    }

    /// Synchronous variant: only used at startup (before requests are accepted).
    pub fn run_blocking<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut guard = self.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut guard)
    }
}

// ---------------- Data model ----------------

#[derive(Serialize)]
pub struct Item {
    pub id: String,
    pub board: String,
    pub kind: String, // "file" | "text"
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub x: f64,
    pub y: f64,
    pub z: i64,
    pub w: f64,
    pub h: f64,
    /// Unix seconds; 0 = never expires
    pub expires: i64,
    pub created: i64,
    /// Preview of a text item (at most PREVIEW_CHARS chars)
    pub text: String,
    /// Whether the preview was truncated; if true the frontend must fetch the full text before editing
    pub truncated: bool,
    pub url: String,
}

fn item_row(row: &Row) -> rusqlite::Result<Item> {
    let id: String = row.get("id")?;
    let board: String = row.get("board")?;
    let raw: Option<String> = row.get("text")?;
    let (text, truncated) = preview(raw.unwrap_or_default());
    Ok(Item {
        url: format!("/api/download/{board}/{id}"),
        id,
        board,
        kind: row.get("kind")?,
        name: row.get("name")?,
        mime: row.get("mime")?,
        size: row.get("size")?,
        x: row.get("x")?,
        y: row.get("y")?,
        z: row.get("z")?,
        w: row.get("w")?,
        h: row.get("h")?,
        expires: row.get("expires")?,
        created: row.get("created")?,
        text,
        truncated,
    })
}

fn preview(mut s: String) -> (String, bool) {
    match s.char_indices().nth(PREVIEW_CHARS) {
        Some((idx, _)) => {
            s.truncate(idx);
            (s, true)
        }
        None => (s, false),
    }
}

// ---------------- Queries ----------------

pub fn board_exists(c: &Connection, board: &str) -> rusqlite::Result<bool> {
    c.query_row("SELECT 1 FROM boards WHERE id=?1", params![board], |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
}

/// Non-expired items on the current board
pub fn list_items(c: &Connection, board: &str, now: i64) -> rusqlite::Result<Vec<Item>> {
    let sql = format!(
        "SELECT {ITEM_COLS} FROM items
         WHERE board=?1 AND (expires=0 OR expires>?2)
         ORDER BY z ASC, created ASC"
    );
    let mut stmt = c.prepare(&sql)?;
    let items = stmt
        .query_map(params![board, now], item_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(items)
}

pub fn get_item(c: &Connection, board: &str, id: &str) -> rusqlite::Result<Option<Item>> {
    let sql = format!("SELECT {ITEM_COLS} FROM items WHERE id=?1 AND board=?2");
    c.query_row(&sql, params![id, board], item_row).optional()
}

/// z-order for a new item: current max z + 1
pub fn next_z(c: &Connection, board: &str) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT COALESCE(MAX(z), 0) + 1 FROM items WHERE board=?1",
        params![board],
        |r| r.get(0),
    )
}

/// Fields needed to insert an item
pub struct NewItem {
    pub id: String,
    pub board: String,
    pub kind: &'static str,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub x: f64,
    pub y: f64,
    pub expires: i64,
    pub created: i64,
    pub text: Option<String>,
}

/// Compute z, insert, and read the full item back in a single transaction
pub fn insert_item(c: &mut Connection, n: NewItem) -> rusqlite::Result<Item> {
    let tx = c.transaction()?;
    let z = next_z(&tx, &n.board)?;
    tx.execute(
        "INSERT INTO items (id, board, kind, name, mime, size, x, y, z, w, h, expires, created, text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10, ?11, ?12)",
        params![
            n.id, n.board, n.kind, n.name, n.mime, n.size, n.x, n.y, z, n.expires, n.created, n.text
        ],
    )?;
    let item = get_item(&tx, &n.board, &n.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    tx.commit()?;
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_truncates_by_chars() {
        let s = "字".repeat(PREVIEW_CHARS + 1);
        let (p, t) = preview(s);
        assert!(t);
        assert_eq!(p.chars().count(), PREVIEW_CHARS);

        let (p, t) = preview("短文本".to_string());
        assert!(!t);
        assert_eq!(p, "短文本");
    }
}
