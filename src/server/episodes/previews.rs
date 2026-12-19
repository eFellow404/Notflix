//! Episode thumbnails, hover scrub-bar preview frames, and cached storyboard sprites.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Semaphore;

use crate::error::{NotflixError, Result};
use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::media::{
    extract_preview_frame_jpeg, find_existing_episode_thumbnail,
    find_or_generate_episode_thumbnail, generate_or_load_storyboard, guess_image_mime,
    load_cached_storyboard, StoryboardMeta,
};
use crate::server::auth::AuthScope;
use crate::server::http::{
    json_no_store, lock_unpoisoned, read_file_or_not_found, require_episode_for, run_blocking,
};
use crate::server::AppState;

use super::thumbs_dir;

#[derive(Deserialize, Default)]
pub(in crate::server) struct PreviewQuery {
    t: Option<f64>,
}

#[derive(Deserialize, Default)]
pub(in crate::server) struct StoryboardQuery {
    duration: Option<f64>,
}

#[derive(Serialize)]
struct StoryboardReadyResp {
    ready: bool,
    generating: bool,
    #[serde(flatten)]
    meta: StoryboardMeta,
    image_url: String,
}

const PREVIEW_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Default)]
struct PreviewCacheInner {
    entries: HashMap<(String, u32), Vec<u8>>,
    order: VecDeque<(String, u32)>,
}

/// Bounded in-memory cache for extracted on-demand hover preview frames.
pub(in crate::server) struct PreviewFrameCache {
    inner: StdMutex<PreviewCacheInner>,
}

impl PreviewFrameCache {
    pub(in crate::server) fn new() -> Self {
        Self {
            inner: StdMutex::new(PreviewCacheInner::default()),
        }
    }

    fn get(&self, episode_id: &str, bucket: u32) -> Option<Vec<u8>> {
        let guard = lock_unpoisoned(&self.inner);
        guard
            .entries
            .get(&(episode_id.to_string(), bucket))
            .cloned()
    }

    fn insert(&self, episode_id: String, bucket: u32, bytes: Vec<u8>) {
        let mut guard = lock_unpoisoned(&self.inner);
        let key = (episode_id, bucket);
        if let Some(existing) = guard.entries.get_mut(&key) {
            *existing = bytes;
            return;
        }
        while guard.entries.len() >= PREVIEW_CACHE_MAX_ENTRIES {
            let Some(oldest) = guard.order.pop_front() else {
                break;
            };
            guard.entries.remove(&oldest);
        }
        guard.order.push_back(key.clone());
        guard.entries.insert(key, bytes);
    }
}

/// Coordinates background storyboard sprite generation so at most one job runs at a time
/// and duplicate requests for the same episode are deduplicated.
pub(in crate::server) struct StoryboardManager {
    in_flight: StdMutex<HashSet<String>>,
    semaphore: Semaphore,
}

struct StoryboardInFlightGuard {
    manager: Arc<StoryboardManager>,
    episode_id: String,
}

impl Drop for StoryboardInFlightGuard {
    fn drop(&mut self) {
        lock_unpoisoned(&self.manager.in_flight).remove(&self.episode_id);
    }
}

impl StoryboardManager {
    pub(in crate::server) fn new() -> Self {
        Self {
            in_flight: StdMutex::new(HashSet::new()),
            semaphore: Semaphore::new(1),
        }
    }

    pub(in crate::server) fn spawn_generation(
        self: &Arc<Self>,
        video_path: PathBuf,
        cache_dir: PathBuf,
        episode_id: String,
        duration_hint_sec: f64,
    ) {
        {
            let mut active = lock_unpoisoned(&self.in_flight);
            if !active.insert(episode_id.clone()) {
                return;
            }
        }

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = StoryboardInFlightGuard {
                manager: Arc::clone(&manager),
                episode_id: episode_id.clone(),
            };
            let Ok(_permit) = manager.semaphore.acquire().await else {
                return;
            };
            let _ = tokio::task::spawn_blocking(move || {
                generate_or_load_storyboard(&video_path, &cache_dir, &episode_id, duration_hint_sec)
            })
            .await;
        });
    }

    pub(in crate::server) async fn generate_storyboard_and_wait(
        self: &Arc<Self>,
        video_path: PathBuf,
        cache_dir: PathBuf,
        episode_id: String,
        duration_hint_sec: f64,
    ) -> bool {
        if load_cached_storyboard(&cache_dir, &episode_id).is_some() {
            return true;
        }

        {
            let mut active = lock_unpoisoned(&self.in_flight);
            if !active.insert(episode_id.clone()) {
                return true;
            }
        }

        let _guard = StoryboardInFlightGuard {
            manager: Arc::clone(self),
            episode_id: episode_id.clone(),
        };
        let Ok(_permit) = self.semaphore.acquire().await else {
            return false;
        };
        let res = tokio::task::spawn_blocking(move || {
            generate_or_load_storyboard(&video_path, &cache_dir, &episode_id, duration_hint_sec)
        })
        .await;
        matches!(res, Ok(Some(_)))
    }
}

