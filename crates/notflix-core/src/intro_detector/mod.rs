//! Pure-Rust cross-episode TV intro and outro fingerprinting, matching, and refinement.

mod audio_core;
mod matching;
mod refine_core;
mod season_orchestrator;
mod visual_core;

use serde::{Deserialize, Serialize};

pub use audio_core::{
    bytes_to_pcm_i16, extract_audio_analysis_from_pcm, extract_audio_analysis_from_pcm_inner,
    extract_audio_fingerprint_from_pcm, AudioAnalysis, DEFAULT_AUDIO_SCAN_SEC,
    DEFAULT_AUDIO_STEP_SEC, HIGH_RES_AUDIO_SAMPLE_RATE,
};
pub use matching::{
    discover_intro_template, discover_intro_template_default, discover_outro_template,
    find_shared_intros, find_shared_intros_default, find_shared_outros,
    match_episodes_against_template, match_outros_against_template,
};
pub use refine_core::{
    guard_span_with_subtitles, parse_vtt_cues, snap_span_to_silence, SubtitleCue,
};
pub use season_orchestrator::{
    detect_season_intros_and_outros, WasmEpisodeFeatures, WasmEpisodeSpanResult,
};
pub use visual_core::{
    extract_visual_fingerprint_from_rgb24, VISUAL_FRAME_BYTES, VISUAL_HEIGHT, VISUAL_WIDTH,
};

/// Minimum valid intro length in seconds.
pub const MIN_INTRO_SEC: f64 = 12.0;
/// Maximum valid intro length in seconds.
pub const MAX_INTRO_SEC: f64 = 180.0;
/// Minimum supported fingerprint frame step in seconds.
pub const MIN_STEP_SEC: f64 = 0.25;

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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeFingerprint {
    pub episode_id: String,
    pub step_sec: f64,
    pub vectors: Vec<Vec<f64>>,
    pub flat_flags: Vec<bool>,
    pub duration_sec: f64,
    pub source: String,
    #[serde(default)]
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

/// Round a floating-point timestamp to 2 decimal places, normalizing `-0.0` to `0.0`.
#[inline]
pub fn round2(value: f64) -> f64 {
    let rounded = (value * 100.0).round() / 100.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Compute the `q`-quantile in O(N) average time using `select_nth_unstable_by`.
pub fn percentile(samples: &mut [f64], q: f64) -> f64 {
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

/// Normalize owned per-frame vectors in place into an [`EpisodeFingerprint`].
pub fn build_fingerprint_owned(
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
