//! Resumable chunked media upload pipeline with disk-space/quota guards and media-root jailing.

use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant, SystemTime};

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{FromRequestParts, Path as AxumPath, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::intelligence::{is_video_extension, scan_and_order_folder};
use crate::linked_list::LinkedListJson;
use crate::storage::{
    validate_media_type, validate_visibility, NotflixStore, ShowSummary, UploadSessionRecord,
    UserRecord, UserScope,
};
use crate::util::{canonicalize_clean, utc_now};

use super::auth::resolve_scope;
use super::{
    effective_default_quota, json_no_store, lock_unpoisoned, opt_trimmed, parse_json,
    resolve_canonical, AppState,
};

/// Default client upload chunk size (4 MiB).
pub const CHUNK_SIZE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum accepted HTTP body size for a single chunk upload (10 MiB).
pub const MAX_CHUNK_BODY_BYTES: usize = 10 * 1024 * 1024;

const MAX_UPLOAD_FILE_BYTES: u64 = 50 * 1024 * 1024 * 1024; // 50 GiB
const MAX_RELATIVE_PATH_SEGMENTS: usize = 8;
const MAX_SHOW_SLUG_LEN: usize = 48;
const STALE_UPLOAD_MAX_AGE_SECS: i64 = 24 * 60 * 60;
const UPLOAD_BATCH_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const UPLOAD_BATCH_CACHE_MAX_ENTRIES: usize = 128;

// ---------------------------------------------------------------------------
// Batch Cache & Auth Extractor
// ---------------------------------------------------------------------------

/// Batch destination metadata retained across multi-file uploads so `POST /api/uploads/finalize`
/// always knows the batch directory even after all individual `upload_sessions` rows are deleted.
#[derive(Debug, Clone)]
pub(super) struct UploadBatchInfo {
    pub dest_dir: PathBuf,
    pub show_name: String,
    pub media_type: String,
    pub visibility: String,
}

struct CachedUploadBatch {
    info: UploadBatchInfo,
    inserted_at: Instant,
}

pub(super) struct UploadBatchCache {
    batches: StdMutex<HashMap<(String, String), CachedUploadBatch>>,
}

impl UploadBatchCache {
    pub(super) fn new() -> Self {
        Self {
            batches: StdMutex::new(HashMap::new()),
        }
    }

    fn prune_locked(map: &mut HashMap<(String, String), CachedUploadBatch>, now: Instant) {
        map.retain(|_, entry| now.duration_since(entry.inserted_at) < UPLOAD_BATCH_CACHE_TTL);
        while map.len() > UPLOAD_BATCH_CACHE_MAX_ENTRIES {
            let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest_key);
        }
    }

    fn insert_locked(
        map: &mut HashMap<(String, String), CachedUploadBatch>,
        key: (String, String),
        info: UploadBatchInfo,
    ) {
        let now = Instant::now();
        map.insert(
            key,
            CachedUploadBatch {
                info,
                inserted_at: now,
            },
        );
        Self::prune_locked(map, now);
    }

    pub(super) fn get_or_load(
        &self,
        store: &NotflixStore,
        user_id: &str,
        batch_id: &str,
    ) -> Result<Option<UploadBatchInfo>> {
        let key = (user_id.to_string(), batch_id.to_string());
        {
            let mut map = lock_unpoisoned(&self.batches);
            if let Some(entry) = map.get(&key) {
                if Instant::now().duration_since(entry.inserted_at) < UPLOAD_BATCH_CACHE_TTL {
                    return Ok(Some(entry.info.clone()));
                }
                map.remove(&key);
            }
        }
        let Some(rec) = store.find_upload_batch_meta(user_id, batch_id)? else {
            return Ok(None);
        };
        let info = UploadBatchInfo {
            dest_dir: PathBuf::from(rec.dest_dir),
            show_name: rec.show_name,
            media_type: rec.media_type,
            visibility: rec.visibility,
        };
        Self::insert_locked(&mut lock_unpoisoned(&self.batches), key, info.clone());
        Ok(Some(info))
    }

    pub(super) fn insert(&self, user_id: &str, batch_id: &str, info: UploadBatchInfo) {
        Self::insert_locked(
            &mut lock_unpoisoned(&self.batches),
            (user_id.to_string(), batch_id.to_string()),
            info,
        );
    }

    pub(super) fn insert_if_absent(
        &self,
        user_id: &str,
        batch_id: &str,
        make_info: impl FnOnce() -> UploadBatchInfo,
    ) {
        let key = (user_id.to_string(), batch_id.to_string());
        let mut map = lock_unpoisoned(&self.batches);
        let now = Instant::now();
        if let Some(entry) = map.get(&key) {
            if now.duration_since(entry.inserted_at) < UPLOAD_BATCH_CACHE_TTL {
                return;
            }
        }
        map.insert(
            key,
            CachedUploadBatch {
                info: make_info(),
                inserted_at: now,
            },
        );
        Self::prune_locked(&mut map, now);
    }

    pub(super) fn remove(&self, user_id: &str, batch_id: &str) {
        lock_unpoisoned(&self.batches).remove(&(user_id.to_string(), batch_id.to_string()));
    }
}

