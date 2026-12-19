//! Upload path sanitization, media-root jailing, destination resolution, and stale cleanup.

use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::intelligence::is_video_extension;
use crate::server::upload_common::{cleanup_stale_part_files, validate_safe_id};
use crate::server::AppState;
use crate::storage::NotflixStore;
use crate::util::canonicalize_clean;

use super::{UploadAuth, UploadBatchInfo};

const MAX_RELATIVE_PATH_SEGMENTS: usize = 8;
const MAX_SHOW_SLUG_LEN: usize = 48;
const STALE_UPLOAD_MAX_AGE_SECS: i64 = 24 * 60 * 60;

fn is_allowed_upload_extension(ext: &str) -> bool {
    const EXTRA_EXTS: &[&str] = &["srt", "vtt", "jpg", "jpeg", "png", "webp"];
    is_video_extension(ext) || EXTRA_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e))
}

/// Sanitize and validate an uploaded file's relative path and extension.
pub(super) fn sanitize_relative_path(raw: &str) -> Result<String> {
    if raw.contains('\0') || raw.contains(':') {
        return Err(NotflixError::BadRequest(
            "Invalid characters in upload relative_path".to_string(),
        ));
    }

    let normalized = raw.replace('\\', "/");
    if normalized.trim().is_empty() {
        return Err(NotflixError::BadRequest(
            "relative_path cannot be empty".to_string(),
        ));
    }

    let segments: Vec<&str> = normalized.split('/').collect();
    if segments.is_empty() || segments.len() > MAX_RELATIVE_PATH_SEGMENTS {
        return Err(NotflixError::BadRequest(
            "Upload path exceeds maximum nesting depth".to_string(),
        ));
    }

    for seg in &segments {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || seg.starts_with('.')
            || seg.chars().any(char::is_control)
        {
            return Err(NotflixError::BadRequest(format!(
                "Invalid path segment in upload relative_path: '{seg}'"
            )));
        }
    }

    let filename = segments[segments.len() - 1];
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if ext.is_empty() || !is_allowed_upload_extension(ext) {
        return Err(NotflixError::BadRequest(format!(
            "Unsupported upload file extension for '{filename}'"
        )));
    }

    Ok(segments.join("/"))
}

/// Convert a show or movie display name into a safe ASCII directory slug (`[a-z0-9-]`, max 48 chars).
pub(super) fn slugify_show_name(name: &str) -> String {
    let mut slug = String::with_capacity(name.len().min(MAX_SHOW_SLUG_LEN));
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= MAX_SHOW_SLUG_LEN {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "untitled".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(super) fn validate_batch_id(raw: &str) -> Result<String> {
    validate_safe_id(raw, "batch_id")
}

fn generate_batch_id() -> String {
    Uuid::new_v4().simple().to_string()[..8].to_string()
}

/// Verify that `dir` resolves strictly inside `<media_root>/tv/` or `<media_root>/movies/`
/// (never `media_root`, `tv/`, or `movies/` itself) before allowing recursive deletion.
pub(in crate::server) fn resolve_managed_media_subdir(
    dir: &Path,
    media_root: &Path,
) -> Option<PathBuf> {
    let canon_root = canonicalize_clean(media_root).ok()?;
    let canon_dir = canonicalize_clean(dir).ok()?;
    if canon_dir == canon_root || !canon_dir.is_dir() {
        return None;
    }

    let in_managed = ["tv", "movies"].iter().any(|sub| {
        canonicalize_clean(&canon_root.join(sub))
            .ok()
            .is_some_and(|sub_root| canon_dir.starts_with(&sub_root) && canon_dir != sub_root)
    });
    in_managed.then_some(canon_dir)
}

pub(super) fn remove_empty_managed_dir(dir: &Path, media_root: &Path) {
    if let Some(safe_dir) = resolve_managed_media_subdir(dir, media_root) {
        let _ = std::fs::remove_dir_all(safe_dir);
    }
}

/// Clean up stale upload sessions (untouched for >24h) and orphaned `.part` files on startup.
pub fn cleanup_stale_uploads_inner(store: &NotflixStore, media_root: &Path) -> usize {
    let mut cleaned = 0usize;

    if let Ok(part_paths) = store.cleanup_stale_upload_sessions(STALE_UPLOAD_MAX_AGE_SECS) {
        for part_path in part_paths {
            let _ = std::fs::remove_file(&part_path);
            cleaned += 1;
        }
    }

    cleaned += cleanup_stale_part_files(media_root, STALE_UPLOAD_MAX_AGE_SECS, |stem| {
        store.get_upload_session(stem).ok().flatten().is_some()
    });
    cleaned
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_upload_destination(
    state: &AppState,
    canon_media_root: &Path,
    auth: &UploadAuth,
    target_show_id: Option<&str>,
    batch_id: Option<String>,
    show_name: Option<String>,
    media_type: String,
    visibility: String,
) -> Result<(String, UploadBatchInfo)> {
    if let Some(sid) = target_show_id {
        let (show, _) = state
            .store
            .get_show_for(sid, &auth.scope)?
            .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
        if !auth.scope.can_manage_show(&show) {
            return Err(NotflixError::Forbidden(
                "You do not have permission to upload to this show".to_string(),
            ));
        }
        let canon_show_dir = canonicalize_clean(Path::new(&show.folder_path))
            .map_err(|_| NotflixError::NotFound("Show folder not found".to_string()))?;
        if !canon_show_dir.starts_with(canon_media_root) {
            return Err(NotflixError::Forbidden(
                "Show folder is outside the allowed media root".to_string(),
            ));
        }
        let bid = batch_id.unwrap_or_else(generate_batch_id);
        return Ok((
            bid,
            UploadBatchInfo {
                dest_dir: canon_show_dir,
                show_name: show.name,
                media_type: show.media_type,
                visibility: show.visibility,
            },
        ));
    }

    if let Some(bid) = batch_id.as_deref() {
        if let Some(info) = state
            .upload_batches
            .get_or_load(&state.store, &auth.user.id, bid)?
        {
            return Ok((bid.to_string(), info));
        }
    }

    let show_name = show_name.ok_or_else(|| {
        NotflixError::BadRequest("show_name is required for new uploads".to_string())
    })?;
    let bid = batch_id.unwrap_or_else(generate_batch_id);
    let slug = slugify_show_name(&show_name);
    let category = if media_type == "movie" {
        "movies"
    } else {
        "tv"
    };
    let info = UploadBatchInfo {
        dest_dir: canon_media_root
            .join(category)
            .join(format!("{slug}-{bid}")),
        show_name,
        media_type,
        visibility,
    };
    state
        .upload_batches
        .insert(&auth.user.id, &bid, info.clone());
    Ok((bid, info))
}
