//! Pure-Rust per-season intro & outro detection orchestrator operating on pre-extracted
//! client/WASM episode features (chapters, audio/visual fingerprints, RMS envelopes, VTTs).

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use super::matching::{
    discover_intro_template_default, discover_outro_template, match_episodes_against_template,
    match_outros_against_template,
};
use super::refine_core::{
    guard_span_with_subtitles, parse_vtt_cues, snap_span_to_silence, SubtitleCue,
};
use super::{round2, EpisodeFingerprint, IntroSpan, IntroTemplate};

/// Pre-extracted episode features supplied to [`detect_season_intros_and_outros`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmEpisodeFeatures {
    pub episode_id: String,
    #[serde(default)]
    pub season: Option<i64>,
    #[serde(default)]
    pub duration_sec: f64,
    #[serde(default)]
    pub chapter_intro: Option<IntroSpan>,
    #[serde(default)]
    pub chapter_outro: Option<IntroSpan>,
    #[serde(default)]
    pub audio_fp: Option<EpisodeFingerprint>,
    #[serde(default)]
    pub rms_envelope: Option<Vec<f64>>,
    #[serde(default)]
    pub rms_step_sec: Option<f64>,
    #[serde(default)]
    pub visual_fp: Option<EpisodeFingerprint>,
    #[serde(default)]
    pub tail_audio_fp: Option<EpisodeFingerprint>,
    #[serde(default)]
    pub tail_visual_fp: Option<EpisodeFingerprint>,
    #[serde(default)]
    pub subtitle_vtts: Vec<String>,
}

/// Detected intro & outro spans for a single episode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmEpisodeSpanResult {
    pub episode_id: String,
    pub intro: Option<IntroSpan>,
    pub outro: Option<IntroSpan>,
}

fn collect_subtitle_cues(ep: &WasmEpisodeFeatures) -> Vec<SubtitleCue> {
    let mut cues = Vec::new();
    for vtt in &ep.subtitle_vtts {
        cues.extend(parse_vtt_cues(vtt));
    }
    cues
}

fn refine_span(
    span: IntroSpan,
    ep: &WasmEpisodeFeatures,
    use_rms: bool,
    cues: &[SubtitleCue],
) -> IntroSpan {
    let working = if use_rms {
        if let (Some(rms_env), Some(rms_step)) = (ep.rms_envelope.as_deref(), ep.rms_step_sec) {
            let rms_off = ep.audio_fp.as_ref().map_or(0.0, |fp| fp.offset_sec);
            let shifted = if rms_off > 0.0 {
                IntroSpan {
                    start_sec: (span.start_sec - rms_off).max(0.0),
                    end_sec: (span.end_sec - rms_off).max(0.0),
                    confidence: span.confidence,
                    source: span.source.clone(),
                }
            } else {
                span
            };
            let mut snapped = snap_span_to_silence(&shifted, rms_env, rms_step);
            if rms_off > 0.0 {
                snapped.start_sec = round2(snapped.start_sec + rms_off);
                snapped.end_sec = round2(snapped.end_sec + rms_off);
            }
            snapped
        } else {
            span
        }
    } else {
        span
    };

    if cues.is_empty() {
        working
    } else {
        guard_span_with_subtitles(&working, cues)
    }
}

