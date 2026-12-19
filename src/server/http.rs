//! Shared HTTP response builders, JSON deserializers, base64url codecs, and runtime helpers.

use std::path::{Path, PathBuf};
use std::sync::{Mutex as StdMutex, MutexGuard};

use axum::body::Bytes;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::error::{NotflixError, Result};
use crate::linked_list::EpisodeNode;
use crate::storage::{NotflixStore, UserScope};
use crate::util::{canonicalize_clean, resolve_path};

/// Maximum allowed JSON request payload (12 MiB).
pub const MAX_JSON_BODY_BYTES: usize = 12 * 1024 * 1024;

pub(in crate::server) fn available_cores() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .max(1)
}

pub(in crate::server) fn decode_b64url(raw: &str, field: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(raw.trim()).map_err(|_| {
        NotflixError::BadRequest(format!("{field} must be valid base64url (no padding)"))
    })
}

pub(in crate::server) fn encode_b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(in crate::server) fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(in crate::server) fn resolve_canonical(path: &Path) -> PathBuf {
    canonicalize_clean(path).unwrap_or_else(|_| resolve_path(path))
}

pub(in crate::server) fn effective_default_quota(
    store: &NotflixStore,
    config_default: Option<u64>,
) -> Result<Option<u64>> {
    Ok(store
        .get_default_quota_bytes()?
        .filter(|&q| q > 0)
        .or_else(|| config_default.filter(|&q| q > 0)))
}

pub(in crate::server) fn json_no_store(status: StatusCode, payload: impl Serialize) -> Response {
    let mut resp = (status, Json(payload)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub(in crate::server) fn binary_response(
    status: StatusCode,
    content_type: &str,
    cache_control: &str,
    body: Vec<u8>,
) -> Response {
    let mut resp = (status, body).into_response();
    let ct = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    let cc = HeaderValue::from_str(cache_control)
        .unwrap_or_else(|_| HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(header::CACHE_CONTROL, cc);
    resp
}

/// Parse a JSON request body into `T`, accepting empty/whitespace bodies as `{}` and
/// tolerating missing `Content-Type` headers (e.g. `navigator.sendBeacon`).
pub(in crate::server) fn parse_json<T: DeserializeOwned>(body: &Bytes) -> Result<T> {
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(NotflixError::BadRequest(
            "Invalid JSON body: Request body too large".to_string(),
        ));
    }
    let text = std::str::from_utf8(body)
        .map_err(|e| NotflixError::BadRequest(format!("Invalid JSON body: {e}")))?;
    let trimmed = text.trim();
    let src = if trimmed.is_empty() { "{}" } else { trimmed };
    serde_json::from_str(src)
        .map_err(|e| NotflixError::BadRequest(format!("Invalid JSON body: {e}")))
}

/// Serde helper distinguishing omitted JSON keys (`None`), explicit `null` (`Some(None)`),
/// and present values (`Some(Some(val))`).
pub(in crate::server) fn deserialize_double_option<'de, T, D>(
    de: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(de).map(Some)
}

/// Deserialize a JSON string, number, or boolean into a trimmed `String` (`null`/absent -> `None`).
pub(in crate::server) fn deserialize_opt_lenient_string<'de, D>(
    de: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<Value>::deserialize(de)? {
        Some(Value::String(s)) => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    })
}

pub(in crate::server) fn opt_trimmed(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub(in crate::server) fn require_episode_for(
    store: &NotflixStore,
    episode_id: &str,
    scope: &UserScope,
) -> Result<EpisodeNode> {
    store
        .get_episode_for(episode_id, scope)?
        .map(|(ep, _)| ep)
        .ok_or_else(|| NotflixError::NotFound("Episode not found".to_string()))
}

pub(in crate::server) fn read_file_or_not_found(
    path: &Path,
    not_found_msg: &str,
) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            NotflixError::NotFound(not_found_msg.to_string())
        } else {
            NotflixError::Io(e)
        }
    })
}

pub(in crate::server) async fn run_blocking<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| NotflixError::Internal(e.to_string()))
}
