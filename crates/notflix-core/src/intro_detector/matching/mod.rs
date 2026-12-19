//! Cross-episode 5-second block discovery, multi-episode consensus boundary pinpointing,
//! and template-based intro/outro extrapolation.

mod consensus;
mod consensus_align;
mod pairwise;
mod primitives;
mod template;

use std::collections::HashMap;

use super::{
    percentile, round2, EpisodeFingerprint, IntroSpan, IntroTemplate, MAX_INTRO_SEC, MIN_INTRO_SEC,
};

pub use consensus::{discover_intro_template, discover_intro_template_default};
pub use template::match_episodes_against_template;

/// Maximum difference in fingerprint step size (seconds) tolerated when comparing episodes.
const STEP_TOLERANCE_SEC: f64 = 0.05;
/// Default cosine similarity threshold for intro/outro matching.
const DEFAULT_SIM_THRESHOLD: f64 = 0.70;
/// Default maximum number of reference episodes used during consensus discovery.
const DEFAULT_MAX_REF_EPISODES: usize = 6;
/// Minimum duration (seconds) of a repeating outro/credits segment.
const OUTRO_MIN_SEC: f64 = 15.0;
/// Maximum duration (seconds) of a repeating outro/credits segment.
const OUTRO_MAX_SEC: f64 = 140.0;
/// Earliest episode fraction where an outro/credits match may begin.
const OUTRO_MIN_POSITION_FRACTION: f64 = 0.55;
/// Minimum matched-frame ratio required for a pairwise Stage 1 block segment.
const PAIR_MIN_MATCHED_RATIO: f64 = 0.72;
/// Minimum weighted matched-frame ratio required for a Stage 3 template match.
const TEMPLATE_MIN_MATCHED_RATIO: f64 = 0.62;
/// Minimum off-diagonal / off-peak background samples needed to estimate percentiles.
const MIN_BG_SAMPLES: usize = 32;
/// Duration (seconds) of the contiguous matching block required during Stage 1 discovery.
const BLOCK_DURATION_SEC: f64 = 5.0;
/// Sentinel strictly below any unit-vector dot product.
const FLAT_SIM: f64 = -2.0;
/// Sentinel representing an inactive/flat pair cell in the similarity matrix.
const NO_SIM: f64 = f64::NEG_INFINITY;
/// Maximum contiguous mismatch duration (seconds) allowed inside a single intro sequence.
/// Any longer mismatch gap (e.g. real episode cold-open content between a studio logo and
/// the theme song) forces a hard split so real content is never bridged and skipped.
const MAX_INTERIOR_MISMATCH_SEC: f64 = 3.0;
/// Minimum active frames required before applying temporal mean bias suppression.
const BIAS_MIN_ACTIVE_FRAMES: usize = 40;
/// Minimum L2 norm of the episode mean vector to trigger static spatial/spectral bias removal.
const BIAS_NORM_THRESHOLD: f64 = 0.15;
/// Residual L2 norm floor after subtracting the episode mean vector (below this is flat).
const RESIDUAL_NORM_FLOOR: f64 = 0.15;
/// Score multiplier required for half-step phase alignment to beat exact alignment.
const HALF_STEP_PREFERENCE_MARGIN: f64 = 1.02;

use primitives::{
    best_contiguous_subrun, block_frames_for_step, build_working_fingerprint,
    collect_active_vectors, compute_inv_half_norms_into, dot, max_gap_debt_for_step,
    pick_preferred_phase, sample_vec_at, trim_two_frame_edges, FrameMatchKind, Phase,
    PhaseAccumulators, WorkingFingerprint,
};

// ---------------------------------------------------------------------------
// Backwards-Compatible High-Level Wrappers
// ---------------------------------------------------------------------------