/// Run per-season chapter → audio 5s-block discovery/template extrapolation → visual fallback
/// → silence snapping → VTT subtitle cue protection, plus cross-season template matching for
/// remaining unmatched episodes and optional outro detection from tail fingerprints.
pub fn detect_season_intros_and_outros(
    episodes: &[WasmEpisodeFeatures],
) -> Vec<WasmEpisodeSpanResult> {
    if episodes.is_empty() {
        return Vec::new();
    }

    let mut intros: HashMap<String, IntroSpan> = HashMap::new();
    let mut outros: HashMap<String, IntroSpan> = HashMap::new();
    let ep_by_id: HashMap<&str, &WasmEpisodeFeatures> = episodes
        .iter()
        .map(|ep| (ep.episode_id.as_str(), ep))
        .collect();
    let sub_cues_by_id: HashMap<&str, Vec<SubtitleCue>> = episodes
        .iter()
        .map(|ep| (ep.episode_id.as_str(), collect_subtitle_cues(ep)))
        .collect();

    // Stage 1: Chapters
    for ep in episodes {
        if let Some(span) = ep.chapter_intro.clone() {
            intros.insert(ep.episode_id.clone(), span);
        }
        if let Some(span) = ep.chapter_outro.clone() {
            outros.insert(ep.episode_id.clone(), span);
        }
    }

    // Group episodes by season (merge lone unmatched 1-episode seasons into `None` pool if >=2)
    let mut buckets: BTreeMap<Option<i64>, Vec<&WasmEpisodeFeatures>> = BTreeMap::new();
    for ep in episodes {
        buckets.entry(ep.season).or_default().push(ep);
    }
    let single_unmatched: Vec<Option<i64>> = buckets
        .iter()
        .filter_map(|(&season, eps)| {
            if season.is_some() && eps.len() == 1 && !intros.contains_key(&eps[0].episode_id) {
                Some(season)
            } else {
                None
            }
        })
        .collect();
    let none_len = buckets.get(&None).map_or(0, Vec::len);
    if none_len + single_unmatched.len() >= 2 {
        for key in single_unmatched {
            if let Some(mut eps) = buckets.remove(&key) {
                buckets.entry(None).or_default().append(&mut eps);
            }
        }
    }

    let mut discovered_audio_templates: Vec<(Option<i64>, IntroTemplate)> = Vec::new();
    let mut discovered_visual_templates: Vec<(Option<i64>, IntroTemplate)> = Vec::new();
    let mut ep_bucket: HashMap<&str, Option<i64>> = HashMap::new();
    for (&b_key, season_eps) in &buckets {
        for ep in season_eps {
            ep_bucket.insert(ep.episode_id.as_str(), b_key);
        }
    }

    // Stage 2 & 3: Per-season audio → visual fallback → outros
    for (&b_key, season_eps) in &buckets {
        if season_eps.len() < 2 {
            continue;
        }

        let chapter_intros_in_season = season_eps
            .iter()
            .filter(|ep| intros.contains_key(&ep.episode_id))
            .count();

        if chapter_intros_in_season < season_eps.len() {
            // Audio discovery & matching
            let audio_fps: Vec<EpisodeFingerprint> = season_eps
                .iter()
                .filter_map(|ep| ep.audio_fp.clone())
                .collect();
            if audio_fps.len() >= 2 {
                if let Some(tmpl) = discover_intro_template_default(&audio_fps) {
                    let matched = match_episodes_against_template(&audio_fps, &tmpl);
                    for (ep_id, span) in matched {
                        if intros.contains_key(&ep_id) {
                            continue;
                        }
                        if let Some(&ep) = ep_by_id.get(ep_id.as_str()) {
                            let cues = sub_cues_by_id
                                .get(ep_id.as_str())
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            intros.insert(ep_id, refine_span(span, ep, true, cues));
                        }
                    }
                    discovered_audio_templates.push((b_key, tmpl));
                }
            }

            // Visual fallback when fewer than half matched
            let matched_in_season = season_eps
                .iter()
                .filter(|ep| intros.contains_key(&ep.episode_id))
                .count();
            if matched_in_season < (season_eps.len() / 2).max(1) {
                let visual_fps: Vec<EpisodeFingerprint> = season_eps
                    .iter()
                    .filter_map(|ep| ep.visual_fp.clone())
                    .collect();
                if visual_fps.len() >= 2 {
                    if let Some(tmpl) = discover_intro_template_default(&visual_fps) {
                        let matched = match_episodes_against_template(&visual_fps, &tmpl);
                        for (ep_id, span) in matched {
                            if intros.contains_key(&ep_id) {
                                continue;
                            }
                            if let Some(&ep) = ep_by_id.get(ep_id.as_str()) {
                                let cues = sub_cues_by_id
                                    .get(ep_id.as_str())
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                intros.insert(ep_id, refine_span(span, ep, false, cues));
                            }
                        }
                        discovered_visual_templates.push((b_key, tmpl));
                    }
                }
            }
        }

        // Outro detection from tail audio (preferred) or tail visual fingerprints
        let missing_outro = season_eps
            .iter()
            .any(|ep| !outros.contains_key(&ep.episode_id));
        if missing_outro {
            let mut found_outro_audio = false;
            let tail_audio_fps: Vec<EpisodeFingerprint> = season_eps
                .iter()
                .filter_map(|ep| ep.tail_audio_fp.clone())
                .collect();
            if tail_audio_fps.len() >= 2 {
                if let Some(tmpl) = discover_outro_template(&tail_audio_fps) {
                    for (ep_id, span) in match_outros_against_template(&tail_audio_fps, &tmpl) {
                        if outros.contains_key(&ep_id) {
                            continue;
                        }
                        if let Some(&ep) = ep_by_id.get(ep_id.as_str()) {
                            let cues = sub_cues_by_id
                                .get(ep_id.as_str())
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            outros.insert(ep_id, refine_span(span, ep, false, cues));
                            found_outro_audio = true;
                        }
                    }
                }
            }
            if !found_outro_audio {
                let tail_visual_fps: Vec<EpisodeFingerprint> = season_eps
                    .iter()
                    .filter_map(|ep| ep.tail_visual_fp.clone())
                    .collect();
                if tail_visual_fps.len() >= 2 {
                    if let Some(tmpl) = discover_outro_template(&tail_visual_fps) {
                        for (ep_id, span) in match_outros_against_template(&tail_visual_fps, &tmpl)
                        {
                            if outros.contains_key(&ep_id) {
                                continue;
                            }
                            if let Some(&ep) = ep_by_id.get(ep_id.as_str()) {
                                let cues = sub_cues_by_id
                                    .get(ep_id.as_str())
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                outros.insert(ep_id, refine_span(span, ep, false, cues));
                            }
                        }
                    }
                }
            }
        }
    }

    // Cross-season template extrapolation for remaining unmatched episodes
    if !discovered_audio_templates.is_empty() {
        let mut best_matches: HashMap<String, IntroSpan> = HashMap::new();
        for (b_key, tmpl) in &discovered_audio_templates {
            let candidates: Vec<EpisodeFingerprint> = episodes
                .iter()
                .filter(|ep| {
                    !intros.contains_key(&ep.episode_id)
                        && ep_bucket.get(ep.episode_id.as_str()).copied() != Some(*b_key)
                })
                .filter_map(|ep| ep.audio_fp.clone())
                .collect();
            if candidates.is_empty() {
                continue;
            }
            for (ep_id, span) in match_episodes_against_template(&candidates, tmpl) {
                match best_matches.get(&ep_id) {
                    Some(prev) if prev.confidence >= span.confidence => {}
                    _ => {
                        best_matches.insert(ep_id, span);
                    }
                }
            }
        }
        for (ep_id, span) in best_matches {
            if let Some(&ep) = ep_by_id.get(ep_id.as_str()) {
                let cues = sub_cues_by_id
                    .get(ep_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                intros.insert(ep_id, refine_span(span, ep, true, cues));
            }
        }
    }

    if !discovered_visual_templates.is_empty() {
        let mut best_matches: HashMap<String, IntroSpan> = HashMap::new();
        for (b_key, tmpl) in &discovered_visual_templates {
            let candidates: Vec<EpisodeFingerprint> = episodes
                .iter()
                .filter(|ep| {
                    !intros.contains_key(&ep.episode_id)
                        && ep_bucket.get(ep.episode_id.as_str()).copied() != Some(*b_key)
                })
                .filter_map(|ep| ep.visual_fp.clone())
                .collect();
            if candidates.is_empty() {
                continue;
            }
            for (ep_id, span) in match_episodes_against_template(&candidates, tmpl) {
                match best_matches.get(&ep_id) {
                    Some(prev) if prev.confidence >= span.confidence => {}
                    _ => {
                        best_matches.insert(ep_id, span);
                    }
                }
            }
        }
        for (ep_id, span) in best_matches {
            if let Some(&ep) = ep_by_id.get(ep_id.as_str()) {
                let cues = sub_cues_by_id
                    .get(ep_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                intros.insert(ep_id, refine_span(span, ep, false, cues));
            }
        }
    }

    episodes
        .iter()
        .map(|ep| WasmEpisodeSpanResult {
            episode_id: ep.episode_id.clone(),
            intro: intros.remove(&ep.episode_id),
            outro: outros.remove(&ep.episode_id),
        })
        .collect()
}
