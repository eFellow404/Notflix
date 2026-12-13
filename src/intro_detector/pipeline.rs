//! Server-side per-season intro & outro detection orchestration pipeline.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use crate::chapters::{detect_intro_from_chapters, detect_outro_from_chapters, extract_chapters};
use crate::ffmpeg_bin::resolve_ffmpeg;

use super::audio::{
    extract_audio_analysis, extract_audio_analysis_window, extract_tail_audio_fingerprint,
    DEFAULT_AUDIO_SCAN_SEC, DEFAULT_AUDIO_STEP_SEC,
};
use super::matching::{
    discover_intro_template_default, discover_outro_template, find_shared_outros,
    match_episodes_against_template, match_outros_against_template,
};
use super::refine::{
    guard_span_with_subtitles, load_episode_subtitle_cues, snap_span_to_silence, SubtitleCue,
};
use super::visual::{extract_tail_visual_fingerprint, extract_visual_fingerprint};
use super::{round2, EpisodeFingerprint, IntroSpan, IntroTemplate};

const SHORT_EPISODE_CAP_MIN_DUR_SEC: f64 = 120.0;
const SHORT_EPISODE_SCAN_FRACTION: f64 = 0.55;
const OUTRO_TAIL_SCAN_SEC: f64 = 180.0;
const OUTRO_TAIL_STEP_SEC: f64 = 0.5;
const SERVER_VISUAL_STEP_SEC: f64 = 1.0;
const VISUAL_TAIL_SCAN_SEC: f64 = 120.0;
const VISUAL_TAIL_STEP_SEC: f64 = 1.5;
const MAX_REF_SAMPLE_COUNT: usize = 5;
const MAX_REF_RETRY_COUNT: usize = 3;
const REF_SAMPLING_THRESHOLD: usize = 6;
const AUDIO_WINDOW_PAD_SEC: f64 = 75.0;
const VISUAL_WINDOW_PAD_SEC: f64 = 60.0;

/// Episode metadata input for [`detect_show_server`].
#[derive(Debug, Clone)]
pub struct ServerEpisodeInput {
    pub id: String,
    pub path: PathBuf,
    pub duration_sec: f64,
    pub season: Option<i64>,
}

/// Progress notification emitted by [`detect_show_server`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerScanProgress {
    pub phase: String,
    pub completed: usize,
    pub total: usize,
}

/// Combined intro & outro detection results returned by [`detect_show_server`].
#[derive(Debug, Clone)]
pub struct ServerDetectionReport {
    pub intros: HashMap<String, IntroSpan>,
    pub outros: HashMap<String, IntroSpan>,
    pub method: String,
}

/// Chapter-only intro & outro detection results returned by [`detect_chapters_server`].
#[derive(Debug, Clone, Default)]
pub struct ChapterScanResult {
    pub intros: HashMap<String, IntroSpan>,
    pub outros: HashMap<String, IntroSpan>,
}

fn intro_scan_max_sec(duration_sec: f64) -> f64 {
    if duration_sec.is_finite() && duration_sec > SHORT_EPISODE_CAP_MIN_DUR_SEC {
        (duration_sec * SHORT_EPISODE_SCAN_FRACTION).min(DEFAULT_AUDIO_SCAN_SEC)
    } else {
        DEFAULT_AUDIO_SCAN_SEC
    }
}

fn is_tail_eligible(ep: &ServerEpisodeInput, tail_scan_sec: f64) -> bool {
    ep.path.exists()
        && ep.duration_sec.is_finite()
        && ep.duration_sec >= 0.0
        && (ep.duration_sec == 0.0 || ep.duration_sec >= tail_scan_sec)
}

