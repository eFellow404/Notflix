//! Resumable chunked media upload pipeline with disk-space/quota guards and media-root jailing.

mod handlers;
mod paths;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::error::{NotflixError, Result};
use crate::server::http::lock_unpoisoned;
use crate::server::upload_common::extract_media_user;
use crate::server::AppState;
use crate::storage::{NotflixStore, UserRecord, UserScope};

pub(in crate::server) use handlers::{
    handle_upload_cancel, handle_upload_chunk, handle_upload_complete, handle_upload_finalize,
    handle_upload_init,
};
pub use paths::cleanup_stale_uploads_inner as cleanup_stale_uploads;
pub(in crate::server) use paths::resolve_managed_media_subdir;

const UPLOAD_BATCH_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const UPLOAD_BATCH_CACHE_MAX_ENTRIES: usize = 128;

/// Batch destination metadata retained across multi-file uploads so `POST /api/uploads/finalize`
/// always knows the batch directory even after all individual `upload_sessions` rows are deleted.
#[derive(Debug, Clone)]
pub(super) struct UploadBatchInfo {
    pub(super) dest_dir: PathBuf,
    pub(super) show_name: String,
    pub(super) media_type: String,
    pub(super) visibility: String,
}

struct CachedUploadBatch {
    info: UploadBatchInfo,
    inserted_at: Instant,
}

pub(in crate::server) struct UploadBatchCache {
    batches: StdMutex<HashMap<(String, String), CachedUploadBatch>>,
}

impl UploadBatchCache {
    pub(in crate::server) fn new() -> Self {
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
    pub(super) scope: UserScope,
    pub(super) user: UserRecord,
    pub(super) media_root: PathBuf,
}

impl FromRequestParts<AppState> for UploadAuth {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let (scope, user, media_root) = extract_media_user(
            state,
            &parts.headers,
            false,
            "Uploads are not enabled on this server",
        )?;
        Ok(Self {
            scope,
            user,
            media_root,
        })
    }
}
