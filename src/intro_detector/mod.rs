//! Cross-episode TV intro and outro detection engine.
//!
//! Combines three complementary strategies with zero mandatory external dependencies:
//! 1. Container chapter markers (pure-Rust MKV/WebM EBML and MP4 `chpl` parsing via [`crate::chapters`]).
//! 2. Server-side 8 kHz spectral+chroma acoustic fingerprinting + silence/subtitle boundary snapping
//!    when `ffmpeg` is available (system `PATH` or auto-downloaded).
//! 3. Server-side `16x12` YCbCr visual frame fingerprinting fallback when `ffmpeg` is available, plus
//!    shared consensus matching that also accepts browser-extracted visual frame fingerprints.

mod audio;
mod matching;
mod pipeline;
mod refine;
mod visual;

use serde::{Deserialize, Serialize};

pub use crate::chapters::{
    detect_intro_from_chapters, detect_outro_from_chapters, extract_chapters, extract_mkv_chapters,
    extract_mp4_chapters, is_intro_chapter_title, is_outro_chapter_title, ChapterMarker,
};
pub use audio::{
    extract_audio_analysis, extract_audio_analysis_from_pcm, extract_audio_analysis_window,
    extract_audio_fingerprint, extract_audio_fingerprint_from_pcm, extract_tail_audio_fingerprint,
    AudioAnalysis, DEFAULT_AUDIO_SCAN_SEC, DEFAULT_AUDIO_STEP_SEC, HIGH_RES_AUDIO_SAMPLE_RATE,
};
pub use matching::{
    discover_intro_template, discover_intro_template_default, discover_outro_template,
    find_shared_intros, find_shared_intros_default, find_shared_outros,
    match_episodes_against_template, match_outros_against_template,
};
pub use pipeline::{
    detect_chapters_server, detect_show_intros_server, detect_show_outros_server,
    detect_show_server, detect_show_server_with_callbacks, detect_show_server_with_chapters,
    ChapterScanResult, ServerDetectionReport, ServerEpisodeInput, ServerScanProgress,
};
pub use refine::{
    guard_span_with_subtitles, parse_vtt_cues, refine_span_with_episode_subtitles,
    snap_span_to_silence, SubtitleCue,
};
pub use visual::{
    extract_tail_visual_fingerprint, extract_visual_fingerprint,
    extract_visual_fingerprint_from_rgb24, VISUAL_FRAME_BYTES, VISUAL_HEIGHT, VISUAL_WIDTH,
};

/// Minimum valid intro length in seconds.
pub const MIN_INTRO_SEC: f64 = 12.0;
/// Maximum valid intro length in seconds.
pub const MAX_INTRO_SEC: f64 = 180.0;

const MIN_STEP_SEC: f64 = 0.25;

/// Detected or manually assigned intro timestamp range for an episode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntroSpan {
    pub start_sec: f64,
    pub end_sec: f64,
    pub confidence: f64,
    pub source: String,
}

impl IntroSpan {
    /// Duration of the intro span in seconds, clamped to `>= 0.0`.
    pub fn duration_sec(&self) -> f64 {
        (self.end_sec - self.start_sec).max(0.0)
    }
}

/// Consensus intro feature template discovered from reference episodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntroTemplate {
    pub step_sec: f64,
    pub vectors: Vec<Vec<f64>>,
    pub flat_flags: Vec<bool>,
    pub weights: Vec<f64>,
    pub sim_threshold: f64,
    pub source: String,
}

/// Time-series feature vectors for the opening or windowed portion of an episode.
#[derive(Debug, Clone)]
pub struct EpisodeFingerprint {
    pub episode_id: String,
    pub step_sec: f64,
    pub vectors: Vec<Vec<f64>>,
    pub flat_flags: Vec<bool>,
    pub duration_sec: f64,
    pub source: String,
    pub offset_sec: f64,
}