/// Find the repeating intro sequence across a show's episodes.
///
/// 1. Discovers a tight consensus [`crate::intro_detector::IntroTemplate`] across up to
///    `max_reference_episodes` reference episodes via 5-second block discovery and `P(k)`
///    boundary pinpointing.
/// 2. Extrapolates that template to every episode in `fingerprints` to compute per-episode
///    `(start_sec, end_sec)` spans.
pub fn find_shared_intros(
    fingerprints: &[EpisodeFingerprint],
    min_intro_sec: f64,
    max_intro_sec: f64,
    sim_threshold: f64,
    max_reference_episodes: usize,
) -> HashMap<String, IntroSpan> {
    let Some(template) = discover_intro_template(
        fingerprints,
        min_intro_sec,
        max_intro_sec,
        sim_threshold,
        max_reference_episodes,
    ) else {
        return HashMap::new();
    };
    match_episodes_against_template(fingerprints, &template)
}

/// Convenience wrapper calling [`find_shared_intros`] with default thresholds.
pub fn find_shared_intros_default(
    fingerprints: &[EpisodeFingerprint],
) -> HashMap<String, IntroSpan> {
    find_shared_intros(
        fingerprints,
        MIN_INTRO_SEC,
        MAX_INTRO_SEC,
        DEFAULT_SIM_THRESHOLD,
        DEFAULT_MAX_REF_EPISODES,
    )
}

/// Discover a consensus outro/credits [`IntroTemplate`] across reference tail fingerprints.
pub fn discover_outro_template(tail_fingerprints: &[EpisodeFingerprint]) -> Option<IntroTemplate> {
    discover_intro_template(
        tail_fingerprints,
        OUTRO_MIN_SEC,
        OUTRO_MAX_SEC,
        DEFAULT_SIM_THRESHOLD,
        DEFAULT_MAX_REF_EPISODES,
    )
}

/// Extrapolate a discovered outro [`IntroTemplate`] onto tail fingerprints, mapping matched
/// tail offsets back into absolute episode timestamps and guarding against first-half matches.
pub fn match_outros_against_template(
    tail_fingerprints: &[EpisodeFingerprint],
    template: &IntroTemplate,
) -> HashMap<String, IntroSpan> {
    let raw_matches = match_episodes_against_template(tail_fingerprints, template);
    if raw_matches.is_empty() {
        return HashMap::new();
    }

    let fp_by_id: HashMap<&str, &EpisodeFingerprint> = tail_fingerprints
        .iter()
        .map(|fp| (fp.episode_id.as_str(), fp))
        .collect();

    let mut results = HashMap::with_capacity(raw_matches.len());
    for (ep_id, span) in raw_matches {
        let Some(&fp) = fp_by_id.get(ep_id.as_str()) else {
            continue;
        };
        let window_len = (fp.vectors.len() as f64) * fp.step_sec;
        let window_start = (fp.duration_sec - window_len).max(0.0);
        let abs_start = window_start + span.start_sec;
        let raw_end = window_start + span.end_sec;
        let abs_end = if fp.duration_sec > 0.0 {
            raw_end.min(fp.duration_sec).max(abs_start)
        } else {
            raw_end
        };

        if fp.duration_sec > 0.0 && abs_start < fp.duration_sec * OUTRO_MIN_POSITION_FRACTION {
            continue;
        }

        results.insert(
            ep_id,
            IntroSpan {
                start_sec: round2(abs_start),
                end_sec: round2(abs_end),
                confidence: span.confidence,
                source: span.source,
            },
        );
    }

    results
}

/// Find the repeating outro/credits sequence across episodes from tail fingerprints.
///
/// Each fingerprint in `tail_fingerprints` must store the full episode duration in
/// `duration_sec` and tail feature vectors covering the final
/// `vectors.len() as f64 * step_sec` seconds of the episode. Matched tail offsets are
/// converted back into absolute episode timestamps, rejecting any match starting in the
/// first 55% of the episode.
pub fn find_shared_outros(tail_fingerprints: &[EpisodeFingerprint]) -> HashMap<String, IntroSpan> {
    let Some(template) = discover_outro_template(tail_fingerprints) else {
        return HashMap::new();
    };
    match_outros_against_template(tail_fingerprints, &template)
}