/// Authenticated upload caller with resolved `media_root` (returns `404` when uploads are disabled).
pub(super) struct UploadAuth {
    scope: UserScope,
    user: UserRecord,
    media_root: PathBuf,
}

impl FromRequestParts<AppState> for UploadAuth {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let media_root = require_media_root(state)?;
        let (scope, maybe_user) = resolve_scope(state, &parts.headers)?;
        let user = maybe_user
            .ok_or_else(|| NotflixError::Unauthorized("Authentication required".to_string()))?;
        Ok(Self {
            scope,
            user,
            media_root,
        })
    }
}

// ---------------------------------------------------------------------------
// Validation & Path Helpers
// ---------------------------------------------------------------------------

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

fn validate_batch_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(NotflixError::BadRequest("Invalid batch_id".to_string()));
    }
    Ok(trimmed.to_string())
}

fn generate_batch_id() -> String {
    Uuid::new_v4().simple().to_string()[..8].to_string()
}

fn require_media_root(state: &AppState) -> Result<PathBuf> {
    if !state.server_config.auth_enabled {
        return Err(NotflixError::NotFound(
            "Uploads are not enabled on this server".to_string(),
        ));
    }
    let root = state.server_config.media_root.as_deref().ok_or_else(|| {
        NotflixError::NotFound("Uploads are not enabled on this server".to_string())
    })?;
    Ok(resolve_canonical(root))
}

/// Verify that `dir` resolves strictly inside `<media_root>/tv/` or `<media_root>/movies/`
/// (never `media_root`, `tv/`, or `movies/` itself) before allowing recursive deletion.
pub(super) fn resolve_managed_media_subdir(dir: &Path, media_root: &Path) -> Option<PathBuf> {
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

fn move_part_file(part_path: &Path, final_path: &Path) -> Result<()> {
    if std::fs::rename(part_path, final_path).is_err() {
        std::fs::copy(part_path, final_path)?;
        let _ = std::fs::remove_file(part_path);
    }
    Ok(())
}

fn remove_empty_managed_dir(dir: &Path, media_root: &Path) {
    if let Some(safe_dir) = resolve_managed_media_subdir(dir, media_root) {
        let _ = std::fs::remove_dir_all(safe_dir);
    }
}

/// Clean up stale upload sessions (untouched for >24h) and orphaned `.part` files on startup.
pub fn cleanup_stale_uploads(store: &NotflixStore, media_root: &Path) -> usize {
    let mut cleaned = 0usize;

    if let Ok(part_paths) = store.cleanup_stale_upload_sessions(STALE_UPLOAD_MAX_AGE_SECS) {
        for part_path in part_paths {
            let _ = std::fs::remove_file(&part_path);
            cleaned += 1;
        }
    }

    let Ok(entries) = std::fs::read_dir(media_root.join(".uploads")) else {
        return cleaned;
    };

    let cutoff = Duration::from_secs(STALE_UPLOAD_MAX_AGE_SECS as u64);
    let now = SystemTime::now();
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
        let active = !stem.is_empty() && store.get_upload_session(stem).ok().flatten().is_some();
        if !active && std::fs::remove_file(&path).is_ok() {
            cleaned += 1;
        }
    }

    cleaned
}