impl EpisodeFingerprint {
    /// Set the starting timestamp offset (seconds) for a windowed fingerprint.
    pub fn with_offset(mut self, offset_sec: f64) -> Self {
        self.offset_sec = if offset_sec.is_finite() {
            offset_sec.max(0.0)
        } else {
            0.0
        };
        self
    }
}

#[inline]
pub(super) fn round2(value: f64) -> f64 {
    let rounded = (value * 100.0).round() / 100.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Compute the `q`-quantile in O(N) average time using `select_nth_unstable_by`
/// (bit-for-bit identical to sorting with `f64::total_cmp`).
pub(super) fn percentile(samples: &mut [f64], q: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let clamped = q.clamp(0.0, 1.0);
    let idx = (((samples.len() - 1) as f64) * clamped).round() as usize;
    let idx = idx.min(samples.len() - 1);
    let (_, nth, _) = samples.select_nth_unstable_by(idx, f64::total_cmp);
    *nth
}

/// Zero-mean, unit-L2 normalize a feature vector in place in a single variance pass.
///
/// Near-constant vectors (black frames, solid fades, digital silence) or vectors whose
/// standard deviation falls below `min_std` are flagged as flat so they never produce
/// false matches across episodes.
fn normalize_vector_in_place(vec: &mut [f64], min_std: f64) -> bool {
    let n = vec.len();
    if n == 0 {
        return true;
    }
    let n_f64 = n as f64;
    let mean = vec.iter().sum::<f64>() / n_f64;
    let mut norm_sq = 0.0;
    for v in vec.iter_mut() {
        let c = *v - mean;
        norm_sq += c * c;
        *v = c;
    }
    if norm_sq <= 1e-8 {
        vec.fill(0.0);
        return true;
    }
    let inv_norm = 1.0 / norm_sq.sqrt();
    for c in vec.iter_mut() {
        *c *= inv_norm;
    }
    min_std > 0.0 && (norm_sq / n_f64).sqrt() < min_std
}

/// Normalize owned per-frame vectors in place into an [`EpisodeFingerprint`] without
/// double-allocating `Vec<Vec<f64>>`.
fn build_fingerprint_owned(
    episode_id: impl Into<String>,
    step_sec: f64,
    mut raw_vectors: Vec<Vec<f64>>,
    mut flat_flags: Vec<bool>,
    duration_sec: f64,
    source: impl Into<String>,
    min_std: f64,
) -> EpisodeFingerprint {
    let step = step_sec.max(MIN_STEP_SEC);
    flat_flags.resize(raw_vectors.len(), false);
    for (vec, user_flat) in raw_vectors.iter_mut().zip(flat_flags.iter_mut()) {
        let effective_min_std = if *user_flat { 0.0 } else { min_std };
        let vec_flat = normalize_vector_in_place(vec, effective_min_std);
        *user_flat = *user_flat || vec_flat;
    }

    EpisodeFingerprint {
        episode_id: episode_id.into(),
        step_sec: step,
        vectors: raw_vectors,
        flat_flags,
        duration_sec: duration_sec.max(0.0),
        source: source.into(),
        offset_sec: 0.0,
    }
}

/// Normalize raw per-frame vectors into an [`EpisodeFingerprint`].
pub fn build_fingerprint(
    episode_id: impl Into<String>,
    step_sec: f64,
    raw_vectors: &[Vec<f64>],
    flat_flags: Option<&[bool]>,
    duration_sec: f64,
    source: impl Into<String>,
    min_std: f64,
) -> EpisodeFingerprint {
    let owned_vecs = raw_vectors.to_vec();
    let owned_flats = flat_flags.map_or_else(Vec::new, |flags| {
        flags.iter().take(raw_vectors.len()).copied().collect()
    });
    build_fingerprint_owned(
        episode_id,
        step_sec,
        owned_vecs,
        owned_flats,
        duration_sec,
        source,
        min_std,
    )
}
