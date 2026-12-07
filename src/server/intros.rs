//! Intro and outro/credits detection HTTP endpoint.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::intro_detector::{
    build_fingerprint, detect_show_intros_server, detect_show_outros_server,
    discover_intro_template_default, find_shared_outros, match_episodes_against_template,
    EpisodeFingerprint, IntroSpan, IntroTemplate,
};
use crate::linked_list::EpisodeLinkedList;

use super::auth::AuthScope;
use super::{deserialize_opt_lenient_string, json_no_store, parse_json, AppState};

const MIN_TEMPLATE_STEP_SEC: f64 = 0.25;

type EpisodeSpec = (String, PathBuf, f64);

#[derive(Deserialize, Default)]
#[serde(default)]
struct DetectIntrosReq {
    force: Option<bool>,
    mark_scanned: Option<bool>,
    intro_template: Option<Value>,
    fingerprints: Option<Vec<Value>>,
    tail_fingerprints: Option<Vec<Value>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ClientFingerprintDto {
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    episode_id: Option<String>,
    vectors: Vec<Vec<f64>>,
    step_sec: Option<f64>,
    duration_sec: Option<f64>,
    offset_sec: Option<f64>,
    flat_flags: Option<Vec<bool>>,
}

struct IntroDetectionPass {
    detected: HashMap<String, IntroSpan>,
    method: String,
    needs_visual: bool,
    mark_scanned: bool,
    intro_template: Option<IntroTemplate>,
}

fn parse_client_fingerprints(
    raw_fps: Vec<Value>,
    valid_ids: &HashSet<&str>,
) -> Vec<EpisodeFingerprint> {
    raw_fps
        .into_iter()
        .filter_map(|item| {
            let dto: ClientFingerprintDto = serde_json::from_value(item).ok()?;
            let ep_id = dto
                .episode_id
                .filter(|id| valid_ids.contains(id.as_str()))?;
            if dto.vectors.is_empty() {
                return None;
            }
            let step_sec = dto.step_sec.unwrap_or(1.5);
            let duration_sec = dto.duration_sec.unwrap_or(0.0);
            let offset_sec = dto.offset_sec.unwrap_or(0.0);
            if !offset_sec.is_finite() || offset_sec < 0.0 {
                return None;
            }
            Some(
                build_fingerprint(
                    ep_id,
                    step_sec,
                    &dto.vectors,
                    dto.flat_flags.as_deref(),
                    duration_sec,
                    "visual",
                    8.0,
                )
                .with_offset(offset_sec),
            )
        })
        .collect()
}

fn episode_detection_inputs(ll: &EpisodeLinkedList) -> Vec<EpisodeSpec> {
    let non_extras: Vec<_> = ll.iter().filter(|n| !n.is_extra).collect();
    let targets = if non_extras.len() >= 2 {
        non_extras
    } else {
        ll.iter().collect()
    };
    targets
        .into_iter()
        .map(|n| (n.id.clone(), PathBuf::from(&n.file_path), n.duration_sec))
        .collect()
}

fn parse_intro_template(raw: Option<Value>) -> Result<Option<IntroTemplate>> {
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let tmpl: IntroTemplate = serde_json::from_value(val)
        .map_err(|_| NotflixError::BadRequest("Invalid intro_template".to_string()))?;
    if tmpl.vectors.is_empty()
        || tmpl.vectors.len() != tmpl.flat_flags.len()
        || !tmpl.step_sec.is_finite()
        || tmpl.step_sec < MIN_TEMPLATE_STEP_SEC
    {
        return Err(NotflixError::BadRequest(
            "Invalid intro_template".to_string(),
        ));
    }
    Ok(Some(tmpl))
}

fn run_intro_pass(
    fingerprints: Option<Vec<Value>>,
    mark_scanned_opt: Option<bool>,
    ll: &EpisodeLinkedList,
    valid_ids: &HashSet<&str>,
    request_template: Option<IntroTemplate>,
    ep_specs: &mut Option<Vec<EpisodeSpec>>,
) -> IntroDetectionPass {
    let Some(raw_fps) = fingerprints else {
        let specs = ep_specs.get_or_insert_with(|| episode_detection_inputs(ll));
        let (detected, method, needs_visual) = detect_show_intros_server(specs, true);
        return IntroDetectionPass {
            detected,
            method,
            needs_visual,
            mark_scanned: !needs_visual,
            intro_template: None,
        };
    };

    let parsed_fps = parse_client_fingerprints(raw_fps, valid_ids);
    let (detected, intro_template) = if let Some(tmpl) = request_template {
        let detected = match_episodes_against_template(&parsed_fps, &tmpl);
        (detected, Some(tmpl))
    } else {
        let discovered = discover_intro_template_default(&parsed_fps);
        let detected = discovered
            .as_ref()
            .map(|t| match_episodes_against_template(&parsed_fps, t))
            .unwrap_or_default();
        (detected, discovered)
    };

    IntroDetectionPass {
        detected,
        method: "visual".to_string(),
        needs_visual: false,
        mark_scanned: mark_scanned_opt.unwrap_or(true),
        intro_template,
    }
}

fn run_outro_pass(
    tail_fingerprints: Option<Vec<Value>>,
    ll: &EpisodeLinkedList,
    valid_ids: &HashSet<&str>,
    ep_specs: &mut Option<Vec<EpisodeSpec>>,
) -> HashMap<String, IntroSpan> {
    if let Some(raw_tails) = tail_fingerprints {
        let parsed_tails = parse_client_fingerprints(raw_tails, valid_ids);
        if parsed_tails.len() >= 2 {
            return find_shared_outros(&parsed_tails);
        }
    }
    let specs = ep_specs.get_or_insert_with(|| episode_detection_inputs(ll));
    detect_show_outros_server(specs, true)
}

pub(super) async fn handle_detect_intros(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: DetectIntrosReq = parse_json(&body)?;
    let request_template = parse_intro_template(req.intro_template)?;
    let force = req.force.unwrap_or(false);
    let ffmpeg_manager = Arc::clone(&state.ffmpeg_manager);

    let payload = state
        .with_store(move |store| {
            let (show, ll) = store
                .get_show_for(&show_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            if !scope.can_manage_show(&show) {
                return Err(NotflixError::Forbidden(
                    "You do not have permission to detect intros for this show".to_string(),
                ));
            }

            let valid_ids: HashSet<&str> = ll.iter().map(|n| n.id.as_str()).collect();
            let mut ep_specs = None;
            let pass = run_intro_pass(
                req.fingerprints,
                req.mark_scanned,
                &ll,
                &valid_ids,
                request_template,
                &mut ep_specs,
            );
            let outros = run_outro_pass(req.tail_fingerprints, &ll, &valid_ids, &mut ep_specs);

            let detected_count = pass.detected.len();
            let (mut updated_show, mut updated_ll) = store
                .save_show_intros(&show_id, &pass.detected, !force, pass.mark_scanned)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;

            let outro_count = outros.len();
            if !outros.is_empty() {
                if let Some((show_after, ll_after)) =
                    store.save_show_outros(&show_id, &outros, true)?
                {
                    updated_show = show_after;
                    updated_ll = ll_after;
                }
            }

            if !scope.is_local() {
                if let Some((scoped_show, scoped_ll)) = store.get_show_for(&show_id, &scope)? {
                    updated_show = scoped_show;
                    updated_ll = scoped_ll;
                }
            }

            let (ffmpeg_downloading, ffmpeg_progress) =
                if pass.needs_visual && ffmpeg_manager.is_downloading() {
                    (true, ffmpeg_manager.snapshot().progress_pct)
                } else {
                    (false, None)
                };

            Ok(json!({
                "show": updated_show,
                "linked_list": updated_ll.to_json(),
                "detected_count": detected_count,
                "outro_detected_count": outro_count,
                "method": pass.method,
                "needs_client_visual_scan": pass.needs_visual,
                "intro_template": pass.intro_template,
                "ffmpeg_downloading": ffmpeg_downloading,
                "ffmpeg_progress": ffmpeg_progress,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}
