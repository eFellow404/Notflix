//! Per-season tail outro/credits detection (audio pass with visual fallback).

use std::collections::HashMap;

use notflix_core::intro_detector::{
    discover_outro_template, match_outros_against_template, EpisodeFingerprint, IntroSpan,
    SubtitleCue,
};

use super::common::{
    discover_template_with_retry, effective_tail_duration, is_tail_eligible,
    parallel_map_with_progress, refine_and_insert_matches, MAX_REF_SAMPLE_COUNT,
    OUTRO_TAIL_SCAN_SEC, OUTRO_TAIL_STEP_SEC, REF_SAMPLING_THRESHOLD, VISUAL_TAIL_SCAN_SEC,
    VISUAL_TAIL_STEP_SEC,
};
use super::{ServerEpisodeInput, ServerScanProgress};
use crate::intro_detector::audio::extract_tail_audio_fingerprint;
use crate::intro_detector::visual::extract_tail_visual_fingerprint;

#[allow(clippy::too_many_arguments)]
fn detect_season_outros_pass<P, F>(
    season_eps: &[&ServerEpisodeInput],
    ep_by_id: &HashMap<&str, &ServerEpisodeInput>,
    tail_scan_sec: f64,
    phase: &str,
    max_workers: usize,
    on_progress: &mut P,
    extract_fn: F,
    outros: &mut HashMap<String, IntroSpan>,
    sub_cache: &mut HashMap<String, Option<Vec<SubtitleCue>>>,
) -> HashMap<String, IntroSpan>
where
    P: FnMut(ServerScanProgress),
    F: Fn(&ServerEpisodeInput) -> Option<EpisodeFingerprint> + Sync,
{
    let eligible: Vec<&ServerEpisodeInput> = season_eps
        .iter()
        .copied()
        .filter(|ep| is_tail_eligible(ep, tail_scan_sec))
        .collect();
    if eligible.len() < 2 {
        return HashMap::new();
    }

    let matches = if eligible.len() > REF_SAMPLING_THRESHOLD {
        let (template, mut all_fps, tried_indices) = discover_template_with_retry(
            &eligible,
            REF_SAMPLING_THRESHOLD,
            MAX_REF_SAMPLE_COUNT,
            |batch| {
                parallel_map_with_progress(batch, max_workers, phase, on_progress, |ep| {
                    extract_fn(ep)
                })
                .into_iter()
                .flatten()
                .collect()
            },
            |fps| {
                if fps.len() >= 2 {
                    discover_outro_template(fps)
                } else {
                    None
                }
            },
        );

        let Some(tmpl) = template else {
            return HashMap::new();
        };

        let remaining_eps: Vec<&ServerEpisodeInput> = eligible
            .iter()
            .enumerate()
            .filter(|(idx, ep)| !tried_indices.contains(idx) && !outros.contains_key(&ep.id))
            .map(|(_, &ep)| ep)
            .collect();
        if !remaining_eps.is_empty() {
            let rem_fps =
                parallel_map_with_progress(&remaining_eps, max_workers, phase, on_progress, |ep| {
                    extract_fn(ep)
                });
            all_fps.extend(rem_fps.into_iter().flatten());
        }

        match_outros_against_template(&all_fps, &tmpl)
    } else {
        let tail_fps: Vec<EpisodeFingerprint> =
            parallel_map_with_progress(&eligible, max_workers, phase, on_progress, |ep| {
                extract_fn(ep)
            })
            .into_iter()
            .flatten()
            .collect();

        if tail_fps.len() < 2 {
            return HashMap::new();
        }
        let Some(tmpl) = discover_outro_template(&tail_fps) else {
            return HashMap::new();
        };
        match_outros_against_template(&tail_fps, &tmpl)
    };

    refine_and_insert_matches(matches, ep_by_id, None, sub_cache, outros)
}

pub(super) fn detect_season_outros<P>(
    season_eps: &[&ServerEpisodeInput],
    ep_by_id: &HashMap<&str, &ServerEpisodeInput>,
    max_workers: usize,
    on_progress: &mut P,
    outros: &mut HashMap<String, IntroSpan>,
    sub_cache: &mut HashMap<String, Option<Vec<SubtitleCue>>>,
) -> HashMap<String, IntroSpan>
where
    P: FnMut(ServerScanProgress),
{
    let missing_any = season_eps.iter().any(|ep| !outros.contains_key(&ep.id));
    if !missing_any || season_eps.len() < 2 {
        return HashMap::new();
    }

    let audio_added = detect_season_outros_pass(
        season_eps,
        ep_by_id,
        OUTRO_TAIL_SCAN_SEC,
        "outro_audio",
        max_workers,
        on_progress,
        |ep| {
            let dur = effective_tail_duration(ep, OUTRO_TAIL_SCAN_SEC)?;
            extract_tail_audio_fingerprint(
                &ep.path,
                &ep.id,
                dur,
                OUTRO_TAIL_SCAN_SEC,
                OUTRO_TAIL_STEP_SEC,
            )
        },
        outros,
        sub_cache,
    );

    if !audio_added.is_empty() {
        return audio_added;
    }

    detect_season_outros_pass(
        season_eps,
        ep_by_id,
        VISUAL_TAIL_SCAN_SEC,
        "outro_visual",
        max_workers,
        on_progress,
        |ep| {
            let dur = effective_tail_duration(ep, VISUAL_TAIL_SCAN_SEC)?;
            extract_tail_visual_fingerprint(
                &ep.path,
                &ep.id,
                dur,
                VISUAL_TAIL_SCAN_SEC,
                VISUAL_TAIL_STEP_SEC,
            )
        },
        outros,
        sub_cache,
    )
}
