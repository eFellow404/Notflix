//! Intro/outro boundary refinement via audio silence snapping and subtitle dialogue guarding.

use std::borrow::Cow;
use std::path::Path;

use super::{percentile, round2, IntroSpan, MIN_INTRO_SEC};
use crate::subtitles::discover_subtitles;

const SILENCE_SNAP_WINDOW_SEC: f64 = 1.5;
const MIN_SILENCE_RUN_SAMPLES: usize = 2;
const ACTIVE_RMS_FLOOR: f64 = 10.0;
const SILENCE_RATIO_OF_ACTIVE: f64 = 0.20;

const SUB_START_GUARD_WINDOW_SEC: f64 = 1.5;
const SUB_END_GUARD_WINDOW_SEC: f64 = 2.0;
const SUB_END_TAIL_MIN_SEC: f64 = 0.5;
const SUB_START_PAD_SEC: f64 = 0.10;
const SUB_END_PAD_SEC: f64 = 0.15;

fn find_silence_runs(
    rms_envelope: &[f64],
    lo: usize,
    hi: usize,
    threshold: f64,
) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut run_start: Option<usize> = None;

    for (idx, &rms) in rms_envelope.iter().enumerate().take(hi).skip(lo) {
        if rms.is_finite() && rms < threshold {
            if run_start.is_none() {
                run_start = Some(idx);
            }
        } else if let Some(s) = run_start.take() {
            if idx - s >= MIN_SILENCE_RUN_SAMPLES {
                runs.push((s, idx));
            }
        }
    }
    if let Some(s) = run_start {
        if hi - s >= MIN_SILENCE_RUN_SAMPLES {
            runs.push((s, hi));
        }
    }

    runs
}

#[allow(clippy::too_many_arguments)]
fn snap_boundary_to_silence(
    target_sec: f64,
    use_run_end: bool,
    min_valid_sec: f64,
    max_valid_sec: f64,
    rms_envelope: &[f64],
    rms_step_sec: f64,
    silence_thresh: f64,
) -> f64 {
    let lo_bound = (target_sec - SILENCE_SNAP_WINDOW_SEC).max(0.0);
    let hi_bound = target_sec + SILENCE_SNAP_WINDOW_SEC;
    let w_lo = (lo_bound / rms_step_sec).floor() as usize;
    let w_hi = ((hi_bound / rms_step_sec).ceil() as usize).min(rms_envelope.len());

    let mut best: Option<(f64, f64)> = None;
    for (r_start, r_end) in find_silence_runs(rms_envelope, w_lo, w_hi, silence_thresh) {
        let boundary_idx = if use_run_end { r_end } else { r_start };
        let candidate = ((boundary_idx as f64) * rms_step_sec).clamp(lo_bound, hi_bound);
        if candidate < min_valid_sec || candidate > max_valid_sec {
            continue;
        }
        let dist = (candidate - target_sec).abs();
        if best.map_or(true, |(_, best_dist)| dist < best_dist) {
            best = Some((candidate, dist));
        }
    }

    best.map_or(target_sec, |(snapped, _)| snapped)
}

