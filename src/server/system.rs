//! Health check and Git auto-updater endpoints.

use std::path::Path;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use crate::error::Result;
use crate::updater::{
    apply_update_with_fallback, check_for_updates_with_fallback, get_update_mode_info,
    UpdateResult, DEFAULT_FETCH_TIMEOUT_SEC,
};
use crate::{BUILD_SHA, VERSION};

use super::auth::AdminScope;
use super::{json_no_store, lock_unpoisoned, parse_json, run_blocking, AppState};

#[derive(Deserialize, Default)]
#[serde(default)]
struct UpdateOpReq {
    timeout_sec: Option<f64>,
}

fn cache_and_respond(state: &AppState, res: UpdateResult) -> Response {
    *lock_unpoisoned(&state.last_update_result) = Some(res.clone());
    json_no_store(
        StatusCode::OK,
        serde_json::to_value(res).unwrap_or_default(),
    )
}

async fn run_update_op<F>(state: &AppState, body: &Bytes, op: F) -> Result<Response>
where
    F: FnOnce(&Path, bool, f64) -> UpdateResult + Send + 'static,
{
    let req: UpdateOpReq = parse_json(body)?;
    let timeout_sec = req
        .timeout_sec
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_FETCH_TIMEOUT_SEC)
        .clamp(1.0, 30.0);
    let _guard = state.update_lock.lock().await;
    let repo_dir = state.current_repo_dir();
    let allow_fallback = state.allow_release_fallback();
    let res = run_blocking(move || op(&repo_dir, allow_fallback, timeout_sec)).await?;
    Ok(cache_and_respond(state, res))
}

pub(super) async fn handle_health(State(state): State<AppState>) -> Response {
    let repo_dir = state.current_repo_dir();
    let allow_fallback = state.allow_release_fallback();
    let ffmpeg_manager = Arc::clone(&state.ffmpeg_manager);
    let (commit, ff) = run_blocking(move || {
        let info = get_update_mode_info(&repo_dir, allow_fallback);
        (info.local_short_sha, ffmpeg_manager.snapshot())
    })
    .await
    .unwrap_or_else(|_| (None, state.ffmpeg_manager.snapshot()));

    json_no_store(
        StatusCode::OK,
        json!({
            "status": "ok",
            "version": VERSION,
            "build_sha": BUILD_SHA,
            "commit": commit,
            "auth_enabled": state.server_config.auth_enabled,
            "ffmpeg_available": ff.ffmpeg_available,
            "ffprobe_available": ff.ffprobe_available,
            "ffmpeg_status": ff.status,
            "ffmpeg_progress": ff.progress_pct,
        }),
    )
}

pub(super) async fn handle_update_status(
    State(state): State<AppState>,
    _admin: AdminScope,
) -> Result<Response> {
    let cached = lock_unpoisoned(&state.last_update_result).clone();
    let payload = match cached {
        Some(r) => serde_json::to_value(r).unwrap_or_default(),
        None => {
            let repo_dir = state.current_repo_dir();
            let allow_fallback = state.allow_release_fallback();
            run_blocking(move || {
                serde_json::to_value(get_update_mode_info(&repo_dir, allow_fallback))
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default()
        }
    };
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_update_check(
    State(state): State<AppState>,
    _admin: AdminScope,
    body: Bytes,
) -> Result<Response> {
    run_update_op(&state, &body, check_for_updates_with_fallback).await
}

pub(super) async fn handle_update_apply(
    State(state): State<AppState>,
    _admin: AdminScope,
    body: Bytes,
) -> Result<Response> {
    let db_path = state.store.db_path().to_path_buf();
    run_update_op(
        &state,
        &body,
        move |repo_dir, allow_fallback, timeout_sec| {
            apply_update_with_fallback(repo_dir, allow_fallback, Some(&db_path), timeout_sec)
        },
    )
    .await
}