// ---------------------------------------------------------------------------
// Upload Pipeline Helpers
// ---------------------------------------------------------------------------

fn check_disk_and_quota(
    state: &AppState,
    canon_media_root: &Path,
    user: &UserRecord,
    total_bytes: u64,
) -> Result<()> {
    let avail = fs4::available_space(canon_media_root)?;
    let required = state
        .server_config
        .min_free_bytes
        .saturating_add(total_bytes);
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
        if used.saturating_add(total_bytes) > quota {
            return Err(NotflixError::PayloadTooLarge(
                "Upload exceeds your storage quota".to_string(),
            ));
        }
    }
    Ok(())
}

fn resolve_upload_destination(
    state: &AppState,
    canon_media_root: &Path,
    auth: &UploadAuth,
    init: ParsedUploadInit,
) -> Result<(String, UploadBatchInfo)> {
    if let Some(ref sid) = init.target_show_id {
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
        let bid = init.batch_id.unwrap_or_else(generate_batch_id);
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

    if let Some(bid) = init.batch_id.as_deref() {
        if let Some(info) = state
            .upload_batches
            .get_or_load(&state.store, &auth.user.id, bid)?
        {
            return Ok((bid.to_string(), info));
        }
    }

    let show_name = init.show_name.ok_or_else(|| {
        NotflixError::BadRequest("show_name is required for new uploads".to_string())
    })?;
    let bid = init.batch_id.unwrap_or_else(generate_batch_id);
    let slug = slugify_show_name(&show_name);
    let category = if init.media_type == "movie" {
        "movies"
    } else {
        "tv"
    };
    let info = UploadBatchInfo {
        dest_dir: canon_media_root
            .join(category)
            .join(format!("{slug}-{bid}")),
        show_name,
        media_type: init.media_type,
        visibility: init.visibility,
    };
    state
        .upload_batches
        .insert(&auth.user.id, &bid, info.clone());
    Ok((bid, info))
}

fn load_owned_session(
    store: &NotflixStore,
    upload_id: &str,
    user_id: &str,
    admin_scope: Option<&UserScope>,
    forbidden_msg: &str,
) -> Result<UploadSessionRecord> {
    let session = store
        .get_upload_session(upload_id)?
        .ok_or_else(|| NotflixError::NotFound("Upload session not found".to_string()))?;
    let allowed = session.user_id == user_id || admin_scope.is_some_and(UserScope::is_admin);
    if !allowed {
        return Err(NotflixError::Forbidden(forbidden_msg.to_string()));
    }
    Ok(session)
}

fn validate_chunk_size(size: u64, max_remaining: u64) -> Result<()> {
    if size > MAX_CHUNK_BODY_BYTES as u64 {
        return Err(NotflixError::PayloadTooLarge(
            "Chunk exceeds maximum chunk size".to_string(),
        ));
    }
    if size > max_remaining {
        return Err(NotflixError::BadRequest(
            "Chunk exceeds declared total_bytes".to_string(),
        ));
    }
    Ok(())
}

fn rescan_uploaded_show(
    state: &AppState,
    show_id: &str,
    scope: &UserScope,
) -> Result<(Option<ShowSummary>, LinkedListJson)> {
    let (_, ll, _) = state
        .store
        .rescan_show_for(show_id, false, scope)?
        .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
    let summary = state.store.get_show_summary_for(show_id, scope)?;
    if let Some(ref sum) = summary {
        if sum.show.media_type != "movie" && ll.len() >= 2 {
            super::intros::enqueue_background_scan(state, sum.show.id.clone(), false);
        }
    }
    state.notify_background_processor();
    Ok((summary, ll.to_json()))
}

fn index_uploaded_batch(
    state: &AppState,
    user_id: &str,
    batch_id: &str,
    info: &UploadBatchInfo,
    canon_media_root: &Path,
    scope: &UserScope,
) -> Result<(Option<ShowSummary>, LinkedListJson)> {
    if !info.dest_dir.is_dir() {
        state.upload_batches.remove(user_id, batch_id);
        return Err(NotflixError::BadRequest(
            "No supported video files were uploaded".to_string(),
        ));
    }

    let analyzed = scan_and_order_folder(&info.dest_dir)?;
    if analyzed.is_empty() {
        remove_empty_managed_dir(&info.dest_dir, canon_media_root);
        state.upload_batches.remove(user_id, batch_id);
        return Err(NotflixError::BadRequest(
            "No supported video files were uploaded".to_string(),
        ));
    }

    let dest_str = info.dest_dir.to_string_lossy();
    let (show, ll) = state.store.add_show_with_meta(
        &dest_str,
        Some(&info.show_name),
        &info.media_type,
        Some(user_id),
        &info.visibility,
        true,
    )?;
    state.upload_batches.remove(user_id, batch_id);
    let summary = state.store.get_show_summary_for(&show.id, scope)?;
    if let Some(ref sum) = summary {
        if sum.show.media_type != "movie" && ll.len() >= 2 {
            super::intros::enqueue_background_scan(state, sum.show.id.clone(), false);
        }
    }
    state.notify_background_processor();
    Ok((summary, ll.to_json()))
}

// ---------------------------------------------------------------------------
// Request DTOs & HTTP Handlers
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct UploadInitReq {
    relative_path: Option<String>,
    filename: Option<String>,
    total_bytes: Option<u64>,
    target_show_id: Option<String>,
    batch_id: Option<String>,
    show_name: Option<String>,
    media_type: Option<String>,
    visibility: Option<String>,
}

struct ParsedUploadInit {
    relative_path: String,
    total_bytes: u64,
    target_show_id: Option<String>,
    batch_id: Option<String>,
    show_name: Option<String>,
    media_type: String,
    visibility: String,
}

impl ParsedUploadInit {
    fn parse(req: UploadInitReq) -> Result<Self> {
        let raw_rel = opt_trimmed(req.relative_path)
            .or_else(|| opt_trimmed(req.filename))
            .ok_or_else(|| NotflixError::BadRequest("relative_path is required".to_string()))?;
        let relative_path = sanitize_relative_path(&raw_rel)?;
        let total_bytes = req
            .total_bytes
            .ok_or_else(|| NotflixError::BadRequest("total_bytes is required".to_string()))?;
        if total_bytes == 0 {
            return Err(NotflixError::BadRequest(
                "total_bytes must be greater than 0".to_string(),
            ));
        }
        if total_bytes > MAX_UPLOAD_FILE_BYTES {
            return Err(NotflixError::PayloadTooLarge(
                "File exceeds maximum allowed size of 50 GiB".to_string(),
            ));
        }

        let batch_id = opt_trimmed(req.batch_id)
            .map(|s| validate_batch_id(&s))
            .transpose()?;
        let media_type = match opt_trimmed(req.media_type) {
            Some(raw) => validate_media_type(&raw)?,
            None => "tv",
        }
        .to_string();
        let visibility = match opt_trimmed(req.visibility) {
            Some(raw) => validate_visibility(&raw)?,
            None => "shared",
        }
        .to_string();

        Ok(Self {
            relative_path,
            total_bytes,
            target_show_id: opt_trimmed(req.target_show_id),
            batch_id,
            show_name: opt_trimmed(req.show_name),
            media_type,
            visibility,
        })
    }
}

#[derive(Deserialize, Default)]
pub(super) struct ChunkQuery {
    offset: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UploadCompleteReq {
    defer_scan: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UploadFinalizeReq {
    target_show_id: Option<String>,
    batch_id: Option<String>,
    show_name: Option<String>,
    media_type: Option<String>,
    visibility: Option<String>,
}

pub(super) async fn handle_upload_init(
    State(state): State<AppState>,
    auth: UploadAuth,
    body: Bytes,
) -> Result<Response> {
    let init = ParsedUploadInit::parse(parse_json(&body)?)?;
    let total_bytes = init.total_bytes;
    let relative_path = init.relative_path.clone();
    let target_show_id = init.target_show_id.clone();

    let payload = state
        .blocking(move |st| {
            for sub in [".uploads", "tv", "movies"] {
                std::fs::create_dir_all(auth.media_root.join(sub))?;
            }
            let canon_media_root = resolve_canonical(&auth.media_root);
            check_disk_and_quota(st, &canon_media_root, &auth.user, total_bytes)?;

            let (batch_id, dest) = resolve_upload_destination(st, &canon_media_root, &auth, init)?;

            let upload_id = Uuid::new_v4().to_string();
            let part_path = canon_media_root
                .join(".uploads")
                .join(format!("{upload_id}.part"));
            std::fs::File::create(&part_path)?;

            let now = utc_now();
            let rec = UploadSessionRecord {
                id: upload_id.clone(),
                user_id: auth.user.id.clone(),
                batch_id: batch_id.clone(),
                target_show_id: target_show_id.clone(),
                show_name: dest.show_name,
                media_type: dest.media_type,
                visibility: dest.visibility,
                relative_path,
                total_bytes: total_bytes as i64,
                received_bytes: 0,
                part_path: part_path.to_string_lossy().into_owned(),
                dest_dir: dest.dest_dir.to_string_lossy().into_owned(),
                created_at: now.clone(),
                updated_at: now,
            };
            st.store.create_upload_session(&rec)?;

            Ok(json!({
                "upload_id": upload_id,
                "batch_id": batch_id,
                "target_show_id": target_show_id,
                "chunk_size": CHUNK_SIZE_BYTES,
                "offset": 0,
                "received_bytes": 0,
                "total_bytes": total_bytes,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::CREATED, payload))
}

pub(super) async fn handle_upload_chunk(
    State(state): State<AppState>,
    auth: UploadAuth,
    headers: HeaderMap,
    AxumPath(upload_id): AxumPath<String>,
    Query(query): Query<ChunkQuery>,
    mut body: Body,
) -> Result<Response> {
    let offset = query.offset.ok_or_else(|| {
        NotflixError::BadRequest("offset query parameter is required".to_string())
    })?;

    let uid_lookup = upload_id.clone();
    let user_id = auth.user.id.clone();
    let session = state
        .with_store(move |s| {
            load_owned_session(
                s,
                &uid_lookup,
                &user_id,
                None,
                "You do not have permission to write to this upload session",
            )
        })
        .await?;

    let expected_offset = session.received_bytes.max(0) as u64;
    if offset != expected_offset {
        return Err(NotflixError::Conflict(format!(
            "Offset mismatch: expected {expected_offset}, got {offset}"
        )));
    }

    let total_bytes = session.total_bytes.max(0) as u64;
    let max_remaining = total_bytes.saturating_sub(offset);

    if let Some(content_len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        validate_chunk_size(content_len, max_remaining)?;
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&session.part_path)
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
            validate_chunk_size(next_written, max_remaining)?;
            file.write_all(&data).await?;
            written = next_written;
        }
    }
    file.flush().await?;

    let new_received = offset.saturating_add(written);
    let uid_update = upload_id.clone();
    state
        .with_store(move |s| s.update_upload_received(&uid_update, new_received as i64))
        .await?;

    Ok(json_no_store(
        StatusCode::OK,
        json!({
            "upload_id": upload_id,
            "received_bytes": new_received,
            "total_bytes": total_bytes,
            "remaining_bytes": total_bytes.saturating_sub(new_received),
        }),
    ))
}

pub(super) async fn handle_upload_complete(
    State(state): State<AppState>,
    auth: UploadAuth,
    AxumPath(upload_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: UploadCompleteReq = parse_json(&body)?;
    let defer_scan = req.defer_scan.unwrap_or(false);

    let payload = state
        .blocking(move |st| {
            let session = load_owned_session(
                &st.store,
                &upload_id,
                &auth.user.id,
                None,
                "You do not have permission to complete this upload session",
            )?;
            if session.received_bytes != session.total_bytes {
                return Err(NotflixError::BadRequest(format!(
                    "Upload is incomplete: received {} of {} bytes",
                    session.received_bytes, session.total_bytes
                )));
            }

            let clean_rel = sanitize_relative_path(&session.relative_path)?;
            let canon_media_root = resolve_canonical(&auth.media_root);
            let dest_dir = PathBuf::from(&session.dest_dir);
            let final_path = dest_dir.join(&clean_rel);

            let parent = final_path
                .parent()
                .ok_or_else(|| NotflixError::BadRequest("Invalid destination path".to_string()))?;
            std::fs::create_dir_all(parent)?;
            if !canonicalize_clean(parent)?.starts_with(&canon_media_root) {
                return Err(NotflixError::Forbidden(
                    "Destination path escapes media root".to_string(),
                ));
            }

            move_part_file(Path::new(&session.part_path), &final_path)?;

            let batch_info = UploadBatchInfo {
                dest_dir,
                show_name: session.show_name,
                media_type: session.media_type,
                visibility: session.visibility,
            };
            if session.target_show_id.is_none() {
                st.upload_batches
                    .insert_if_absent(&auth.user.id, &session.batch_id, || batch_info.clone());
            }
            st.store.delete_upload_session(&upload_id)?;

            if defer_scan {
                return Ok(json!({
                    "completed": true,
                    "batch_id": session.batch_id,
                    "target_show_id": session.target_show_id,
                }));
            }

            let (summary, linked_list) = if let Some(ref sid) = session.target_show_id {
                rescan_uploaded_show(st, sid, &auth.scope)?
            } else {
                index_uploaded_batch(
                    st,
                    &auth.user.id,
                    &session.batch_id,
                    &batch_info,
                    &canon_media_root,
                    &auth.scope,
                )?
            };

            Ok(json!({
                "completed": true,
                "batch_id": session.batch_id,
                "show": summary,
                "linked_list": linked_list,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_upload_finalize(
    State(state): State<AppState>,
    auth: UploadAuth,
    body: Bytes,
) -> Result<Response> {
    let req: UploadFinalizeReq = parse_json(&body)?;
    let target_show_id = opt_trimmed(req.target_show_id);
    let batch_id_opt = opt_trimmed(req.batch_id)
        .map(|s| validate_batch_id(&s))
        .transpose()?;
    let show_name_override = opt_trimmed(req.show_name);
    let media_type_override = opt_trimmed(req.media_type)
        .map(|s| validate_media_type(&s).map(ToString::to_string))
        .transpose()?;
    let visibility_override = opt_trimmed(req.visibility)
        .map(|s| validate_visibility(&s).map(ToString::to_string))
        .transpose()?;

    let payload = state
        .blocking(move |st| {
            if let Some(ref sid) = target_show_id {
                let (summary, linked_list) = rescan_uploaded_show(st, sid, &auth.scope)?;
                return Ok(json!({ "show": summary, "linked_list": linked_list }));
            }

            let batch_id = batch_id_opt.ok_or_else(|| {
                NotflixError::BadRequest("batch_id or target_show_id is required".to_string())
            })?;
            let mut info = st
                .upload_batches
                .get_or_load(&st.store, &auth.user.id, &batch_id)?
                .ok_or_else(|| NotflixError::NotFound("Upload batch not found".to_string()))?;

            if let Some(name) = show_name_override {
                info.show_name = name;
            }
            if let Some(mt) = media_type_override {
                info.media_type = mt;
            }
            if let Some(vis) = visibility_override {
                info.visibility = vis;
            }

            let canon_media_root = resolve_canonical(&auth.media_root);
            let (summary, linked_list) = index_uploaded_batch(
                st,
                &auth.user.id,
                &batch_id,
                &info,
                &canon_media_root,
                &auth.scope,
            )?;
            Ok(json!({ "show": summary, "linked_list": linked_list }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_upload_cancel(
    State(state): State<AppState>,
    auth: UploadAuth,
    AxumPath(upload_id): AxumPath<String>,
) -> Result<Response> {
    state
        .with_store(move |s| {
            let session = load_owned_session(
                s,
                &upload_id,
                &auth.user.id,
                Some(&auth.scope),
                "You do not have permission to cancel this upload",
            )?;
            s.delete_upload_session(&upload_id)?;
            let _ = std::fs::remove_file(&session.part_path);
            Ok(())
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, json!({ "cancelled": true })))
}
