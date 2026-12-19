//! Per-season audio and visual intro detection passes with windowed matching.

use std::collections::HashMap;

use notflix_core::intro_detector::{
    discover_intro_template_default, match_episodes_against_template, IntroSpan, IntroTemplate,
    SubtitleCue, DEFAULT_AUDIO_STEP_SEC,
};

use super::common::{
    discover_template_with_retry, extract_audio_batch, intro_scan_max_sec,
    parallel_map_with_progress, refine_and_insert_matches, RmsEnvelopeMap, AUDIO_WINDOW_PAD_SEC,
    MAX_REF_SAMPLE_COUNT, REF_SAMPLING_THRESHOLD, SERVER_VISUAL_STEP_SEC, VISUAL_WINDOW_PAD_SEC,
};
use super::{ServerEpisodeInput, ServerScanProgress};
use crate::intro_detector::audio::{extract_audio_analysis, extract_audio_analysis_window};
use crate::intro_detector::visual::extract_visual_fingerprint;

fn match_remaining_audio_windowed<P>(
    remaining_eps: &[&ServerEpisodeInput],
    tmpl: &IntroTemplate,
    median_start: f64,
    max_workers: usize,
    on_progress: &mut P,
    rms_by_id: &mut RmsEnvelopeMap,
    matched: &mut HashMap<String, IntroSpan>,
) where
    P: FnMut(ServerScanProgress),
{
    let tmpl_dur = (tmpl.vectors.len() as f64) * tmpl.step_sec;
    let rem_results = parallel_map_with_progress(
        remaining_eps,
        max_workers,
        "audio_match",
        on_progress,
        |ep| {
            let max_sec = intro_scan_max_sec(ep.duration_sec);
            let win_start = (median_start - AUDIO_WINDOW_PAD_SEC).max(0.0);
            let win_len = (tmpl_dur + 2.0 * AUDIO_WINDOW_PAD_SEC)
                .min((max_sec - win_start).max(tmpl_dur + 30.0));

            if win_start > 0.0 || win_len < max_sec - 30.0 {
                if let Some(win_analysis) = extract_audio_analysis_window(
                    &ep.path,
                    &ep.id,
                    win_start,
                    win_len,
                    DEFAULT_AUDIO_STEP_SEC,
                ) {
                    let win_off = win_analysis.fingerprint.offset_sec;
                    if let Some(span) =
                        match_episodes_against_template(&[win_analysis.fingerprint], tmpl)
                            .remove(&ep.id)
                    {
                        return Some((
                            ep.id.clone(),
                            span,
                            win_analysis.rms_envelope,
                            win_analysis.rms_step_sec,
                            win_off,
                        ));
                    }
                }
            }

            let full_analysis =
                extract_audio_analysis(&ep.path, &ep.id, max_sec, DEFAULT_AUDIO_STEP_SEC)?;
            let full_off = full_analysis.fingerprint.offset_sec;
            let span = match_episodes_against_template(&[full_analysis.fingerprint], tmpl)
                .remove(&ep.id)?;
            Some((
                ep.id.clone(),
                span,
                full_analysis.rms_envelope,
                full_analysis.rms_step_sec,
                full_off,
            ))
        },
    );

    for (ep_id, span, rms_env, rms_step, rms_off) in rem_results.into_iter().flatten() {
        rms_by_id.insert(ep_id.clone(), (rms_env, rms_step, rms_off));
        matched.insert(ep_id, span);
    }
}

pub(super) fn detect_season_intros_audio<P>(
    season_eps: &[&ServerEpisodeInput],
    ep_by_id: &HashMap<&str, &ServerEpisodeInput>,
    max_workers: usize,
    on_progress: &mut P,
    intros: &mut HashMap<String, IntroSpan>,
    sub_cache: &mut HashMap<String, Option<Vec<SubtitleCue>>>,
) -> (HashMap<String, IntroSpan>, Option<IntroTemplate>)
where
    P: FnMut(ServerScanProgress),
{
    let mut rms_by_id: RmsEnvelopeMap = HashMap::new();
    let (template, ref_fps, _) = discover_template_with_retry(
        season_eps,
        REF_SAMPLING_THRESHOLD,
        REF_SAMPLING_THRESHOLD,
        |batch| {
            let mut fps = Vec::with_capacity(batch.len());
            extract_audio_batch(
                batch,
                max_workers,
                "audio_refs",
                on_progress,
                &mut rms_by_id,
                &mut fps,
            );
            fps
        },
        discover_intro_template_default,
    );

    let Some(tmpl) = template else {
        return (HashMap::new(), None);
    };

    let remaining_eps: Vec<&ServerEpisodeInput> = season_eps
        .iter()
        .copied()
        .filter(|ep| !rms_by_id.contains_key(&ep.id) && !intros.contains_key(&ep.id))
        .collect();

    let mut matched = match_episodes_against_template(&ref_fps, &tmpl);

    if !remaining_eps.is_empty() {
        let mut ref_starts: Vec<f64> = matched.values().map(|s| s.start_sec).collect();
        if ref_starts.is_empty() {
            let mut rem_fps = Vec::new();
            extract_audio_batch(
                &remaining_eps,
                max_workers,
                "audio_match",
                on_progress,
                &mut rms_by_id,
                &mut rem_fps,
            );
            matched.extend(match_episodes_against_template(&rem_fps, &tmpl));
        } else {
            ref_starts.sort_by(f64::total_cmp);
            let median_start = ref_starts[ref_starts.len() / 2];
            match_remaining_audio_windowed(
                &remaining_eps,
                &tmpl,
                median_start,
                max_workers,
                on_progress,
                &mut rms_by_id,
                &mut matched,
            );
        }
    }

    let inserted =
        refine_and_insert_matches(matched, ep_by_id, Some(&rms_by_id), sub_cache, intros);
    (inserted, Some(tmpl))
}