/// Snap an audio-detected [`IntroSpan`] to nearby silence dips (`>= 0.2s`) within `±1.5s` of
/// `start_sec` and `end_sec` using the episode's 100ms RMS energy envelope.
pub fn snap_span_to_silence(
    span: &IntroSpan,
    rms_envelope: &[f64],
    rms_step_sec: f64,
) -> IntroSpan {
    if rms_envelope.is_empty()
        || !rms_step_sec.is_finite()
        || rms_step_sec <= 0.0
        || !span.start_sec.is_finite()
        || !span.end_sec.is_finite()
        || span.end_sec <= span.start_sec
    {
        return span.clone();
    }

    let intro_lo = (((span.start_sec / rms_step_sec).floor() as isize).max(0) as usize)
        .min(rms_envelope.len());
    let intro_hi = ((span.end_sec / rms_step_sec).ceil() as usize).min(rms_envelope.len());
    if intro_hi <= intro_lo {
        return span.clone();
    }

    let mut active_samples: Vec<f64> = rms_envelope[intro_lo..intro_hi]
        .iter()
        .copied()
        .filter(|&v| v.is_finite() && v > 0.0)
        .collect();
    if active_samples.is_empty() {
        return span.clone();
    }

    let active_rms = percentile(&mut active_samples, 0.60);
    if active_rms <= ACTIVE_RMS_FLOOR {
        return span.clone();
    }
    let silence_thresh = active_rms * SILENCE_RATIO_OF_ACTIVE;

    // Snap start_sec to the end of the closest silence run before/at the theme rise
    let new_start = snap_boundary_to_silence(
        span.start_sec,
        true,
        0.0,
        span.end_sec - MIN_INTRO_SEC,
        rms_envelope,
        rms_step_sec,
        silence_thresh,
    );

    // Snap end_sec to the start of the closest silence dip near the intro ending
    let new_end = snap_boundary_to_silence(
        span.end_sec,
        false,
        new_start + MIN_INTRO_SEC,
        f64::INFINITY,
        rms_envelope,
        rms_step_sec,
        silence_thresh,
    );

    IntroSpan {
        start_sec: round2(new_start),
        end_sec: round2(new_end),
        confidence: span.confidence,
        source: span.source.clone(),
    }
}

/// Parsed WebVTT cue timing and whether the cue represents music/theme lyrics rather than dialogue.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    pub start_sec: f64,
    pub end_sec: f64,
    pub is_music: bool,
}

fn parse_secs_token(raw: &str) -> Option<f64> {
    if let Some((whole, frac)) = raw.split_once(['.', ',']) {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let whole_val: u64 = whole.parse().ok()?;
        let frac_digits = frac.len().min(9);
        let frac_val: u64 = frac[..frac_digits].parse().ok()?;
        let denom = 10_f64.powi(frac_digits as i32);
        Some((whole_val as f64) + (frac_val as f64) / denom)
    } else {
        let whole_val: u64 = raw.parse().ok()?;
        Some(whole_val as f64)
    }
}

fn parse_vtt_timestamp(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    match parts.next() {
        Some(third) => {
            if parts.next().is_some() {
                return None;
            }
            let hours: u64 = first.parse().ok()?;
            let mins: u64 = second.parse().ok()?;
            let secs = parse_secs_token(third)?;
            Some((hours as f64) * 3600.0 + (mins as f64) * 60.0 + secs)
        }
        None => {
            let mins: u64 = first.parse().ok()?;
            let secs = parse_secs_token(second)?;
            Some((mins as f64) * 60.0 + secs)
        }
    }
}

fn parse_cue_timing(line: &str) -> Option<(f64, f64)> {
    let (left, right) = line.split_once("-->")?;
    let start_sec = parse_vtt_timestamp(left.trim())?;
    let end_token = right.split_whitespace().next()?;
    let end_sec = parse_vtt_timestamp(end_token)?;
    if start_sec.is_finite() && end_sec.is_finite() && end_sec > start_sec {
        Some((start_sec, end_sec))
    } else {
        None
    }
}

fn is_music_cue_text(text: &str) -> bool {
    if text.contains(['♪', '♫']) {
        return true;
    }
    if !text.contains(['[', '(']) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    const MUSIC_MARKERS: [&str; 8] = [
        "[music", "(music", "[theme", "(theme", "[opening", "(opening", "[intro", "(intro",
    ];
    MUSIC_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Parse WebVTT cue timings and music-vs-dialogue classification.
pub fn parse_vtt_cues(vtt: &str) -> Vec<SubtitleCue> {
    let stripped = vtt.strip_prefix('\u{feff}').unwrap_or(vtt);
    let normalized: Cow<'_, str> = if stripped.contains('\r') {
        Cow::Owned(stripped.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(stripped)
    };

    let mut cues = Vec::new();
    let mut active_timing: Option<(f64, f64)> = None;
    let mut active_text = String::new();

    let flush_cue =
        |timing: &mut Option<(f64, f64)>, text: &mut String, out: &mut Vec<SubtitleCue>| {
            if let Some((start_sec, end_sec)) = timing.take() {
                out.push(SubtitleCue {
                    start_sec,
                    end_sec,
                    is_music: is_music_cue_text(text),
                });
            }
            text.clear();
        };

    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_cue(&mut active_timing, &mut active_text, &mut cues);
            continue;
        }
        if trimmed.contains("-->") {
            if let Some(timing) = parse_cue_timing(trimmed) {
                flush_cue(&mut active_timing, &mut active_text, &mut cues);
                active_timing = Some(timing);
                continue;
            }
        }
        if active_timing.is_some() {
            if !active_text.is_empty() {
                active_text.push(' ');
            }
            active_text.push_str(trimmed);
        }
    }
    flush_cue(&mut active_timing, &mut active_text, &mut cues);

    cues
}

