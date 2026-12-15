//! HTTP handlers.
//!
//! Design conventions: no accounts, anyone with the URL can read and write; anyone can delete a single item.
//! There are no board-level create / delete endpoints; the single board `default` is guaranteed to exist at startup.

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::{multipart::Field, Multipart, Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::{
    db::{self, Db, Item, NewItem},
    store::{new_id, Store, TempFile},
    web::{self, check_id, content_disposition, ApiResult, AppError},
};

pub const MB: u64 = 1024 * 1024;

/// Chunk size for reads during download / preview (ReaderStream defaults to only 4 KB)
const STREAM_CHUNK: usize = 64 * 1024;

/// Inline previews can be cached long-term: once a file id is generated its content never changes
const IMMUTABLE: &str = "private, max-age=31536000, immutable";

// ---------------- App state ----------------

pub struct App {
    pub db: Db,
    pub store: Store,
    /// Max single file size (bytes)
    pub max_upload: u64,
    /// Max single text item size (bytes)
    pub max_text: usize,
    /// Data version: incremented after every successful write, used as the item list ETag
    version: AtomicU64,
    /// Process boot id so old ETags are invalid after a restart
    boot: String,
}

pub type Shared = Arc<App>;

impl App {
    pub fn new(db: Db, store: Store, max_upload: u64, max_text: usize) -> Self {
        Self {
            db,
            store,
            max_upload,
            max_text,
            version: AtomicU64::new(0),
            boot: new_id(),
        }
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    fn etag(&self) -> String {
        format!("\"{}-{}\"", self.boot, self.version.load(Ordering::Relaxed))
    }

    async fn ensure_board(&self, board: &str) -> ApiResult<()> {
        check_id(board)?;
        let b = board.to_owned();
        if self.db.run(move |c| db::board_exists(c, &b)).await? {
            Ok(())
        } else {
            Err(AppError::not_found("board not found"))
        }
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ---------------- Expiry purge ----------------

/// Purge all expired items: delete database rows first (within a transaction), then the disk files.
/// That order means a failed file delete can't leave behind an item with a record but no file.
pub async fn purge_expired(app: &App) -> ApiResult<usize> {
    let now = now();
    let rows: Vec<(String, String, String)> = app
        .db
        .run(move |c| {
            let tx = c.transaction()?;
            let rows = {
                let mut stmt =
                    tx.prepare("SELECT id, board, kind FROM items WHERE expires>0 AND expires<=?1")?;
                let rows = stmt
                    .query_map(params![now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            tx.execute("DELETE FROM items WHERE expires>0 AND expires<=?1", params![now])?;
            tx.commit()?;
            Ok(rows)
        })
        .await?;

    if rows.is_empty() {
        return Ok(0);
    }
    app.bump();
    for (id, board, kind) in &rows {
        if kind == "file" {
            app.store.remove(board, id).await;
        }
    }
    tracing::info!("purged {} expired item(s)", rows.len());
    Ok(rows.len())
}

pub async fn purge_now(State(app): State<Shared>) -> ApiResult<Json<Value>> {
    let n = purge_expired(&app).await?;
    Ok(Json(json!({ "ok": true, "purged": n })))
}

// ---------------- Item list ----------------

/// `GET /api/boards/{board}/items`
///
/// Supports `If-None-Match`: returns 304 when nothing changed, so the frontend's 5-second poll basically generates no traffic.
pub async fn list_items(
    State(app): State<Shared>,
    Path(board): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    check_id(&board)?;

    // Read the version before querying: if a write lands during the query, the next poll sees a different version and refetches
    let etag = app.etag();
    let cache = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, "no-cache".to_string()),
    ];
    let client_tag = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok());
    if client_tag == Some(etag.as_str()) {
        return Ok((StatusCode::NOT_MODIFIED, cache).into_response());
    }

    let now = now();
    let items = app
        .db
        .run(move |c| {
            if !db::board_exists(c, &board)? {
                return Ok(None);
            }
            db::list_items(c, &board, now).map(Some)
        })
        .await?
        .ok_or_else(|| AppError::not_found("board not found"))?;

    Ok((cache, Json(items)).into_response())
}

// ---------------- File upload ----------------

/// `POST /api/boards/{board}/upload` (multipart: file, x, y, expires)
///
/// The file is streamed to a temp file and atomically renamed when done; if the client disconnects mid-request, [`TempFile`] cleans up the temp file.
pub async fn upload(
    State(app): State<Shared>,
    Path(board): Path<String>,
    mut mp: Multipart,
) -> ApiResult<Json<Item>> {
    app.ensure_board(&board).await?;

    let dir = app.store.board_dir(&board);
    tokio::fs::create_dir_all(&dir).await?;

    let id = new_id();
    let mut tmp: Option<TempFile> = None;
    let mut file_name: Option<String> = None;
    let mut mime: Option<String> = None;
    let mut size: u64 = 0;
    let (mut x, mut y, mut expires) = (60.0_f64, 60.0_f64, 0_i64);

    while let Some(mut field) = mp.next_field().await? {
        let field_name = field.name().unwrap_or("").to_owned();
        match field_name.as_str() {
            "file" => {
                if tmp.is_some() {
                    return Err(AppError::bad_request("一次请求只能上传一个文件"));
                }
                file_name = field.file_name().map(str::to_owned);
                mime = field.content_type().map(str::to_owned);

                let guard = TempFile::new(dir.join(format!(".{id}.tmp")));
                let mut f = tokio::fs::File::create(guard.path()).await?;
                while let Some(chunk) = field.chunk().await? {
                    size += chunk.len() as u64;
                    if size > app.max_upload {
                        return Err(AppError::too_large(format!(
                            "文件超过 {} MB 上限",
                            app.max_upload / MB
                        )));
                    }
                    f.write_all(&chunk).await?;
                }
                f.flush().await?;
                drop(f);
                tmp = Some(guard);
            }
            "x" => x = web::coord(parse_field(field, "x").await?)?,
            "y" => y = web::coord(parse_field(field, "y").await?)?,
            "expires" => expires = web::expires(parse_field(field, "expires").await?)?,
            _ => {}
        }
    }

    let tmp = tmp.ok_or_else(|| AppError::bad_request("缺少 file 字段"))?;
    if size == 0 {
        return Err(AppError::bad_request("文件为空"));
    }

    let dest = app.store.path(&board, &id);
    tmp.persist(&dest)?;

    let new = NewItem {
        id,
        board,
        kind: "file",
        name: web::safe_name(file_name.as_deref().unwrap_or("unnamed")),
        mime: mime.unwrap_or_else(|| "application/octet-stream".to_string()),
        size: size as i64,
        x,
        y,
        expires,
        created: now(),
        text: None,
    };
    match app.db.run(move |c| db::insert_item(c, new)).await {
        Ok(item) => {
            app.bump();
            Ok(Json(item))
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&dest).await;
            Err(e)
        }
    }
}

async fn parse_field<T: std::str::FromStr>(field: Field<'_>, what: &str) -> ApiResult<T> {
    let s = field.text().await?;
    s.trim()
        .parse()
        .map_err(|_| AppError::bad_request(format!("invalid {what}")))
}

// ---------------- Text items ----------------

#[derive(Deserialize)]
pub struct TextIn {
    board: String,
    name: Option<String>,
    content: String,
    x: Option<f64>,
    y: Option<f64>,
    expires: Option<i64>,
}

fn check_text_len(app: &App, content: &str) -> ApiResult<()> {
    if content.len() > app.max_text {
        Err(AppError::too_large(format!(
            "文本超过 {} KB 上限",
            app.max_text / 1024
        )))
    } else {
        Ok(())
    }
}

/// `POST /api/text`
pub async fn create_text(State(app): State<Shared>, Json(body): Json<TextIn>) -> ApiResult<Json<Item>> {
    app.ensure_board(&body.board).await?;
    check_text_len(&app, &body.content)?;

    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(web::safe_name)
        .unwrap_or_else(|| "文本.txt".to_string());
    let name = if name.contains('.') { name } else { format!("{name}.txt") };

    let new = NewItem {
        id: new_id(),
        board: body.board,
        kind: "text",
        name,
        mime: "text/plain".to_string(),
        size: body.content.len() as i64,
        x: web::coord(body.x.unwrap_or(60.0))?,
        y: web::coord(body.y.unwrap_or(60.0))?,
        expires: web::expires(body.expires.unwrap_or(0))?,
        created: now(),
        text: Some(body.content),
    };
    let item = app.db.run(move |c| db::insert_item(c, new)).await?;
    app.bump();
    Ok(Json(item))
}

/// `GET /api/items/{board}/{id}/text`: read the full text (the list only has a preview)
pub async fn get_text(
    State(app): State<Shared>,
    Path((board, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    check_id(&board)?;
    check_id(&id)?;
    let text: Option<Option<String>> = app
        .db
        .run(move |c| {
            c.query_row(
                "SELECT text FROM items WHERE id=?1 AND board=?2 AND kind='text'",
                params![id, board],
                |r| r.get(0),
            )
            .optional()
        })
        .await?;
    let text = text.ok_or_else(|| AppError::not_found("text item not found"))?;
    Ok(Json(json!({ "text": text.unwrap_or_default() })))
}

#[derive(Deserialize)]
pub struct TextUpdate {
    content: String,
}

/// `PUT /api/items/{board}/{id}/text`
pub async fn update_text(
    State(app): State<Shared>,
    Path((board, id)): Path<(String, String)>,
    Json(body): Json<TextUpdate>,
) -> ApiResult<Json<Value>> {
    check_id(&board)?;
    check_id(&id)?;
    check_text_len(&app, &body.content)?;
    let size = body.content.len() as i64;
    let n = app
        .db
        .run(move |c| {
            c.execute(
                "UPDATE items SET text=?1, size=?2 WHERE id=?3 AND board=?4 AND kind='text'",
                params![body.content, size, id, board],
            )
        })
        .await?;
    if n == 0 {
        return Err(AppError::not_found("text item not found"));
    }
    app.bump();
    Ok(Json(json!({ "ok": true, "size": size })))
}

// ---------------- Position / rename / delete ----------------

#[derive(Deserialize)]
pub struct Patch {
    x: Option<f64>,
    y: Option<f64>,
    z: Option<i64>,
    w: Option<f64>,
    h: Option<f64>,
    /// Unix seconds, 0 = never expires
    expires: Option<i64>,
}

/// `PUT /api/items/{board}/{id}`: update every provided field in one SQL statement
pub async fn update_item(
    State(app): State<Shared>,
    Path((board, id)): Path<(String, String)>,
    Json(p): Json<Patch>,
) -> ApiResult<Json<Value>> {
    check_id(&board)?;
    check_id(&id)?;
    let x = web::opt_coord(p.x)?;
    let y = web::opt_coord(p.y)?;
    let w = web::opt_size(p.w)?;
    let h = web::opt_size(p.h)?;
    let expires = p.expires.map(web::expires).transpose()?;
    let z = p.z;

    let n = app
        .db
        .run(move |c| {
            c.execute(
                "UPDATE items SET
                    x = COALESCE(?1, x), y = COALESCE(?2, y),
                    w = COALESCE(?3, w), h = COALESCE(?4, h),
                    z = COALESCE(?5, z), expires = COALESCE(?6, expires)
                 WHERE id=?7 AND board=?8",
                params![x, y, w, h, z, expires, id, board],
            )
        })
        .await?;
    if n == 0 {
        return Err(AppError::not_found("item not found"));
    }
    app.bump();
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct RenameIn {
    name: Option<String>,
}

/// `PUT /api/items/{board}/{id}/name`
///
/// The on-disk filename uses only the id, so renaming only needs a database update.
pub async fn rename_item(
    State(app): State<Shared>,
    Path((board, id)): Path<(String, String)>,
    Json(body): Json<RenameIn>,
) -> ApiResult<Json<Value>> {
    check_id(&board)?;
    check_id(&id)?;
    let raw = body.name.unwrap_or_default();
    if raw.trim().is_empty() {
        return Err(AppError::bad_request("名称不能为空"));
    }
    let name = web::safe_name(&raw);
    let resp_name = name.clone();
    let n = app
        .db
        .run(move |c| {
            c.execute(
                "UPDATE items SET name=?1 WHERE id=?2 AND board=?3",
                params![name, id, board],
            )
        })
        .await?;
    if n == 0 {
        return Err(AppError::not_found("item not found"));
    }
    app.bump();
    Ok(Json(json!({ "ok": true, "name": resp_name })))
}

/// `DELETE /api/items/{board}/{id}`
pub async fn delete_item(
    State(app): State<Shared>,
    Path((board, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    check_id(&board)?;
    check_id(&id)?;
    let (b, i) = (board.clone(), id.clone());
    let kind: Option<String> = app
        .db
        .run(move |c| {
            let kind: Option<String> = c
                .query_row(
                    "SELECT kind FROM items WHERE id=?1 AND board=?2",
                    params![i, b],
                    |r| r.get(0),
                )
                .optional()?;
            if kind.is_some() {
                c.execute("DELETE FROM items WHERE id=?1 AND board=?2", params![i, b])?;
            }
            Ok(kind)
        })
        .await?;
    let kind = kind.ok_or_else(|| AppError::not_found("item not found"))?;
    app.bump();
    if kind == "file" {
        app.store.remove(&board, &id).await;
    }
    Ok(Json(json!({ "ok": true })))
}

// ---------------- Download / preview ----------------

struct Stored {
    kind: String,
    name: String,
    mime: String,
    text: Option<String>,
}

async fn load(app: &App, board: &str, id: &str) -> ApiResult<Stored> {
    check_id(board)?;
    check_id(id)?;
    let (b, i) = (board.to_owned(), id.to_owned());
    app.db
        .run(move |c| {
            c.query_row(
                "SELECT kind, name, mime, text FROM items WHERE id=?1 AND board=?2",
                params![i, b],
                |r| {
                    Ok(Stored {
                        kind: r.get(0)?,
                        name: r.get(1)?,
                        mime: r.get(2)?,
                        text: r.get(3)?,
                    })
                },
            )
            .optional()
        })
        .await?
        .ok_or_else(|| AppError::not_found("item not found"))
}

/// Open a disk file and return (streaming body, length)
async fn open_file(path: PathBuf) -> ApiResult<(Body, u64)> {
    let f = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::not_found("file missing on disk"))
        }
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata().await?.len();
    Ok((Body::from_stream(ReaderStream::with_capacity(f, STREAM_CHUNK)), len))
}

fn text_body(text: Option<String>) -> (Body, u64) {
    let bytes = text.unwrap_or_default().into_bytes();
    let len = bytes.len() as u64;
    (Body::from(bytes), len)
}

fn build(body: Body, len: u64, content_type: &str, extra: &[(header::HeaderName, HeaderValue)]) -> Response {
    let mut resp = Response::new(body);
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    for (k, v) in extra {
        h.insert(k.clone(), v.clone());
    }
    resp
}

/// `GET /api/download/{board}/{id}`: force an attachment download
pub async fn download(
    State(app): State<Shared>,
    Path((board, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let s = load(&app, &board, &id).await?;
    let (body, len, ct) = if s.kind == "text" {
        let (b, l) = text_body(s.text);
        (b, l, "text/plain; charset=utf-8".to_string())
    } else {
        let (b, l) = open_file(app.store.path(&board, &id)).await?;
        (b, l, s.mime)
    };
    Ok(build(
        body,
        len,
        &ct,
        &[
            (header::CONTENT_DISPOSITION, content_disposition("attachment", &s.name)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
    ))
}

/// Whitelist of types allowed to display inline in the browser; everything else is forced to download, so uploaded HTML etc. can't execute same-origin.
fn inline_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    Some(match base.as_str() {
        "image/png" => "image/png",
        "image/jpeg" | "image/jpg" => "image/jpeg",
        "image/gif" => "image/gif",
        "image/webp" => "image/webp",
        "image/avif" => "image/avif",
        "image/bmp" => "image/bmp",
        "image/x-icon" | "image/vnd.microsoft.icon" => "image/x-icon",
        "text/plain" => "text/plain; charset=utf-8",
        "application/pdf" => "application/pdf",
        _ => return None,
    })
}

/// `GET /api/view/{board}/{id}`: inline preview for whitelisted types (used for thumbnails), everything else forced to download
pub async fn view(
    State(app): State<Shared>,
    Path((board, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let s = load(&app, &board, &id).await?;

    if s.kind == "text" {
        // Text is editable, so it must not be cached long-term
        let (b, l) = text_body(s.text);
        return Ok(build(
            b,
            l,
            "text/plain; charset=utf-8",
            &[(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))],
        ));
    }

    let (body, len) = open_file(app.store.path(&board, &id)).await?;
    match inline_mime(&s.mime) {
        Some(ct) => Ok(build(
            body,
            len,
            ct,
            &[
                (header::CONTENT_DISPOSITION, content_disposition("inline", &s.name)),
                (header::CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE)),
            ],
        )),
        None => Ok(build(
            body,
            len,
            "application/octet-stream",
            &[
                (header::CONTENT_DISPOSITION, content_disposition("attachment", &s.name)),
                (header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox")),
            ],
        )),
    }
}

// ---------------- Misc ----------------

pub async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true }))
}

/// Runtime parameters read by the frontend at startup (single source of truth for client and server limits)
pub async fn config(State(app): State<Shared>) -> Json<Value> {
    Json(json!({
        "maxUploadMb": app.max_upload / MB,
        "maxTextKb": app.max_text / 1024,
    }))
}

const INDEX_HTML: &str = include_str!("index.html");
const LOGO_SVG: &str = include_str!("logo.svg");

/// Homepage CSP: the page's scripts and styles are inline, so 'unsafe-inline' is required;
/// everything else is same-origin only, and embedding in an iframe is forbidden.
const INDEX_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
    style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; \
    object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONTENT_SECURITY_POLICY, INDEX_CSP),
        ],
        INDEX_HTML,
    )
        .into_response()
}

/// Site logo (also used as favicon and Portal bookmark icon)
pub async fn logo() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        LOGO_SVG,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_whitelist() {
        assert_eq!(inline_mime("IMAGE/PNG"), Some("image/png"));
        assert_eq!(inline_mime("text/plain; charset=gbk"), Some("text/plain; charset=utf-8"));
        assert_eq!(inline_mime("text/html"), None);
        assert_eq!(inline_mime("image/svg+xml"), None);
    }
}