fn match_remaining_visual_windowed<P>(
    remaining_eps: &[&ServerEpisodeInput],
    tmpl: &IntroTemplate,
    median_start: f64,
    max_workers: usize,
    on_progress: &mut P,
    matched: &mut HashMap<String, IntroSpan>,
) where
    P: FnMut(ServerScanProgress),
{
    let tmpl_dur = (tmpl.vectors.len() as f64) * tmpl.step_sec;
    let rem_matches = parallel_map_with_progress(
        remaining_eps,
        max_workers,
        "visual_match",
        on_progress,
        |ep| {
            let max_sec = intro_scan_max_sec(ep.duration_sec);
            let win_start = (median_start - VISUAL_WINDOW_PAD_SEC).max(0.0);
            let win_len = (tmpl_dur + 2.0 * VISUAL_WINDOW_PAD_SEC)
                .min((max_sec - win_start).max(tmpl_dur + 10.0));

            if let Some(win_fp) = extract_visual_fingerprint(
                &ep.path,
                &ep.id,
                win_start,
                win_len,
                SERVER_VISUAL_STEP_SEC,
                ep.duration_sec,
            ) {
                if let Some(span) = match_episodes_against_template(&[win_fp], tmpl).remove(&ep.id)
                {
                    return Some((ep.id.clone(), span));
                }
            }

            if win_start > 0.0 || win_len < max_sec {
                if let Some(full_fp) = extract_visual_fingerprint(
                    &ep.path,
                    &ep.id,
                    0.0,
                    max_sec,
                    SERVER_VISUAL_STEP_SEC,
                    ep.duration_sec,
                ) {
                    if let Some(span) =
                        match_episodes_against_template(&[full_fp], tmpl).remove(&ep.id)
                    {
                        return Some((ep.id.clone(), span));
                    }
                }
            }

            None
        },
    );
    for (ep_id, span) in rem_matches.into_iter().flatten() {
        matched.insert(ep_id, span);
    }
}

pub(super) fn detect_season_intros_visual<P>(
    season_eps: &[&ServerEpisodeInput],
    ep_by_id: &HashMap<&str, &ServerEpisodeInput>,
    max_workers: usize,
    on_progress: &mut P,
    intros: &mut HashMap<String, IntroSpan>,
    sub_cache: &mut HashMap<String, Option<Vec<SubtitleCue>>>,
) -> (HashMap<String, IntroSpan>, Option<IntroTemplate>)
where
    P: FnMut(ServerScanProgress),
{
    let (template, ref_fps, tried_indices) = discover_template_with_retry(
        season_eps,
        MAX_REF_SAMPLE_COUNT,
        MAX_REF_SAMPLE_COUNT,
        |batch| {
            parallel_map_with_progress(batch, max_workers, "visual_refs", on_progress, |ep| {
                let max_sec = intro_scan_max_sec(ep.duration_sec);
                extract_visual_fingerprint(
                    &ep.path,
                    &ep.id,
                    0.0,
                    max_sec,
                    SERVER_VISUAL_STEP_SEC,
                    ep.duration_sec,
                )
            })
            .into_iter()
            .flatten()
            .collect()
        },
        discover_intro_template_default,
    );

    let Some(tmpl) = template else {
        return (HashMap::new(), None);
    };

    let mut matched = match_episodes_against_template(&ref_fps, &tmpl);
    if matched.is_empty() {
        return (HashMap::new(), None);
    }

    let mut ref_starts: Vec<f64> = matched.values().map(|s| s.start_sec).collect();
    ref_starts.sort_by(f64::total_cmp);
    let median_start = ref_starts[ref_starts.len() / 2];

    let remaining_eps: Vec<&ServerEpisodeInput> = season_eps
        .iter()
        .enumerate()
        .filter(|(idx, ep)| !tried_indices.contains(idx) && !intros.contains_key(&ep.id))
        .map(|(_, &ep)| ep)
        .collect();

    if !remaining_eps.is_empty() {
        match_remaining_visual_windowed(
            &remaining_eps,
            &tmpl,
            median_start,
            max_workers,
            on_progress,
            &mut matched,
        );
    }

    let inserted = refine_and_insert_matches(matched, ep_by_id, None, sub_cache, intros);
    (inserted, Some(tmpl))
}
