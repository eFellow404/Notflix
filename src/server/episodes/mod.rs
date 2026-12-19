//! Episode playback progress, manual intro override, tracks, subtitles, previews, and streaming.

mod previews;
mod streaming;

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::linked_list::EpisodeNode;
use crate::media::{content_disposition_attachment, probe_audio_tracks};
use crate::server::auth::AuthScope;
use crate::server::http::{binary_response, json_no_store, parse_json, require_episode_for};
use crate::server::AppState;
use crate::storage::NotflixStore;
use crate::subtitles::{discover_subtitles, load_subtitle_as_vtt};

pub(in crate::server) use previews::{
    handle_episode_preview, handle_episode_storyboard, handle_episode_storyboard_image,
    handle_episode_thumbnail, PreviewFrameCache, StoryboardManager,
};
pub(in crate::server) use streaming::{
    handle_download_get, handle_download_head, handle_stream_get, handle_stream_head,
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
pub(in crate::server) struct SubtitleQuery {
    download: Option<u8>,
}

pub(in crate::server) fn thumbs_dir(store: &NotflixStore) -> PathBuf {
    store.db_dir().join("thumbs")
}

fn episode_json_or_404(store: &NotflixStore, node: Option<EpisodeNode>) -> Result<Value> {
    let node = node.ok_or_else(|| NotflixError::NotFound("Episode not found".to_string()))?;
    let ep_json = store.episode_to_json_with_links(&node)?;
    Ok(json!({ "episode": ep_json }))
}

pub(in crate::server) async fn handle_progress_update(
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

pub(in crate::server) async fn handle_intro_update(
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

pub(in crate::server) async fn handle_episode_tracks(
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

pub(in crate::server) async fn handle_episode_subtitle(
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
