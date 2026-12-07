//! Episode playback progress, manual intro override, and byte-range streaming endpoints.

use std::path::Path;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::error::{NotflixError, Result};
use crate::linked_list::EpisodeNode;
use crate::media::{
    find_or_generate_episode_thumbnail, guess_image_mime, probe_audio_tracks, stream_remuxed_video,
    stream_video_file,
};
use crate::storage::NotflixStore;
use crate::subtitles::{discover_subtitles, load_subtitle_as_vtt};

use super::auth::AuthScope;
use super::{
    binary_response, json_no_store, media_cache_control, parse_json, read_file_or_not_found,
    require_episode_for, AppState,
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

fn episode_or_404(store: &NotflixStore, node: Option<EpisodeNode>) -> Result<Response> {
    let node = node.ok_or_else(|| NotflixError::NotFound("Episode not found".to_string()))?;
    let ep_json = store.episode_to_json_with_links(&node)?;
    Ok(json_no_store(StatusCode::OK, json!({ "episode": ep_json })))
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

    let updated = state.store.update_progress_for(
        &episode_id,
        req.position_sec,
        req.duration_sec,
        req.watched,
        req.set_current,
        req.reset_position.unwrap_or(false),
        &scope,
    )?;
    episode_or_404(&state.store, updated)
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

    let updated = state.store.set_episode_intro_for(
        &episode_id,
        start_sec,
        end_sec,
        1.0,
        "manual",
        &scope,
    )?;
    episode_or_404(&state.store, updated)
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
) -> Result<Response> {
    let vtt = state
        .with_store(move |store| {
            let ep = require_episode_for(store, &episode_id, &scope)?;
            let tracks = discover_subtitles(Path::new(&ep.file_path));
            let track = tracks
                .get(sub_index)
                .ok_or_else(|| NotflixError::NotFound("Subtitle track not found".to_string()))?;
            load_subtitle_as_vtt(track)
        })
        .await?;

    Ok(binary_response(
        StatusCode::OK,
        "text/vtt; charset=utf-8",
        "no-store",
        vtt.into_bytes(),
    ))
}

pub(super) async fn handle_episode_thumbnail(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
) -> Result<Response> {
    let (bytes, mime) = state
        .with_store(move |store| {
            let ep = require_episode_for(store, &episode_id, &scope)?;
            let cache_dir = store.db_dir().join("thumbs");
            let thumb_path = find_or_generate_episode_thumbnail(
                Path::new(&ep.file_path),
                &cache_dir,
                &episode_id,
            )
            .ok_or_else(|| NotflixError::NotFound("Thumbnail not found".to_string()))?;
            let data = read_file_or_not_found(&thumb_path, "Thumbnail not found")?;
            Ok((data, guess_image_mime(&thumb_path)))
        })
        .await?;

    let cache_control = media_cache_control(state.server_config.auth_enabled, 86400);
    Ok(binary_response(StatusCode::OK, mime, &cache_control, bytes))
}

pub(super) async fn handle_stream_get(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let ep = match require_episode_for(&state.store, &episode_id, &scope) {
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
    let ep = match require_episode_for(&state.store, &episode_id, &scope) {
        Ok(ep) => ep,
        Err(NotflixError::NotFound(_)) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return e.into_response(),
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    stream_video_file(Path::new(&ep.file_path), range, true).await
}
