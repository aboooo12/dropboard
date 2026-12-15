//! Common HTTP pieces: unified error type, response header helpers, input validation.

use std::fmt::Write as _;

use axum::{
    extract::multipart::MultipartError,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

// ---------------- Error type ----------------

/// Unified error for all handlers: serializes as `{"error": "..."}`.
///
/// Internal errors (database / IO) only log the details and return a generic message in the response, to avoid leaking paths and similar information.
#[derive(Debug)]
pub struct AppError {
    status: StatusCode,
    msg: String,
}

pub type ApiResult<T> = Result<T, AppError>;

impl AppError {
    pub fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self { status, msg: msg.into() }
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }

    pub fn too_large(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, msg)
    }

    pub fn internal(detail: impl std::fmt::Display) -> Self {
        tracing::error!("internal error: {detail}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "服务器内部错误")
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.msg }))).into_response()
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(e: rusqlite::Error) -> Self {
        Self::internal(format!("db: {e}"))
    }
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        Self::internal(format!("io: {e}"))
    }
}

impl From<MultipartError> for AppError {
    fn from(e: MultipartError) -> Self {
        // Over-limit bodies carry a 413 here
        Self::new(e.status(), e.body_text())
    }
}

// ---------------- Content-Disposition ----------------

/// Build a Content-Disposition that supports Chinese filenames (RFC 6266 / RFC 5987).
///
/// - `filename=`  : ASCII fallback (non-ASCII chars replaced with `_`) for old clients;
/// - `filename*=` : UTF-8 percent-encoded real filename, preferred by modern browsers.
pub fn content_disposition(disposition: &str, name: &str) -> HeaderValue {
    let fallback: String = name
        .chars()
        .map(|c| {
            if (c.is_ascii_graphic() && c != '"' && c != '\\') || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let mut encoded = String::with_capacity(name.len() * 3);
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            encoded.push(b as char);
        } else {
            let _ = write!(encoded, "%{b:02X}");
        }
    }

    let value = format!("{disposition}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}");
    HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

// ---------------- Input validation ----------------

/// Absolute coordinate limit: the canvas is unbounded, but inf / NaN / absurd values must be rejected.
const COORD_LIMIT: f64 = 1.0e7;
/// Max card width and height
const SIZE_LIMIT: f64 = 1.0e5;

/// id / board only accept the server-generated format (alphanumeric), preventing `../` path traversal.
pub fn check_id(s: &str) -> ApiResult<()> {
    if !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err(AppError::bad_request("invalid id"))
    }
}

pub fn coord(v: f64) -> ApiResult<f64> {
    if v.is_finite() {
        Ok(v.clamp(-COORD_LIMIT, COORD_LIMIT))
    } else {
        Err(AppError::bad_request("coordinate must be a finite number"))
    }
}

pub fn opt_coord(v: Option<f64>) -> ApiResult<Option<f64>> {
    v.map(coord).transpose()
}

pub fn opt_size(v: Option<f64>) -> ApiResult<Option<f64>> {
    v.map(|v| {
        if v.is_finite() {
            Ok(v.clamp(0.0, SIZE_LIMIT))
        } else {
            Err(AppError::bad_request("size must be a finite number"))
        }
    })
    .transpose()
}

/// Retention time: Unix seconds, 0 = never expires, negative values rejected.
pub fn expires(v: i64) -> ApiResult<i64> {
    if v >= 0 {
        Ok(v)
    } else {
        Err(AppError::bad_request("expires must be >= 0"))
    }
}

/// Filename sanitizing: strip path components and control chars, truncate to 200 **bytes** (UTF-8 Chinese is 3 bytes/char).
pub fn safe_name(raw: &str) -> String {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = leaf.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "unnamed".to_string();
    }
    truncate_bytes(cleaned, 200).to_string()
}

fn truncate_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposition_handles_chinese() {
        let v = content_disposition("attachment", "测试 文件.txt");
        let s = v.to_str().unwrap();
        assert!(s.contains("filename=\"__ __.txt\""));
        assert!(s.contains("filename*=UTF-8''%E6%B5%8B%E8%AF%95%20%E6%96%87%E4%BB%B6.txt"));
    }

    #[test]
    fn safe_name_truncates_on_char_boundary() {
        let long = "中".repeat(100); // 300 bytes
        let n = safe_name(&long);
        assert!(n.len() <= 200);
        assert_eq!(n.chars().count(), 66);
    }

    #[test]
    fn safe_name_strips_path() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(".."), "unnamed");
        assert_eq!(safe_name("  "), "unnamed");
    }

    #[test]
    fn coord_rejects_non_finite() {
        assert!(coord(f64::INFINITY).is_err());
        assert!(coord(f64::NAN).is_err());
        assert_eq!(coord(1.0e9).unwrap(), 1.0e7);
    }
}
