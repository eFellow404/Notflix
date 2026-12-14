//! Episode playback progress, manual intro override, and byte-range streaming endpoints.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::error::{NotflixError, Result};
use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::linked_list::EpisodeNode;
use crate::media::{
    content_disposition_attachment, extract_preview_frame_jpeg, find_existing_episode_thumbnail,
    find_or_generate_episode_thumbnail, generate_or_load_storyboard, guess_image_mime,
    load_cached_storyboard, probe_audio_tracks, stream_remuxed_download, stream_remuxed_video,
    stream_video_download, stream_video_file, StoryboardMeta,
};
use crate::storage::{NotflixStore, ShowRecord};
use crate::subtitles::{discover_subtitles, load_subtitle_as_vtt};

use super::auth::AuthScope;
use super::{
    binary_response, json_no_store, lock_unpoisoned, parse_json, read_file_or_not_found,
    require_episode_for, run_blocking, AppState,
};

#[derive(Deserialize, Default)]
#[serde(default)]
struct ProgressUpdateReq {
    position_sec: Option<f64>,
    duration_sec: Option<f64>,
    watched: Option<bool>,
    set_current: Option<bool>,
    reset_position: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct IntroUpdateReq {
    clear: Option<bool>,
    intro_start_sec: Option<f64>,
    intro_end_sec: Option<f64>,
}

#[derive(Deserialize, Default)]
pub(super) struct StreamQuery {
    remux: Option<u8>,
    start: Option<f64>,
    audio: Option<usize>,
}

#[derive(Deserialize, Default)]
pub(super) struct DownloadQuery {
    remux: Option<u8>,
    audio: Option<usize>,
}

#[derive(Deserialize, Default)]
pub(super) struct SubtitleQuery {
    download: Option<u8>,
}

#[derive(Deserialize, Default)]
pub(super) struct PreviewQuery {
    t: Option<f64>,
}

#[derive(Deserialize, Default)]
pub(super) struct StoryboardQuery {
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
pub struct PreviewFrameCache {
    inner: StdMutex<PreviewCacheInner>,
}

impl PreviewFrameCache {
    pub(super) fn new() -> Self {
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
pub struct StoryboardManager {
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
    pub(super) fn new() -> Self {
        Self {
            in_flight: StdMutex::new(HashSet::new()),
            semaphore: Semaphore::new(1),
        }
    }

    pub(super) fn spawn_generation(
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

    pub(super) async fn generate_storyboard_and_wait(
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

pub(super) fn thumbs_dir(store: &NotflixStore) -> PathBuf {
    store.db_dir().join("thumbs")
}

fn episode_json_or_404(store: &NotflixStore, node: Option<EpisodeNode>) -> Result<Value> {
    let node = node.ok_or_else(|| NotflixError::NotFound("Episode not found".to_string()))?;
    let ep_json = store.episode_to_json_with_links(&node)?;
    Ok(json!({ "episode": ep_json }))
}

pub(super) async fn handle_progress_update(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: ProgressUpdateReq = parse_json(&body)?;
    if req.position_sec.is_none() && req.watched.is_none() {
        return Err(NotflixError::BadRequest(
            "position_sec or watched is required".to_string(),
        ));
    }

    let payload = state
        .with_store(move |store| {
            let updated = store.update_progress_for(
                &episode_id,
                req.position_sec,
                req.duration_sec,
                req.watched,
                req.set_current,
                req.reset_position.unwrap_or(false),
                &scope,
            )?;
            episode_json_or_404(store, updated)
        })
        .await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_intro_update(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: IntroUpdateReq = parse_json(&body)?;
    let (start_sec, end_sec) = if req.clear.unwrap_or(false) {
        (None, None)
    } else {
        match (req.intro_start_sec, req.intro_end_sec) {
            (None, None) => (None, None),
            (Some(start), Some(end)) => (Some(start), Some(end)),
            _ => {
                return Err(NotflixError::BadRequest(
                    "intro_start_sec and intro_end_sec must be numbers".to_string(),
                ));
            }
        }
    };

    let payload = state
        .with_store(move |store| {
            let updated = store.set_episode_intro_for(
                &episode_id,
                start_sec,
                end_sec,
                1.0,
                "manual",
                &scope,
            )?;
            episode_json_or_404(store, updated)
        })
        .await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_episode_tracks(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
) -> Result<Response> {
    let payload = state
        .with_store(move |store| {
            let ep = require_episode_for(store, &episode_id, &scope)?;
            let ep_path = Path::new(&ep.file_path);
            let subtitles = discover_subtitles(ep_path);
            let audio = probe_audio_tracks(ep_path);
            let needs_remux_hint = !audio.is_empty() && audio.iter().all(|t| !t.browser_compatible);
            Ok(json!({
                "subtitles": subtitles,
                "audio": audio,
                "needs_remux_hint": needs_remux_hint,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_episode_subtitle(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath((episode_id, sub_index)): AxumPath<(String, usize)>,
    Query(query): Query<SubtitleQuery>,
) -> Result<Response> {
    let (vtt, attachment_name) = state
        .with_store(move |store| {
            let ep = require_episode_for(store, &episode_id, &scope)?;
            let tracks = discover_subtitles(Path::new(&ep.file_path));
            let track = tracks
                .get(sub_index)
                .ok_or_else(|| NotflixError::NotFound("Subtitle track not found".to_string()))?;
            let stem = Path::new(&ep.file_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("subtitles");
            let lang = if track.lang.trim().is_empty() {
                "und"
            } else {
                track.lang.trim()
            };
            let vtt = load_subtitle_as_vtt(track)?;
            let attachment = if query.download == Some(1) {
                Some(format!("{stem}.{lang}.vtt"))
            } else {
                None
            };
            Ok((vtt, attachment))
        })
        .await?;

    let mut resp = binary_response(
        StatusCode::OK,
        "text/vtt; charset=utf-8",
        "no-store",
        vtt.into_bytes(),
    );
    if let Some(name) = attachment_name {
        resp.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            content_disposition_attachment(&name),
        );
    }
    Ok(resp)
}

pub(super) async fn handle_episode_thumbnail(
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

pub(super) async fn handle_episode_preview(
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

pub(super) async fn handle_episode_storyboard(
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

pub(super) async fn handle_episode_storyboard_image(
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

pub(super) async fn handle_stream_get(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let ep = match state
        .with_store(move |store| require_episode_for(store, &episode_id, &scope))
        .await
    {
        Ok(ep) => ep,
        Err(e) => return e.into_response(),
    };
    if query.remux == Some(1) {
        let start_sec = query
            .start
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        return stream_remuxed_video(Path::new(&ep.file_path), start_sec, query.audio).await;
    }
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    stream_video_file(Path::new(&ep.file_path), range, false).await
}

pub(super) async fn handle_stream_head(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let ep = match state
        .with_store(move |store| require_episode_for(store, &episode_id, &scope))
        .await
    {
        Ok(ep) => ep,
        Err(NotflixError::NotFound(_)) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return e.into_response(),
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    stream_video_file(Path::new(&ep.file_path), range, true).await
}

fn sanitize_filename_part(raw: &str) -> String {
    let replaced: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                ' '
            } else {
                c
            }
        })
        .collect();
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_download_filename(show: &ShowRecord, ep: &EpisodeNode, remux: bool) -> String {
    let ext = if remux {
        "mp4"
    } else {
        Path::new(&ep.file_path)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("mp4")
    };
    let show_name = sanitize_filename_part(&show.name);
    let base = if show.media_type == "movie" {
        if show_name.is_empty() {
            "movie".to_string()
        } else {
            show_name
        }
    } else {
        let code = sanitize_filename_part(&ep.display_code());
        let title = sanitize_filename_part(&ep.title);
        let mut parts = Vec::new();
        if !show_name.is_empty() {
            parts.push(show_name);
        }
        if !code.is_empty() {
            parts.push(code.clone());
        }
        if !title.is_empty() && !title.eq_ignore_ascii_case(&code) {
            parts.push(title);
        }
        if parts.is_empty() {
            "episode".to_string()
        } else {
            parts.join(" - ")
        }
    };
    format!("{base}.{ext}")
}

pub(super) async fn handle_download_get(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<DownloadQuery>,
    headers: HeaderMap,
) -> Response {
    let (ep, show) = match state
        .with_store(move |store| {
            store
                .get_episode_for(&episode_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Episode not found".to_string()))
        })
        .await
    {
        Ok(pair) => pair,
        Err(e) => return e.into_response(),
    };

    let remux = query.remux == Some(1);
    let filename = build_download_filename(&show, &ep, remux);
    if remux {
        return stream_remuxed_download(Path::new(&ep.file_path), query.audio, &filename).await;
    }
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    stream_video_download(Path::new(&ep.file_path), range, false, &filename).await
}

pub(super) async fn handle_download_head(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<DownloadQuery>,
    headers: HeaderMap,
) -> Response {
    let (ep, show) = match state
        .with_store(move |store| {
            store
                .get_episode_for(&episode_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Episode not found".to_string()))
        })
        .await
    {
        Ok(pair) => pair,
        Err(NotflixError::NotFound(_)) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return e.into_response(),
    };

    let remux = query.remux == Some(1);
    let filename = build_download_filename(&show, &ep, remux);
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    stream_video_download(Path::new(&ep.file_path), range, true, &filename).await
}
