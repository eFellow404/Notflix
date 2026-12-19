//! Episode HTTP 206 byte-range streaming, audio remuxing, and attachment downloads.

use std::path::Path;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::error::NotflixError;
use crate::linked_list::EpisodeNode;
use crate::media::{
    stream_remuxed_download, stream_remuxed_video, stream_video_download, stream_video_file,
};
use crate::server::auth::AuthScope;
use crate::server::http::require_episode_for;
use crate::server::AppState;
use crate::storage::{ShowRecord, UserScope};

#[derive(Deserialize, Default)]
pub(in crate::server) struct StreamQuery {
    remux: Option<u8>,
    start: Option<f64>,
    audio: Option<usize>,
}

#[derive(Deserialize, Default)]
pub(in crate::server) struct DownloadQuery {
    remux: Option<u8>,
    audio: Option<usize>,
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

fn not_found_or_err(err: NotflixError, head_only: bool) -> Response {
    match err {
        NotflixError::NotFound(_) if head_only => StatusCode::NOT_FOUND.into_response(),
        other => other.into_response(),
    }
}

async fn serve_episode_stream(
    state: AppState,
    scope: UserScope,
    episode_id: String,
    query: Option<StreamQuery>,
    headers: HeaderMap,
    head_only: bool,
) -> Response {
    let ep = match state
        .with_store(move |store| require_episode_for(store, &episode_id, &scope))
        .await
    {
        Ok(ep) => ep,
        Err(e) => return not_found_or_err(e, head_only),
    };
    if !head_only {
        if let Some(q) = query.filter(|q| q.remux == Some(1)) {
            let start_sec = q
                .start
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(0.0);
            return stream_remuxed_video(Path::new(&ep.file_path), start_sec, q.audio).await;
        }
    }
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    stream_video_file(Path::new(&ep.file_path), range, head_only).await
}

async fn serve_episode_download(
    state: AppState,
    scope: UserScope,
    episode_id: String,
    query: DownloadQuery,
    headers: HeaderMap,
    head_only: bool,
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
        Err(e) => return not_found_or_err(e, head_only),
    };

    let remux = query.remux == Some(1);
    let filename = build_download_filename(&show, &ep, remux);
    if !head_only && remux {
        return stream_remuxed_download(Path::new(&ep.file_path), query.audio, &filename).await;
    }
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    stream_video_download(Path::new(&ep.file_path), range, head_only, &filename).await
}

pub(in crate::server) async fn handle_stream_get(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    serve_episode_stream(state, scope, episode_id, Some(query), headers, false).await
}

pub(in crate::server) async fn handle_stream_head(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    serve_episode_stream(state, scope, episode_id, None, headers, true).await
}

pub(in crate::server) async fn handle_download_get(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<DownloadQuery>,
    headers: HeaderMap,
) -> Response {
    serve_episode_download(state, scope, episode_id, query, headers, false).await
}

pub(in crate::server) async fn handle_download_head(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<DownloadQuery>,
    headers: HeaderMap,
) -> Response {
    serve_episode_download(state, scope, episode_id, query, headers, true).await
}