fn effective_tail_duration(ep: &ServerEpisodeInput, tail_scan_sec: f64) -> Option<f64> {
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

fn evenly_spaced_indices(total: usize, count: usize) -> Vec<usize> {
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

fn pick_unvisited_evenly(total: usize, visited: &HashSet<usize>, max_count: usize) -> Vec<usize> {
    let remaining: Vec<usize> = (0..total).filter(|i| !visited.contains(i)).collect();
    evenly_spaced_indices(remaining.len(), max_count)
        .into_iter()
        .map(|pos| remaining[pos])
        .collect()
}

fn parallel_map_with_progress<T, R, F, P>(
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

fn group_episodes_by_season<'a>(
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

type RmsEnvelopeMap = HashMap<String, (Vec<f64>, f64, f64)>;

fn refine_and_insert_matches(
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

fn extract_audio_batch<P>(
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

fn detect_season_intros_audio<P>(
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
    let ref_indices = if season_eps.len() > REF_SAMPLING_THRESHOLD {
        evenly_spaced_indices(season_eps.len(), MAX_REF_SAMPLE_COUNT)
    } else {
        (0..season_eps.len()).collect()
    };

    let mut tried_indices: HashSet<usize> = ref_indices.iter().copied().collect();
    let mut rms_by_id: HashMap<String, (Vec<f64>, f64, f64)> = HashMap::new();
    let mut ref_fps: Vec<EpisodeFingerprint> = Vec::with_capacity(ref_indices.len());

    let initial_refs: Vec<&ServerEpisodeInput> =
        ref_indices.iter().map(|&idx| season_eps[idx]).collect();
    extract_audio_batch(
        &initial_refs,
        max_workers,
        "audio_refs",
        on_progress,
        &mut rms_by_id,
        &mut ref_fps,
    );

    let mut template = discover_intro_template_default(&ref_fps);

    if template.is_none() && season_eps.len() > REF_SAMPLING_THRESHOLD {
        let retry_indices =
            pick_unvisited_evenly(season_eps.len(), &tried_indices, MAX_REF_RETRY_COUNT);
        if !retry_indices.is_empty() {
            for &idx in &retry_indices {
                tried_indices.insert(idx);
            }
            let retry_refs: Vec<&ServerEpisodeInput> =
                retry_indices.iter().map(|&idx| season_eps[idx]).collect();
            extract_audio_batch(
                &retry_refs,
                max_workers,
                "audio_refs",
                on_progress,
                &mut rms_by_id,
                &mut ref_fps,
            );
            template = discover_intro_template_default(&ref_fps);
        }
    }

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
            let tmpl_dur = (tmpl.vectors.len() as f64) * tmpl.step_sec;

            let rem_results = parallel_map_with_progress(
                &remaining_eps,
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
                                match_episodes_against_template(&[win_analysis.fingerprint], &tmpl)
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
                    let span = match_episodes_against_template(&[full_analysis.fingerprint], &tmpl)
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
    }

    let inserted =
        refine_and_insert_matches(matched, ep_by_id, Some(&rms_by_id), sub_cache, intros);
    (inserted, Some(tmpl))
}

fn detect_season_intros_visual<P>(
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
    let ref_indices = evenly_spaced_indices(season_eps.len(), MAX_REF_SAMPLE_COUNT);
    let mut tried_indices: HashSet<usize> = ref_indices.iter().copied().collect();
    let ref_eps: Vec<&ServerEpisodeInput> =
        ref_indices.iter().map(|&idx| season_eps[idx]).collect();

    let mut ref_fps: Vec<EpisodeFingerprint> =
        parallel_map_with_progress(&ref_eps, max_workers, "visual_refs", on_progress, |ep| {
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
        .collect();

    let mut template = discover_intro_template_default(&ref_fps);

    if template.is_none() && season_eps.len() > MAX_REF_SAMPLE_COUNT {
        let retry_indices =
            pick_unvisited_evenly(season_eps.len(), &tried_indices, MAX_REF_RETRY_COUNT);
        if !retry_indices.is_empty() {
            for &idx in &retry_indices {
                tried_indices.insert(idx);
            }
            let retry_eps: Vec<&ServerEpisodeInput> =
                retry_indices.iter().map(|&idx| season_eps[idx]).collect();
            let retry_fps = parallel_map_with_progress(
                &retry_eps,
                max_workers,
                "visual_refs",
                on_progress,
                |ep| {
                    let max_sec = intro_scan_max_sec(ep.duration_sec);
                    extract_visual_fingerprint(
                        &ep.path,
                        &ep.id,
                        0.0,
                        max_sec,
                        SERVER_VISUAL_STEP_SEC,
                        ep.duration_sec,
                    )
                },
            );
            ref_fps.extend(retry_fps.into_iter().flatten());
            template = discover_intro_template_default(&ref_fps);
        }
    }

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
    let tmpl_dur = (tmpl.vectors.len() as f64) * tmpl.step_sec;

    let remaining_eps: Vec<&ServerEpisodeInput> = season_eps
        .iter()
        .enumerate()
        .filter(|(idx, ep)| !tried_indices.contains(idx) && !intros.contains_key(&ep.id))
        .map(|(_, &ep)| ep)
        .collect();

    if !remaining_eps.is_empty() {
        let rem_matches = parallel_map_with_progress(
            &remaining_eps,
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
                    if let Some(span) =
                        match_episodes_against_template(&[win_fp], &tmpl).remove(&ep.id)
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
                            match_episodes_against_template(&[full_fp], &tmpl).remove(&ep.id)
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

    let inserted = refine_and_insert_matches(matched, ep_by_id, None, sub_cache, intros);
    (inserted, Some(tmpl))
}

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
        let ref_indices = evenly_spaced_indices(eligible.len(), MAX_REF_SAMPLE_COUNT);
        let mut tried_indices: HashSet<usize> = ref_indices.iter().copied().collect();
        let ref_eps: Vec<&ServerEpisodeInput> =
            ref_indices.iter().map(|&idx| eligible[idx]).collect();

        let mut all_fps: Vec<EpisodeFingerprint> =
            parallel_map_with_progress(&ref_eps, max_workers, phase, on_progress, |ep| {
                extract_fn(ep)
            })
            .into_iter()
            .flatten()
            .collect();

        let mut template = if all_fps.len() >= 2 {
            discover_outro_template(&all_fps)
        } else {
            None
        };

        if template.is_none() && eligible.len() > MAX_REF_SAMPLE_COUNT {
            let retry_indices =
                pick_unvisited_evenly(eligible.len(), &tried_indices, MAX_REF_RETRY_COUNT);
            if !retry_indices.is_empty() {
                for &idx in &retry_indices {
                    tried_indices.insert(idx);
                }
                let retry_eps: Vec<&ServerEpisodeInput> =
                    retry_indices.iter().map(|&idx| eligible[idx]).collect();
                let retry_fps =
                    parallel_map_with_progress(&retry_eps, max_workers, phase, on_progress, |ep| {
                        extract_fn(ep)
                    });
                all_fps.extend(retry_fps.into_iter().flatten());
                if all_fps.len() >= 2 {
                    template = discover_outro_template(&all_fps);
                }
            }
        }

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

fn detect_season_outros<P>(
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

/// Extract container chapter markers (MKV/WebM/MP4) for intro and outro spans without FFmpeg.
pub fn detect_chapters_server(episodes: &[ServerEpisodeInput]) -> ChapterScanResult {
    let mut result = ChapterScanResult::default();
    for ep in episodes {
        if !ep.path.exists() {
            continue;
        }
        let chapters = extract_chapters(&ep.path);
        if let Some(span) = detect_intro_from_chapters(&chapters, ep.duration_sec) {
            result.intros.insert(ep.id.clone(), span);
        }
        if let Some(span) = detect_outro_from_chapters(&chapters, ep.duration_sec) {
            result.outros.insert(ep.id.clone(), span);
        }
    }
    result
}

/// Run the server-side intro (& optionally outro) detection pipeline with incremental
/// per-season batch callbacks so results can be persisted live during multi-season scans.
pub fn detect_show_server_with_callbacks<F, B>(
    episodes: &[ServerEpisodeInput],
    precomputed_chapters: Option<ChapterScanResult>,
    use_ffmpeg: bool,
    detect_outros: bool,
    max_workers: usize,
    mut on_progress: F,
    mut on_batch: B,
) -> ServerDetectionReport
where
    F: FnMut(ServerScanProgress),
    B: FnMut(&HashMap<String, IntroSpan>, &HashMap<String, IntroSpan>),
{
    let ChapterScanResult {
        mut intros,
        mut outros,
    } = if let Some(chapters) = precomputed_chapters {
        chapters
    } else {
        on_progress(ServerScanProgress {
            phase: "chapters".to_string(),
            completed: 0,
            total: episodes.len(),
        });
        let res = detect_chapters_server(episodes);
        on_progress(ServerScanProgress {
            phase: "chapters".to_string(),
            completed: episodes.len(),
            total: episodes.len(),
        });
        res
    };

    if !intros.is_empty() || !outros.is_empty() {
        on_batch(&intros, &outros);
    }

    let buckets = group_episodes_by_season(episodes, &intros);
    let ffmpeg_ready = use_ffmpeg && resolve_ffmpeg().is_some();

    let mut used_audio = false;
    let mut used_visual = false;

    if ffmpeg_ready {
        let mut sub_cache: HashMap<String, Option<Vec<SubtitleCue>>> = HashMap::new();
        let mut discovered_audio_templates: Vec<(Option<i64>, IntroTemplate)> = Vec::new();
        let mut discovered_visual_templates: Vec<(Option<i64>, IntroTemplate)> = Vec::new();
        let mut ep_bucket: HashMap<&str, Option<i64>> = HashMap::new();
        for (&bucket_key, season_eps) in &buckets {
            for ep in season_eps {
                ep_bucket.insert(ep.id.as_str(), bucket_key);
            }
        }

        for (&bucket_key, season_eps) in &buckets {
            if season_eps.len() < 2 {
                continue;
            }
            let ep_by_id: HashMap<&str, &ServerEpisodeInput> =
                season_eps.iter().map(|&ep| (ep.id.as_str(), ep)).collect();

            let mut season_new_intros = HashMap::new();
            let chapter_intros_in_season = season_eps
                .iter()
                .filter(|ep| intros.contains_key(&ep.id))
                .count();
            if chapter_intros_in_season < season_eps.len() {
                let (audio_added, audio_tmpl) = detect_season_intros_audio(
                    season_eps,
                    &ep_by_id,
                    max_workers,
                    &mut on_progress,
                    &mut intros,
                    &mut sub_cache,
                );
                if let Some(tmpl) = audio_tmpl {
                    discovered_audio_templates.push((bucket_key, tmpl));
                }
                if !audio_added.is_empty() {
                    used_audio = true;
                    season_new_intros.extend(audio_added);
                }
                let matched_in_season = season_eps
                    .iter()
                    .filter(|ep| intros.contains_key(&ep.id))
                    .count();
                if matched_in_season < (season_eps.len() / 2).max(1) {
                    let (visual_added, visual_tmpl) = detect_season_intros_visual(
                        season_eps,
                        &ep_by_id,
                        max_workers,
                        &mut on_progress,
                        &mut intros,
                        &mut sub_cache,
                    );
                    if let Some(tmpl) = visual_tmpl {
                        discovered_visual_templates.push((bucket_key, tmpl));
                    }
                    if !visual_added.is_empty() {
                        used_visual = true;
                        season_new_intros.extend(visual_added);
                    }
                }
            }
            if !season_new_intros.is_empty() {
                on_batch(&season_new_intros, &HashMap::new());
            }

            if detect_outros {
                let season_new_outros = detect_season_outros(
                    season_eps,
                    &ep_by_id,
                    max_workers,
                    &mut on_progress,
                    &mut outros,
                    &mut sub_cache,
                );
                if !season_new_outros.is_empty() {
                    on_batch(&HashMap::new(), &season_new_outros);
                }
            }
        }

        // Cross-season template matching for unmatched episodes and lone 1-episode seasons.
        let all_ep_by_id: HashMap<&str, &ServerEpisodeInput> =
            episodes.iter().map(|ep| (ep.id.as_str(), ep)).collect();

        if !discovered_audio_templates.is_empty() {
            let unmatched: Vec<&ServerEpisodeInput> = episodes
                .iter()
                .filter(|ep| {
                    !intros.contains_key(&ep.id)
                        && discovered_audio_templates.iter().any(|(b_key, _)| {
                            ep_bucket.get(ep.id.as_str()).copied() != Some(*b_key)
                        })
                })
                .collect();
            if !unmatched.is_empty() {
                let mut cross_rms: RmsEnvelopeMap = HashMap::new();
                let mut cross_fps: Vec<EpisodeFingerprint> = Vec::with_capacity(unmatched.len());
                extract_audio_batch(
                    &unmatched,
                    max_workers,
                    "audio_match",
                    &mut on_progress,
                    &mut cross_rms,
                    &mut cross_fps,
                );
                let mut best_matches: HashMap<String, IntroSpan> = HashMap::new();
                for (b_key, tmpl) in &discovered_audio_templates {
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
                    &all_ep_by_id,
                    Some(&cross_rms),
                    &mut sub_cache,
                    &mut intros,
                );
                if !cross_added.is_empty() {
                    used_audio = true;
                    on_batch(&cross_added, &HashMap::new());
                }
            }
        }

        if !discovered_visual_templates.is_empty() {
            let still_unmatched: Vec<&ServerEpisodeInput> = episodes
                .iter()
                .filter(|ep| {
                    !intros.contains_key(&ep.id)
                        && discovered_visual_templates.iter().any(|(b_key, _)| {
                            ep_bucket.get(ep.id.as_str()).copied() != Some(*b_key)
                        })
                })
                .collect();
            if !still_unmatched.is_empty() {
                let cross_fps: Vec<EpisodeFingerprint> = parallel_map_with_progress(
                    &still_unmatched,
                    max_workers,
                    "visual_match",
                    &mut on_progress,
                    |ep| {
                        let max_sec = intro_scan_max_sec(ep.duration_sec);
                        extract_visual_fingerprint(
                            &ep.path,
                            &ep.id,
                            0.0,
                            max_sec,
                            SERVER_VISUAL_STEP_SEC,
                            ep.duration_sec,
                        )
                    },
                )
                .into_iter()
                .flatten()
                .collect();
                let mut best_matches: HashMap<String, IntroSpan> = HashMap::new();
                for (b_key, tmpl) in &discovered_visual_templates {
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
                    &all_ep_by_id,
                    None,
                    &mut sub_cache,
                    &mut intros,
                );
                if !cross_added.is_empty() {
                    used_visual = true;
                    on_batch(&cross_added, &HashMap::new());
                }
            }
        }
    }

    let method = if episodes.len() < 2 {
        if intros.is_empty() {
            "insufficient_episodes"
        } else {
            "chapters"
        }
    } else if intros.is_empty() {
        "none"
    } else if used_audio {
        "audio"
    } else if used_visual {
        "visual"
    } else {
        "chapters"
    };

    ServerDetectionReport {
        intros,
        outros,
        method: method.to_string(),
    }
}

/// Run the server-side intro (& optionally outro) detection pipeline using optional
/// precomputed chapter scan results.
pub fn detect_show_server_with_chapters<F>(
    episodes: &[ServerEpisodeInput],
    precomputed_chapters: Option<ChapterScanResult>,
    use_ffmpeg: bool,
    detect_outros: bool,
    max_workers: usize,
    on_progress: F,
) -> ServerDetectionReport
where
    F: FnMut(ServerScanProgress),
{
    detect_show_server_with_callbacks(
        episodes,
        precomputed_chapters,
        use_ffmpeg,
        detect_outros,
        max_workers,
        on_progress,
        |_, _| {},
    )
}

/// Run the full server-side intro & outro detection pipeline with per-season grouping,
/// 8 kHz spectral+chroma audio fingerprinting, FFmpeg visual fallback, and
/// silence/subtitle boundary refinement.
pub fn detect_show_server<F>(
    episodes: &[ServerEpisodeInput],
    use_ffmpeg: bool,
    max_workers: usize,
    on_progress: F,
) -> ServerDetectionReport
where
    F: FnMut(ServerScanProgress),
{
    detect_show_server_with_chapters(episodes, None, use_ffmpeg, true, max_workers, on_progress)
}

fn tuples_to_inputs(episodes: &[(String, PathBuf, f64)]) -> Vec<ServerEpisodeInput> {
    episodes
        .iter()
        .map(|(id, path, dur)| ServerEpisodeInput {
            id: id.clone(),
            path: path.clone(),
            duration_sec: *dur,
            season: None,
        })
        .collect()
}

/// Run server-side intro detection for a show's episodes.
///
/// `episodes` is a slice of `(episode_id, file_path, duration_sec)` tuples.
/// Returns `(detected_map, method_used)`.
pub fn detect_show_intros_server(
    episodes: &[(String, PathBuf, f64)],
    use_ffmpeg: bool,
) -> (HashMap<String, IntroSpan>, String) {
    let inputs = tuples_to_inputs(episodes);
    let report = detect_show_server_with_chapters(&inputs, None, use_ffmpeg, false, 2, |_| {});
    (report.intros, report.method)
}

/// Run server-side outro/credits detection for a show's episodes.
///
/// Tier 1 parses container chapter markers (MKV/WebM/MP4) with zero external dependencies.
/// Tier 2 optionally extracts tail audio fingerprints via `ffmpeg` and matches repeating
/// ending sequences across episodes not already detected from chapters.
pub fn detect_show_outros_server(
    episodes: &[(String, PathBuf, f64)],
    use_ffmpeg: bool,
) -> HashMap<String, IntroSpan> {
    let inputs = tuples_to_inputs(episodes);
    let mut results = detect_chapters_server(&inputs).outros;

    // Tier 2: Optional FFmpeg tail acoustic fingerprinting for remaining episodes
    if use_ffmpeg && inputs.len() >= 2 && results.len() < inputs.len() && resolve_ffmpeg().is_some()
    {
        let fps: Vec<EpisodeFingerprint> = inputs
            .iter()
            .filter(|ep| is_tail_eligible(ep, OUTRO_TAIL_SCAN_SEC))
            .filter_map(|ep| {
                let dur = effective_tail_duration(ep, OUTRO_TAIL_SCAN_SEC)?;
                extract_tail_audio_fingerprint(
                    &ep.path,
                    &ep.id,
                    dur,
                    OUTRO_TAIL_SCAN_SEC,
                    OUTRO_TAIL_STEP_SEC,
                )
            })
            .collect();
        if fps.len() >= 2 {
            for (ep_id, span) in find_shared_outros(&fps) {
                results.entry(ep_id).or_insert(span);
            }
        }
    }

    results
}
