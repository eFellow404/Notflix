//! Shared chunked-upload helpers used by both plaintext uploads and the E2EE vault.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use axum::body::{Body, HttpBody};
use axum::http::{header, HeaderMap};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::error::{NotflixError, Result};
use crate::storage::{UserRecord, UserScope};

use super::auth::resolve_scope;
use super::http::{effective_default_quota, resolve_canonical};
use super::AppState;

/// Default client upload chunk size (4 MiB).
pub const CHUNK_SIZE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum accepted HTTP body size for a single chunk upload (10 MiB).
pub const MAX_CHUNK_BODY_BYTES: usize = 10 * 1024 * 1024;

/// Validate an ASCII identifier (`1..=64` chars of `[A-Za-z0-9_-]`).
pub(in crate::server) fn validate_safe_id(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(NotflixError::BadRequest(format!("Invalid {field}")));
    }
    Ok(trimmed.to_string())
}

/// Authenticate a caller for upload/vault routes and resolve the canonical `media_root`.
pub(in crate::server) fn extract_media_user(
    state: &AppState,
    headers: &HeaderMap,
    require_e2ee: bool,
    disabled_msg: &str,
) -> Result<(UserScope, UserRecord, PathBuf)> {
    if !state.server_config.auth_enabled || (require_e2ee && !state.server_config.e2ee_enabled) {
        return Err(NotflixError::NotFound(disabled_msg.to_string()));
    }
    let root = state
        .server_config
        .media_root
        .as_deref()
        .ok_or_else(|| NotflixError::NotFound(disabled_msg.to_string()))?;
    let (scope, maybe_user) = resolve_scope(state, headers)?;
    let user = maybe_user
        .ok_or_else(|| NotflixError::Unauthorized("Authentication required".to_string()))?;
    Ok((scope, user, resolve_canonical(root)))
}

/// Enforce the server's free-disk floor (`507`) and per-user storage quota (`413`).
pub(in crate::server) fn check_disk_and_quota(
    state: &AppState,
    canon_media_root: &Path,
    user: &UserRecord,
    upload_bytes: u64,
) -> Result<()> {
    let avail = fs4::available_space(canon_media_root)?;
    let required = state
        .server_config
        .min_free_bytes
        .saturating_add(upload_bytes);
    if avail < required {
        return Err(NotflixError::InsufficientStorage(
            "Server disk space is too low for this upload".to_string(),
        ));
    }

    let effective_quota = match user.quota_bytes.filter(|&q| q > 0) {
        Some(q) => Some(q as u64),
        None => effective_default_quota(&state.store, state.server_config.default_quota_bytes)?,
    };
    if let Some(quota) = effective_quota {
        let used = state.store.user_storage_bytes(&user.id)?;
        if used.saturating_add(upload_bytes) > quota {
            return Err(NotflixError::PayloadTooLarge(
                "Upload exceeds your storage quota".to_string(),
            ));
        }
    }
    Ok(())
}

/// Validate a chunk size against `MAX_CHUNK_BODY_BYTES` and the remaining upload length.
pub(in crate::server) fn validate_chunk_size(
    size: u64,
    max_remaining: u64,
    total_field: &str,
) -> Result<()> {
    if size > MAX_CHUNK_BODY_BYTES as u64 {
        return Err(NotflixError::PayloadTooLarge(
            "Chunk exceeds maximum chunk size".to_string(),
        ));
    }
    if size > max_remaining {
        return Err(NotflixError::BadRequest(format!(
            "Chunk exceeds declared {total_field}"
        )));
    }
    Ok(())
}

/// Move a completed file into place via atomic rename, falling back to copy + unlink across filesystems.
pub(in crate::server) fn move_file_atomic(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::rename(src, dst).is_err() {
        std::fs::copy(src, dst)?;
        let _ = std::fs::remove_file(src);
    }
    Ok(())
}

/// Stream an HTTP request body chunk into `part_path` starting at `offset`, enforcing size limits.
pub(in crate::server) async fn write_body_chunk_to_part(
    part_path: &str,
    offset: u64,
    max_remaining: u64,
    total_field: &str,
    headers: &HeaderMap,
    mut body: Body,
) -> Result<u64> {
    if let Some(content_len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        validate_chunk_size(content_len, max_remaining, total_field)?;
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(part_path)
        .await?;
    file.seek(SeekFrom::Start(offset)).await?;

    let mut written: u64 = 0;
    while let Some(frame_res) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
    {
        let frame = frame_res.map_err(|e| {
            NotflixError::BadRequest(format!("Error reading upload chunk body: {e}"))
        })?;
        if let Ok(data) = frame.into_data() {
            if data.is_empty() {
                continue;
            }
            let next_written = written.saturating_add(data.len() as u64);
            validate_chunk_size(next_written, max_remaining, total_field)?;
            file.write_all(&data).await?;
            written = next_written;
        }
    }
    file.flush().await?;
    Ok(written)
}

/// Remove orphaned `.part` files older than `max_age_secs` under `<media_root>/.uploads`
/// whose filename stem is not reported active by `is_active`.
pub(in crate::server) fn cleanup_stale_part_files(
    media_root: &Path,
    max_age_secs: i64,
    is_active: impl Fn(&str) -> bool,
) -> usize {
    let Ok(entries) = std::fs::read_dir(media_root.join(".uploads")) else {
        return 0;
    };
    let cutoff = Duration::from_secs(max_age_secs as u64);
    let now = SystemTime::now();
    let mut cleaned = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("part") {
            continue;
        }
        let is_old = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= cutoff);
        if !is_old {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if (stem.is_empty() || !is_active(stem)) && std::fs::remove_file(&path).is_ok() {
            cleaned += 1;
        }
    }

    cleaned
}
