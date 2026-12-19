//! Server-only intro and outro/credits detection HTTP endpoints and background job manager.

mod manager;
mod worker;

use std::path::PathBuf;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::error::{NotflixError, Result};
use crate::ffmpeg_bin::{resolve_ffmpeg, FfmpegManager};
use crate::intro_detector::{detect_chapters_server, ChapterScanResult, ServerEpisodeInput};
use crate::linked_list::{EpisodeLinkedList, LinkedListJson};
use crate::server::auth::AuthScope;
use crate::server::http::{json_no_store, parse_json, run_blocking};
use crate::server::AppState;
use crate::storage::ShowRecord;

pub(in crate::server) use manager::{IntroJobManager, IntroJobStatus};
pub(in crate::server) use worker::scan_show_and_wait;
use worker::{enqueue_background_scan_with_chapters, persist_show_detection};

#[derive(Deserialize, Default)]
#[serde(default)]
struct DetectIntrosReq {
    force: Option<bool>,
}

#[derive(Serialize)]
struct DetectIntrosResponse {
    show: ShowRecord,
    linked_list: LinkedListJson,
    #[serde(flatten)]
    status: IntroJobStatus,
}

/// Queue a background intro/outro scan if `show` is a multi-episode TV show (`media_type != "movie" && ll.len() >= 2`).
pub(in crate::server) fn maybe_enqueue_intro_scan(
    state: &AppState,
    show: &ShowRecord,
    ll: &EpisodeLinkedList,
) {
    if show.media_type != "movie" && ll.len() >= 2 {
        enqueue_background_scan_with_chapters(state, show.id.clone(), None, false);
    }
}

pub(super) fn build_server_inputs(ll: &EpisodeLinkedList) -> Vec<ServerEpisodeInput> {
    let non_extras: Vec<_> = ll.iter().filter(|n| !n.is_extra).collect();
    let targets = if non_extras.len() >= 2 {
        non_extras
    } else {
        ll.iter().collect()
    };
    targets
        .into_iter()
        .map(|n| ServerEpisodeInput {
            id: n.id.clone(),
            path: PathBuf::from(&n.file_path),
            duration_sec: n.duration_sec,
            season: n.season,
        })
        .collect()
}

pub(super) fn chapters_sufficient(
    chapters: &ChapterScanResult,
    total: usize,
    ffmpeg_manager: &FfmpegManager,
) -> bool {
    let ffmpeg_unavailable = resolve_ffmpeg().is_none() && !ffmpeg_manager.is_any_downloading();
    total > 0
        && chapters.intros.len() >= total
        && (ffmpeg_unavailable || chapters.outros.len() >= total)
}

fn detect_intros_response(
    show: ShowRecord,
    ll: EpisodeLinkedList,
    status: IntroJobStatus,
) -> Response {
    json_no_store(
        StatusCode::OK,
        DetectIntrosResponse {
            show,
            linked_list: ll.to_json(),
            status,
        },
    )
}

pub(in crate::server) async fn handle_detect_intros(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: DetectIntrosReq = parse_json(&body)?;
    let force = req.force.unwrap_or(false);

    let sid = show_id.clone();
    let sc = scope.clone();
    let (show, ll) = state
        .with_store(move |store| {
            let (show, ll) = store
                .get_show_for(&sid, &sc)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            if !sc.can_manage_show(&show) {
                return Err(NotflixError::Forbidden(
                    "You do not have permission to detect intros for this show".to_string(),
                ));
            }
            Ok((show, ll))
        })
        .await?;

    if show.media_type == "movie" || ll.len() < 2 {
        let status = IntroJobStatus::done(show_id, 0, 0, 0, 0, "insufficient_episodes", None);
        state.intro_jobs.set_completed_sync(status.clone());
        return Ok(detect_intros_response(show, ll, status));
    }

    if !force {
        if let Some(existing) = state.intro_jobs.scanning_if_chapters_checked(&show_id) {
            return Ok(detect_intros_response(show, ll, existing));
        }
    }

    let inputs = build_server_inputs(&ll);
    let total = inputs.len();
    let chapter_inputs = inputs.clone();
    let chapter_result = run_blocking(move || detect_chapters_server(&chapter_inputs)).await?;

    if chapters_sufficient(&chapter_result, total, &state.ffmpeg_manager) {
        let detected_count = chapter_result.intros.len();
        let outro_detected_count = chapter_result.outros.len();
        let (updated_show, updated_ll) = persist_show_detection(
            &state,
            &show_id,
            Some(&scope),
            chapter_result.intros,
            chapter_result.outros,
            force,
            true,
        )
        .await?
        .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;

        let status = IntroJobStatus::done(
            show_id,
            total,
            total,
            detected_count,
            outro_detected_count,
            "chapters",
            None,
        );
        state.intro_jobs.set_completed_sync(status.clone());
        return Ok(detect_intros_response(updated_show, updated_ll, status));
    }

    let status =
        enqueue_background_scan_with_chapters(&state, show_id, Some(chapter_result), force);
    Ok(detect_intros_response(show, ll, status))
}

pub(in crate::server) async fn handle_intro_status(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
) -> Result<Response> {
    let sid = show_id.clone();
    let (show, ll) = state
        .with_store(move |store| {
            store
                .get_show_for(&sid, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))
        })
        .await?;

    let ffmpeg_downloading = state.ffmpeg_manager.is_downloading();
    let ffmpeg_progress = if ffmpeg_downloading {
        state.ffmpeg_manager.snapshot().progress_pct
    } else {
        None
    };

    let mut status = state
        .intro_jobs
        .status_for(&show_id)
        .unwrap_or_else(|| IntroJobStatus::idle(show_id, &show, &ll));

    if ffmpeg_downloading {
        status.ffmpeg_downloading = true;
        status.ffmpeg_progress = ffmpeg_progress;
    }

    Ok(json_no_store(StatusCode::OK, status))
}
