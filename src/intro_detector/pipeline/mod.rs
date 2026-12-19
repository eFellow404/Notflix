//! Server-side per-season intro & outro detection orchestration pipeline.

mod common;
mod intros;
mod outros;

use std::collections::HashMap;
use std::path::PathBuf;

use notflix_core::intro_detector::{
    find_shared_outros, EpisodeFingerprint, IntroSpan, IntroTemplate, SubtitleCue,
};

use crate::chapters::{detect_intro_from_chapters, detect_outro_from_chapters, extract_chapters};
use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::intro_detector::audio::extract_tail_audio_fingerprint;
use crate::intro_detector::visual::extract_visual_fingerprint;

use common::{
    effective_tail_duration, extract_audio_batch, group_episodes_by_season, intro_scan_max_sec,
    is_tail_eligible, match_cross_season_templates, parallel_map_with_progress, RmsEnvelopeMap,
    OUTRO_TAIL_SCAN_SEC, OUTRO_TAIL_STEP_SEC, SERVER_VISUAL_STEP_SEC,
};
use intros::{detect_season_intros_audio, detect_season_intros_visual};
use outros::detect_season_outros;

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

struct SeasonScanContext<'a, P, B> {
    max_workers: usize,
    detect_outros: bool,
    intros: &'a mut HashMap<String, IntroSpan>,
    outros: &'a mut HashMap<String, IntroSpan>,
    sub_cache: &'a mut HashMap<String, Option<Vec<SubtitleCue>>>,
    audio_templates: &'a mut Vec<(Option<i64>, IntroTemplate)>,
    visual_templates: &'a mut Vec<(Option<i64>, IntroTemplate)>,
    used_audio: &'a mut bool,
    used_visual: &'a mut bool,
    on_progress: &'a mut P,
    on_batch: &'a mut B,
}

fn process_season_bucket<P, B>(
    bucket_key: Option<i64>,
    season_eps: &[&ServerEpisodeInput],
    ctx: &mut SeasonScanContext<'_, P, B>,
) where
    P: FnMut(ServerScanProgress),
    B: FnMut(&HashMap<String, IntroSpan>, &HashMap<String, IntroSpan>),
{
    if season_eps.len() < 2 {
        return;
    }

    let ep_by_id: HashMap<&str, &ServerEpisodeInput> =
        season_eps.iter().map(|&ep| (ep.id.as_str(), ep)).collect();

    let mut season_new_intros = HashMap::new();
    let chapter_intros_in_season = season_eps
        .iter()
        .filter(|ep| ctx.intros.contains_key(&ep.id))
        .count();
    if chapter_intros_in_season < season_eps.len() {
        let (audio_added, audio_tmpl) = detect_season_intros_audio(
            season_eps,
            &ep_by_id,
            ctx.max_workers,
            ctx.on_progress,
            ctx.intros,
            ctx.sub_cache,
        );
        if let Some(tmpl) = audio_tmpl {
            ctx.audio_templates.push((bucket_key, tmpl));
        }
        if !audio_added.is_empty() {
            *ctx.used_audio = true;
            season_new_intros.extend(audio_added);
        }

        let matched_in_season = season_eps
            .iter()
            .filter(|ep| ctx.intros.contains_key(&ep.id))
            .count();
        if matched_in_season < (season_eps.len() / 2).max(1) {
            let (visual_added, visual_tmpl) = detect_season_intros_visual(
                season_eps,
                &ep_by_id,
                ctx.max_workers,
                ctx.on_progress,
                ctx.intros,
                ctx.sub_cache,
            );
            if let Some(tmpl) = visual_tmpl {
                ctx.visual_templates.push((bucket_key, tmpl));
            }
            if !visual_added.is_empty() {
                *ctx.used_visual = true;
                season_new_intros.extend(visual_added);
            }
        }
    }
    if !season_new_intros.is_empty() {
        (ctx.on_batch)(&season_new_intros, &HashMap::new());
    }

    if ctx.detect_outros {
        let season_new_outros = detect_season_outros(
            season_eps,
            &ep_by_id,
            ctx.max_workers,
            ctx.on_progress,
            ctx.outros,
            ctx.sub_cache,
        );
        if !season_new_outros.is_empty() {
            (ctx.on_batch)(&HashMap::new(), &season_new_outros);
        }
    }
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

        let mut ctx = SeasonScanContext {
            max_workers,
            detect_outros,
            intros: &mut intros,
            outros: &mut outros,
            sub_cache: &mut sub_cache,
            audio_templates: &mut discovered_audio_templates,
            visual_templates: &mut discovered_visual_templates,
            used_audio: &mut used_audio,
            used_visual: &mut used_visual,
            on_progress: &mut on_progress,
            on_batch: &mut on_batch,
        };
        for (&bucket_key, season_eps) in &buckets {
            process_season_bucket(bucket_key, season_eps, &mut ctx);
        }

        // Cross-season template matching for unmatched episodes and lone 1-episode seasons.
        let all_ep_by_id: HashMap<&str, &ServerEpisodeInput> =
            episodes.iter().map(|ep| (ep.id.as_str(), ep)).collect();

        if match_cross_season_templates(
            episodes,
            &ep_bucket,
            &all_ep_by_id,
            &discovered_audio_templates,
            &mut intros,
            &mut sub_cache,
            max_workers,
            &mut on_progress,
            |unmatched, workers, progress| {
                let mut cross_rms: RmsEnvelopeMap = HashMap::new();
                let mut cross_fps: Vec<EpisodeFingerprint> = Vec::with_capacity(unmatched.len());
                extract_audio_batch(
                    unmatched,
                    workers,
                    "audio_match",
                    progress,
                    &mut cross_rms,
                    &mut cross_fps,
                );
                (cross_fps, Some(cross_rms))
            },
            &mut on_batch,
        ) {
            used_audio = true;
        }

        if match_cross_season_templates(
            episodes,
            &ep_bucket,
            &all_ep_by_id,
            &discovered_visual_templates,
            &mut intros,
            &mut sub_cache,
            max_workers,
            &mut on_progress,
            |unmatched, workers, progress| {
                let cross_fps = parallel_map_with_progress(
                    unmatched,
                    workers,
                    "visual_match",
                    progress,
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
                (cross_fps, None)
            },
            &mut on_batch,
        ) {
            used_visual = true;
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
