//! Shared constants, parallel workers, sampling/retry helpers, and refinement utilities
//! for the server-side intro and outro detection pipeline.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use notflix_core::intro_detector::{
    guard_span_with_subtitles, match_episodes_against_template, round2, snap_span_to_silence,
    EpisodeFingerprint, IntroSpan, IntroTemplate, SubtitleCue, DEFAULT_AUDIO_SCAN_SEC,
    DEFAULT_AUDIO_STEP_SEC,
};

use super::{ServerEpisodeInput, ServerScanProgress};
use crate::intro_detector::audio::extract_audio_analysis;
use crate::intro_detector::refine::load_episode_subtitle_cues;

pub(super) const SHORT_EPISODE_CAP_MIN_DUR_SEC: f64 = 120.0;
pub(super) const SHORT_EPISODE_SCAN_FRACTION: f64 = 0.55;
pub(super) const OUTRO_TAIL_SCAN_SEC: f64 = 180.0;
pub(super) const OUTRO_TAIL_STEP_SEC: f64 = 0.5;
pub(super) const SERVER_VISUAL_STEP_SEC: f64 = 1.0;
pub(super) const VISUAL_TAIL_SCAN_SEC: f64 = 120.0;
pub(super) const VISUAL_TAIL_STEP_SEC: f64 = 1.5;
pub(super) const MAX_REF_SAMPLE_COUNT: usize = 5;
pub(super) const MAX_REF_RETRY_COUNT: usize = 3;
pub(super) const REF_SAMPLING_THRESHOLD: usize = 6;
pub(super) const AUDIO_WINDOW_PAD_SEC: f64 = 75.0;
pub(super) const VISUAL_WINDOW_PAD_SEC: f64 = 60.0;

pub(super) type RmsEnvelopeMap = HashMap<String, (Vec<f64>, f64, f64)>;

pub(super) fn intro_scan_max_sec(duration_sec: f64) -> f64 {
    if duration_sec.is_finite() && duration_sec > SHORT_EPISODE_CAP_MIN_DUR_SEC {
        (duration_sec * SHORT_EPISODE_SCAN_FRACTION).min(DEFAULT_AUDIO_SCAN_SEC)
    } else {
        DEFAULT_AUDIO_SCAN_SEC
    }
}

pub(super) fn is_tail_eligible(ep: &ServerEpisodeInput, tail_scan_sec: f64) -> bool {
    ep.path.exists()
        && ep.duration_sec.is_finite()
        && ep.duration_sec >= 0.0
        && (ep.duration_sec == 0.0 || ep.duration_sec >= tail_scan_sec)
}

pub(super) fn effective_tail_duration(ep: &ServerEpisodeInput, tail_scan_sec: f64) -> Option<f64> {
    if !ep.path.exists() || !ep.duration_sec.is_finite() {
        return None;
    }
    let dur = if ep.duration_sec > 0.0 {
        ep.duration_sec
    } else {
        crate::media::probe_media_duration_sec(&ep.path)?
    };
    if dur.is_finite() && dur >= tail_scan_sec {
        Some(dur)
    } else {
        None
    }
}

pub(super) fn evenly_spaced_indices(total: usize, count: usize) -> Vec<usize> {
    if total == 0 || count == 0 {
        return Vec::new();
    }
    if count >= total {
        return (0..total).collect();
    }
    if count == 1 {
        return vec![0];
    }
    let mut indices = Vec::with_capacity(count);
    for k in 0..count {
        let idx = (k * (total - 1)) / (count - 1);
        if indices.last().copied() != Some(idx) {
            indices.push(idx);
        }
    }
    indices
}

pub(super) fn pick_unvisited_evenly(
    total: usize,
    visited: &HashSet<usize>,
    max_count: usize,
) -> Vec<usize> {
    let remaining: Vec<usize> = (0..total).filter(|i| !visited.contains(i)).collect();
    evenly_spaced_indices(remaining.len(), max_count)
        .into_iter()
        .map(|pos| remaining[pos])
        .collect()
}