pub(in crate::server) async fn handle_episode_thumbnail(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
) -> Result<Response> {
    enum ThumbLookup {
        Hit {
            bytes: Vec<u8>,
            mime: &'static str,
        },
        Miss {
            video_path: PathBuf,
            cache_dir: PathBuf,
        },
    }

    let eid = episode_id.clone();
    let lookup = state
        .with_store(move |store| {
            let ep = require_episode_for(store, &eid, &scope)?;
            let cache_dir = thumbs_dir(store);
            let video_path = PathBuf::from(&ep.file_path);
            if let Some(thumb_path) = find_existing_episode_thumbnail(&video_path, &cache_dir, &eid)
            {
                let data = read_file_or_not_found(&thumb_path, "Thumbnail not found")?;
                return Ok(ThumbLookup::Hit {
                    bytes: data,
                    mime: guess_image_mime(&thumb_path),
                });
            }
            Ok(ThumbLookup::Miss {
                video_path,
                cache_dir,
            })
        })
        .await?;

    let (bytes, mime) = match lookup {
        ThumbLookup::Hit { bytes, mime } => (bytes, mime),
        ThumbLookup::Miss {
            video_path,
            cache_dir,
        } => {
            let _permit =
                state.thumbnail_semaphore.acquire().await.map_err(|e| {
                    NotflixError::Internal(format!("Thumbnail semaphore closed: {e}"))
                })?;
            run_blocking(move || {
                let thumb_path =
                    find_or_generate_episode_thumbnail(&video_path, &cache_dir, &episode_id)
                        .ok_or_else(|| NotflixError::NotFound("Thumbnail not found".to_string()))?;
                let data = read_file_or_not_found(&thumb_path, "Thumbnail not found")?;
                Ok::<_, NotflixError>((data, guess_image_mime(&thumb_path)))
            })
            .await??
        }
    };

    Ok(state.cached_binary_response(mime, 86400, bytes))
}

pub(in crate::server) async fn handle_episode_preview(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<PreviewQuery>,
) -> Result<Response> {
    let ep = state
        .with_store(move |store| require_episode_for(store, &episode_id, &scope))
        .await?;

    let t = query
        .t
        .filter(|v| v.is_finite() && (0.0..=86400.0).contains(v))
        .ok_or_else(|| NotflixError::BadRequest("Invalid preview timestamp".to_string()))?;

    let clamped_t = if ep.duration_sec > 1.0 {
        t.min((ep.duration_sec - 0.5).max(0.0))
    } else {
        t
    };

    let bucket = clamped_t.round().clamp(0.0, u32::MAX as f64) as u32;
    if let Some(cached) = state.preview_cache.get(&ep.id, bucket) {
        return Ok(state.cached_binary_response("image/jpeg", 86400, cached));
    }

    let _permit = state
        .preview_semaphore
        .acquire()
        .await
        .map_err(|e| NotflixError::Internal(format!("Preview semaphore closed: {e}")))?;

    let ep_path = ep.file_path;
    let jpeg_opt =
        run_blocking(move || extract_preview_frame_jpeg(Path::new(&ep_path), clamped_t)).await?;
    drop(_permit);

    let bytes =
        jpeg_opt.ok_or_else(|| NotflixError::NotFound("Preview frame unavailable".to_string()))?;
    state.preview_cache.insert(ep.id, bucket, bytes.clone());
    Ok(state.cached_binary_response("image/jpeg", 86400, bytes))
}

pub(in crate::server) async fn handle_episode_storyboard(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<StoryboardQuery>,
) -> Result<Response> {
    let (ep, cache_dir, cached, has_ffmpeg) = state
        .with_store(move |store| {
            let ep = require_episode_for(store, &episode_id, &scope)?;
            let cache_dir = thumbs_dir(store);
            let cached = load_cached_storyboard(&cache_dir, &ep.id);
            let has_ffmpeg = cached.is_some() || resolve_ffmpeg().is_some();
            Ok((ep, cache_dir, cached, has_ffmpeg))
        })
        .await?;

    if let Some((_, meta)) = cached {
        let image_url = format!("/api/episodes/{}/storyboard/image", ep.id);
        return Ok(json_no_store(
            StatusCode::OK,
            StoryboardReadyResp {
                ready: true,
                generating: false,
                meta,
                image_url,
            },
        ));
    }

    if !has_ffmpeg {
        return Ok(json_no_store(
            StatusCode::OK,
            json!({
                "ready": false,
                "generating": false,
            }),
        ));
    }

    let hint = query
        .duration
        .filter(|d| d.is_finite() && *d >= 2.0)
        .unwrap_or(ep.duration_sec);
    state
        .storyboard_jobs
        .spawn_generation(PathBuf::from(&ep.file_path), cache_dir, ep.id, hint);

    Ok(json_no_store(
        StatusCode::OK,
        json!({
            "ready": false,
            "generating": true,
        }),
    ))
}

pub(in crate::server) async fn handle_episode_storyboard_image(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
) -> Result<Response> {
    let bytes = state
        .with_store(move |store| {
            let ep = require_episode_for(store, &episode_id, &scope)?;
            let cache_dir = thumbs_dir(store);
            let (jpg_path, _) = load_cached_storyboard(&cache_dir, &ep.id)
                .ok_or_else(|| NotflixError::NotFound("Storyboard not found".to_string()))?;
            read_file_or_not_found(&jpg_path, "Storyboard not found")
        })
        .await?;

    Ok(state.cached_binary_response("image/jpeg", 86400, bytes))
}