/// Prevent an intro/outro span from bleeding over spoken subtitle dialogue lines.
///
/// Music/theme cues (`is_music == true`) are ignored so theme-song lyrics inside the intro
/// never trim the intro boundaries.
pub fn guard_span_with_subtitles(span: &IntroSpan, cues: &[SubtitleCue]) -> IntroSpan {
    if !span.start_sec.is_finite()
        || !span.end_sec.is_finite()
        || span.end_sec - span.start_sec < MIN_INTRO_SEC
        || cues.is_empty()
    {
        return span.clone();
    }

    let orig_start = span.start_sec;
    let orig_end = span.end_sec;
    let mut new_start = orig_start;
    let mut new_end = orig_end;

    // Nudge start_sec forward if a pre-intro dialogue line spills across start_sec
    for cue in cues {
        if cue.is_music {
            continue;
        }
        if cue.start_sec < orig_start
            && cue.end_sec >= orig_start
            && cue.end_sec <= orig_start + SUB_START_GUARD_WINDOW_SEC
        {
            let candidate = (cue.end_sec + SUB_START_PAD_SEC).min(orig_end - MIN_INTRO_SEC);
            if candidate > new_start && orig_end - candidate >= MIN_INTRO_SEC {
                new_start = candidate;
            }
        }
    }

    // Clamp end_sec back if post-intro dialogue starts before end_sec
    for cue in cues {
        if cue.is_music {
            continue;
        }
        if cue.start_sec >= orig_end - SUB_END_GUARD_WINDOW_SEC
            && cue.start_sec <= orig_end
            && cue.end_sec > orig_end - SUB_END_TAIL_MIN_SEC
        {
            let candidate = (cue.start_sec - SUB_END_PAD_SEC).max(new_start + MIN_INTRO_SEC);
            if candidate < new_end && candidate >= new_start + MIN_INTRO_SEC {
                new_end = candidate;
            }
        }
    }

    IntroSpan {
        start_sec: round2(new_start),
        end_sec: round2(new_end),
        confidence: span.confidence,
        source: span.source.clone(),
    }
}

/// Load and parse cues from the episode's primary `.srt` or `.vtt` subtitle file,
/// bypassing SRT-to-VTT text reconstruction.
pub(super) fn load_episode_subtitle_cues(video_path: &Path) -> Option<Vec<SubtitleCue>> {
    let tracks = discover_subtitles(video_path);
    let first_track = tracks.first()?;
    if !first_track.format.eq_ignore_ascii_case("srt")
        && !first_track.format.eq_ignore_ascii_case("vtt")
    {
        return None;
    }
    let bytes = std::fs::read(&first_track.path).ok()?;
    let text = match String::from_utf8(bytes) {
        Ok(utf8) => utf8,
        Err(err) => err.into_bytes().into_iter().map(|b| b as char).collect(),
    };
    Some(parse_vtt_cues(&text))
}

/// Discover the primary local subtitle file for `video_path` (if any) and guard `span`
/// against overlapping spoken dialogue cues.
pub fn refine_span_with_episode_subtitles(span: &IntroSpan, video_path: &Path) -> IntroSpan {
    match load_episode_subtitle_cues(video_path) {
        Some(cues) => guard_span_with_subtitles(span, &cues),
        None => span.clone(),
    }
}