pub(super) fn parallel_map_with_progress<T, R, F, P>(
    items: &[T],
    max_workers: usize,
    phase: &str,
    on_progress: &mut P,
    work: F,
) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
    P: FnMut(ServerScanProgress),
{
    let total = items.len();
    on_progress(ServerScanProgress {
        phase: phase.to_string(),
        completed: 0,
        total,
    });
    if total == 0 {
        return Vec::new();
    }

    let workers = max_workers.max(1).min(total);
    if workers <= 1 {
        let mut out = Vec::with_capacity(total);
        for (idx, item) in items.iter().enumerate() {
            out.push(work(item));
            on_progress(ServerScanProgress {
                phase: phase.to_string(),
                completed: idx + 1,
                total,
            });
        }
        return out;
    }

    let next_idx = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<(usize, R)>();
    let mut slots: Vec<Option<R>> = (0..total).map(|_| None).collect();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let next_idx = &next_idx;
            let work = &work;
            scope.spawn(move || loop {
                let i = next_idx.fetch_add(1, Ordering::Relaxed);
                if i >= total {
                    break;
                }
                if tx.send((i, work(&items[i]))).is_err() {
                    break;
                }
            });
        }
        drop(tx);

        for (idx, (slot_idx, val)) in rx.into_iter().enumerate() {
            slots[slot_idx] = Some(val);
            on_progress(ServerScanProgress {
                phase: phase.to_string(),
                completed: idx + 1,
                total,
            });
        }
    });

    slots.into_iter().flatten().collect()
}

pub(super) fn group_episodes_by_season<'a>(
    episodes: &'a [ServerEpisodeInput],
    chapter_intros: &HashMap<String, IntroSpan>,
) -> BTreeMap<Option<i64>, Vec<&'a ServerEpisodeInput>> {
    let mut buckets: BTreeMap<Option<i64>, Vec<&'a ServerEpisodeInput>> = BTreeMap::new();
    for ep in episodes {
        buckets.entry(ep.season).or_default().push(ep);
    }

    // Merge any 1-episode season bucket whose episode wasn't chapter-matched into a fallback
    // `None` pool if that yields >= 2 episodes.
    let single_unmatched: Vec<Option<i64>> = buckets
        .iter()
        .filter_map(|(&season, eps)| {
            if season.is_some() && eps.len() == 1 && !chapter_intros.contains_key(&eps[0].id) {
                Some(season)
            } else {
                None
            }
        })
        .collect();
    let none_len = buckets.get(&None).map_or(0, |v| v.len());
    if none_len + single_unmatched.len() >= 2 {
        for key in single_unmatched {
            if let Some(mut eps) = buckets.remove(&key) {
                buckets.entry(None).or_default().append(&mut eps);
            }
        }
    }

    buckets
}

pub(super) fn refine_and_insert_matches(
    matches: HashMap<String, IntroSpan>,
    ep_by_id: &HashMap<&str, &ServerEpisodeInput>,
    rms_by_id: Option<&RmsEnvelopeMap>,
    sub_cache: &mut HashMap<String, Option<Vec<SubtitleCue>>>,
    dest: &mut HashMap<String, IntroSpan>,
) -> HashMap<String, IntroSpan> {
    let mut inserted = HashMap::new();
    for (ep_id, span) in matches {
        if dest.contains_key(&ep_id) {
            continue;
        }
        let working = match rms_by_id.and_then(|m| m.get(&ep_id)) {
            Some((rms_env, rms_step, rms_offset)) => {
                let shifted = if *rms_offset > 0.0 {
                    IntroSpan {
                        start_sec: (span.start_sec - *rms_offset).max(0.0),
                        end_sec: (span.end_sec - *rms_offset).max(0.0),
                        confidence: span.confidence,
                        source: span.source.clone(),
                    }
                } else {
                    span
                };
                let mut snapped = snap_span_to_silence(&shifted, rms_env, *rms_step);
                if *rms_offset > 0.0 {
                    snapped.start_sec = round2(snapped.start_sec + *rms_offset);
                    snapped.end_sec = round2(snapped.end_sec + *rms_offset);
                }
                snapped
            }
            None => span,
        };
        let refined = ep_by_id.get(ep_id.as_str()).map_or_else(
            || working.clone(),
            |ep| {
                let cues_opt = sub_cache
                    .entry(ep.id.clone())
                    .or_insert_with(|| load_episode_subtitle_cues(&ep.path));
                match cues_opt {
                    Some(cues) => guard_span_with_subtitles(&working, cues),
                    None => working.clone(),
                }
            },
        );
        dest.insert(ep_id.clone(), refined.clone());
        inserted.insert(ep_id, refined);
    }
    inserted
}

pub(super) fn extract_audio_batch<P>(
    eps: &[&ServerEpisodeInput],
    max_workers: usize,
    phase: &str,
    on_progress: &mut P,
    rms_by_id: &mut RmsEnvelopeMap,
    out_fps: &mut Vec<EpisodeFingerprint>,
) where
    P: FnMut(ServerScanProgress),
{
    let results = parallel_map_with_progress(eps, max_workers, phase, on_progress, |ep| {
        let max_sec = intro_scan_max_sec(ep.duration_sec);
        extract_audio_analysis(&ep.path, &ep.id, max_sec, DEFAULT_AUDIO_STEP_SEC)
    });
    for analysis in results.into_iter().flatten() {
        let rms_off = analysis.fingerprint.offset_sec;
        rms_by_id.insert(
            analysis.fingerprint.episode_id.clone(),
            (analysis.rms_envelope, analysis.rms_step_sec, rms_off),
        );
        out_fps.push(analysis.fingerprint);
    }
}

/// Sample evenly spaced reference episodes, discover a template, and retry once with
/// additional unvisited episodes when the initial sample yields no template.
pub(super) fn discover_template_with_retry<E, D>(
    items: &[&ServerEpisodeInput],
    initial_sample_threshold: usize,
    retry_threshold: usize,
    mut extract_batch: E,
    discover: D,
) -> (
    Option<IntroTemplate>,
    Vec<EpisodeFingerprint>,
    HashSet<usize>,
)
where
    E: FnMut(&[&ServerEpisodeInput]) -> Vec<EpisodeFingerprint>,
    D: Fn(&[EpisodeFingerprint]) -> Option<IntroTemplate>,
{
    let ref_indices = if items.len() > initial_sample_threshold {
        evenly_spaced_indices(items.len(), MAX_REF_SAMPLE_COUNT)
    } else {
        (0..items.len()).collect()
    };

    let mut tried_indices: HashSet<usize> = ref_indices.iter().copied().collect();
    let initial_refs: Vec<&ServerEpisodeInput> =
        ref_indices.iter().map(|&idx| items[idx]).collect();
    let mut ref_fps = extract_batch(&initial_refs);

    let mut template = discover(&ref_fps);

    if template.is_none() && items.len() > retry_threshold {
        let retry_indices = pick_unvisited_evenly(items.len(), &tried_indices, MAX_REF_RETRY_COUNT);
        if !retry_indices.is_empty() {
            for &idx in &retry_indices {
                tried_indices.insert(idx);
            }
            let retry_refs: Vec<&ServerEpisodeInput> =
                retry_indices.iter().map(|&idx| items[idx]).collect();
            ref_fps.extend(extract_batch(&retry_refs));
            template = discover(&ref_fps);
        }
    }

    (template, ref_fps, tried_indices)
}

/// Match episodes that were not matched within their own season against templates discovered
/// in other season buckets, refining and persisting any newly discovered spans.
#[allow(clippy::too_many_arguments)]
pub(super) fn match_cross_season_templates<P, E, B>(
    episodes: &[ServerEpisodeInput],
    ep_bucket: &HashMap<&str, Option<i64>>,
    all_ep_by_id: &HashMap<&str, &ServerEpisodeInput>,
    templates: &[(Option<i64>, IntroTemplate)],
    intros: &mut HashMap<String, IntroSpan>,
    sub_cache: &mut HashMap<String, Option<Vec<SubtitleCue>>>,
    max_workers: usize,
    on_progress: &mut P,
    extract_unmatched: E,
    on_batch: &mut B,
) -> bool
where
    P: FnMut(ServerScanProgress),
    E: FnOnce(
        &[&ServerEpisodeInput],
        usize,
        &mut P,
    ) -> (Vec<EpisodeFingerprint>, Option<RmsEnvelopeMap>),
    B: FnMut(&HashMap<String, IntroSpan>, &HashMap<String, IntroSpan>),
{
    if templates.is_empty() {
        return false;
    }

    let unmatched: Vec<&ServerEpisodeInput> = episodes
        .iter()
        .filter(|ep| {
            !intros.contains_key(&ep.id)
                && templates
                    .iter()
                    .any(|(b_key, _)| ep_bucket.get(ep.id.as_str()).copied() != Some(*b_key))
        })
        .collect();
    if unmatched.is_empty() {
        return false;
    }

    let (cross_fps, cross_rms) = extract_unmatched(&unmatched, max_workers, on_progress);
    let mut best_matches: HashMap<String, IntroSpan> = HashMap::new();
    for (b_key, tmpl) in templates {
        let candidates: Vec<EpisodeFingerprint> = cross_fps
            .iter()
            .filter(|fp| ep_bucket.get(fp.episode_id.as_str()).copied() != Some(*b_key))
            .cloned()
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

    let cross_added = refine_and_insert_matches(
        best_matches,
        all_ep_by_id,
        cross_rms.as_ref(),
        sub_cache,
        intros,
    );
    if cross_added.is_empty() {
        return false;
    }
    on_batch(&cross_added, &HashMap::new());
    true
}
