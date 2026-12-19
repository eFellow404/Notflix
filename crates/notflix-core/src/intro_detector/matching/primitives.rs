//! Shared vector, alignment-phase, and working-fingerprint primitives for intro matching.

use std::borrow::Cow;

use super::{
    BIAS_MIN_ACTIVE_FRAMES, BIAS_NORM_THRESHOLD, BLOCK_DURATION_SEC, HALF_STEP_PREFERENCE_MARGIN,
    MAX_INTERIOR_MISMATCH_SEC, RESIDUAL_NORM_FLOOR,
};
use crate::intro_detector::EpisodeFingerprint;

#[inline]
pub(super) fn max_gap_debt_for_step(step_sec: f64) -> usize {
    let max_mismatch_frames = ((MAX_INTERIOR_MISMATCH_SEC / step_sec).round() as usize).max(2);
    max_mismatch_frames * 2
}

#[inline]
pub(super) fn block_frames_for_step(step_sec: f64) -> usize {
    ((BLOCK_DURATION_SEC / step_sec).round() as usize).max(3)
}

#[inline]
pub(super) fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum()
}

/// Collect `(frame_index, slice)` pairs for all non-flat, non-empty feature vectors.
pub(super) fn collect_active_vectors<'a>(
    vectors: &'a [Vec<f64>],
    flat_flags: &[bool],
) -> Vec<(usize, &'a [f64])> {
    vectors
        .iter()
        .zip(flat_flags.iter())
        .enumerate()
        .filter_map(|(idx, (v, &flat))| (!flat && !v.is_empty()).then_some((idx, v.as_slice())))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameMatchKind {
    Match,
    Flat,
    Mismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// Exact frame-to-frame alignment: `a[i]` vs `b[j]`.
    Exact,
    /// Global half-step shifted alignment: `a[i]` vs `normalize(b[j] + b[j + 1])`.
    HalfStep,
}

/// Extract the strongest contiguous matching sub-run from `[0, len)` without ever bridging
/// an interior gap of real non-matching content exceeding `max_gap_debt`.
///
/// Uses a leaky gap counter (`+2` per mismatch, `+1` per flat/black frame, `-1` per match)
/// so even a real-content gap containing isolated accidental matches still triggers a split,
/// while 1–2s glitches or brief title cards inside a true intro remain intact.
pub(super) fn best_contiguous_subrun<FKind, FWeight>(
    len: usize,
    max_gap_debt: usize,
    kind_at: FKind,
    weight_at: FWeight,
) -> Option<(usize, usize)>
where
    FKind: Fn(usize) -> FrameMatchKind,
    FWeight: Fn(usize) -> f64,
{
    let mut best: Option<(usize, usize, f64)> = None;
    let mut run_start: Option<usize> = None;
    let mut run_end = 0usize;
    let mut run_score = 0.0_f64;
    let mut gap_debt = 0usize;

    let mut commit_run = |start: Option<usize>, end: usize, score: f64| {
        if let Some(s) = start {
            if end > s && !best.is_some_and(|b| score <= b.2) {
                best = Some((s, end, score));
            }
        }
    };

    for k in 0..len {
        match kind_at(k) {
            FrameMatchKind::Match => {
                if run_start.is_none() {
                    run_start = Some(k);
                    run_score = 0.0;
                    gap_debt = 0;
                } else {
                    gap_debt = gap_debt.saturating_sub(1);
                }
                run_end = k + 1;
                run_score += weight_at(k);
            }
            FrameMatchKind::Flat => {
                if run_start.is_some() {
                    gap_debt += 1;
                    if gap_debt > max_gap_debt {
                        commit_run(run_start, run_end, run_score);
                        run_start = None;
                        run_score = 0.0;
                        gap_debt = 0;
                    }
                }
            }
            FrameMatchKind::Mismatch => {
                if run_start.is_some() {
                    gap_debt += 2;
                    if gap_debt > max_gap_debt {
                        commit_run(run_start, run_end, run_score);
                        run_start = None;
                        run_score = 0.0;
                        gap_debt = 0;
                    }
                }
            }
        }
    }
    commit_run(run_start, run_end, run_score);

    best.map(|(s, e, _)| (s, e))
}

/// Strictly trim leading and trailing frames until both outer 2-frame edges satisfy `is_match`.
pub(super) fn trim_two_frame_edges(
    mut start: usize,
    mut end: usize,
    is_match: impl Fn(usize) -> bool,
) -> (usize, usize) {
    while start + 1 < end {
        if is_match(start) && is_match(start + 1) {
            break;
        }
        start += 1;
    }
    while end > start + 1 {
        if is_match(end - 1) && is_match(end - 2) {
            break;
        }
        end -= 1;
    }
    (start, end)
}

/// Per-offset correlation accumulators for a single alignment phase (`Exact` or `HalfStep`).
pub(super) struct PhaseAccumulators {
    pub(super) compared: Vec<usize>,
    pub(super) sim_sum: Vec<f64>,
    pub(super) matched: Vec<usize>,
    pub(super) matched_sum: Vec<f64>,
}

impl PhaseAccumulators {
    pub(super) fn new(len: usize) -> Self {
        Self {
            compared: vec![0; len],
            sim_sum: vec![0.0; len],
            matched: vec![0; len],
            matched_sum: vec![0.0; len],
        }
    }

    #[inline]
    pub(super) fn record(&mut self, oi: usize, sim: f64, match_thresh: f64) {
        self.compared[oi] += 1;
        self.sim_sum[oi] += sim;
        if sim >= match_thresh {
            self.matched[oi] += 1;
            self.matched_sum[oi] += sim;
        }
    }
}

/// Select between the best `Exact` and `HalfStep` candidates, requiring half-step to exceed
/// exact by [`HALF_STEP_PREFERENCE_MARGIN`].
pub(super) fn pick_preferred_phase<T>(
    exact: Option<(f64, T)>,
    half_step: Option<(f64, T)>,
) -> Option<T> {
    match (exact, half_step) {
        (Some((es, ea)), Some((hs, ha))) => {
            if hs > es * HALF_STEP_PREFERENCE_MARGIN {
                Some(ha)
            } else {
                Some(ea)
            }
        }
        (Some((_, ea)), None) => Some(ea),
        (None, Some((_, ha))) => Some(ha),
        (None, None) => None,
    }
}

/// Precompute `1.0 / ||v[j] + v[j + 1]||_2` for adjacent active unit vectors into `out` so
/// global half-step similarities can be derived from exact dot products with zero extra inner products.
pub(super) fn compute_inv_half_norms_into(
    vectors: &[Vec<f64>],
    flat_flags: &[bool],
    out: &mut Vec<f64>,
) {
    out.clear();
    let n = vectors.len();
    if n < 2 {
        return;
    }
    out.resize(n - 1, 0.0_f64);
    for j in 0..(n - 1) {
        if flat_flags[j]
            || flat_flags[j + 1]
            || vectors[j].is_empty()
            || vectors[j].len() != vectors[j + 1].len()
        {
            continue;
        }
        let norm_sq = 2.0 + 2.0 * dot(&vectors[j], &vectors[j + 1]);
        if norm_sq > 1e-6 {
            out[j] = 1.0 / norm_sq.sqrt();
        }
    }
}

fn compute_inv_half_norms(vectors: &[Vec<f64>], flat_flags: &[bool]) -> Vec<f64> {
    let mut out = Vec::new();
    compute_inv_half_norms_into(vectors, flat_flags, &mut out);
    out
}

/// Sample a unit vector at signed index `idx` under `phase`, borrowing directly for `Phase::Exact`
/// and allocating a normalized blend only for `Phase::HalfStep`.
pub(super) fn sample_vec_at<'a>(
    vectors: &'a [Vec<f64>],
    flat_flags: &[bool],
    inv_half_norms: &[f64],
    idx: isize,
    phase: Phase,
) -> Option<Cow<'a, [f64]>> {
    if idx < 0 {
        return None;
    }
    let j = idx as usize;
    match phase {
        Phase::Exact => {
            if j < vectors.len() && !flat_flags[j] && !vectors[j].is_empty() {
                Some(Cow::Borrowed(&vectors[j]))
            } else {
                None
            }
        }
        Phase::HalfStep => {
            if j + 1 < vectors.len()
                && j < inv_half_norms.len()
                && inv_half_norms[j] > 0.0
                && !flat_flags[j]
                && !flat_flags[j + 1]
                && !vectors[j].is_empty()
                && vectors[j].len() == vectors[j + 1].len()
            {
                let inv = inv_half_norms[j];
                let blended: Vec<f64> = vectors[j]
                    .iter()
                    .zip(vectors[j + 1].iter())
                    .map(|(&a, &b)| (a + b) * inv)
                    .collect();
                Some(Cow::Owned(blended))
            } else {
                None
            }
        }
    }
}

/// Bias-suppressed working view of an [`EpisodeFingerprint`] used for Stage 1 discovery
/// and Stage 2 consensus boundary pinpointing without mutating caller fingerprints.
///
/// Borrows `vectors`, `flat_flags`, and `inv_half_norms` without deep cloning when the
/// episode does not require temporal mean bias suppression.
pub(super) struct WorkingFingerprint<'a> {
    pub(super) orig: &'a EpisodeFingerprint,
    pub(super) vectors: Cow<'a, [Vec<f64>]>,
    pub(super) flat_flags: Cow<'a, [bool]>,
    pub(super) orig_inv_half_norms: Vec<f64>,
    centered_inv_half_norms: Option<Vec<f64>>,
}

impl<'a> WorkingFingerprint<'a> {
    #[inline]
    pub(super) fn inv_half_norms(&self) -> &[f64] {
        self.centered_inv_half_norms
            .as_deref()
            .unwrap_or(&self.orig_inv_half_norms)
    }
}

fn compute_temporal_mean(vectors: &[Vec<f64>], flat_flags: &[bool]) -> Option<Vec<f64>> {
    let mut dim = 0usize;
    let mut active_count = 0usize;

    for (v, &flat) in vectors.iter().zip(flat_flags.iter()) {
        if !flat && !v.is_empty() {
            if dim == 0 {
                dim = v.len();
            }
            if v.len() == dim {
                active_count += 1;
            }
        }
    }

    if active_count < BIAS_MIN_ACTIVE_FRAMES || dim == 0 {
        return None;
    }

    let mut mean_vec = vec![0.0_f64; dim];
    for (v, &flat) in vectors.iter().zip(flat_flags.iter()) {
        if !flat && v.len() == dim {
            for (m, &x) in mean_vec.iter_mut().zip(v.iter()) {
                *m += x;
            }
        }
    }
    let inv_active = 1.0 / (active_count as f64);
    for m in &mut mean_vec {
        *m *= inv_active;
    }

    let mean_norm = mean_vec.iter().map(|&x| x * x).sum::<f64>().sqrt();
    (mean_norm > BIAS_NORM_THRESHOLD).then_some(mean_vec)
}

fn center_and_renormalize_vectors(
    vectors: &[Vec<f64>],
    flat_flags: &[bool],
    mean_vec: &[f64],
) -> (Vec<Vec<f64>>, Vec<bool>) {
    let dim = mean_vec.len();
    let mut centered_vecs = Vec::with_capacity(vectors.len());
    let mut centered_flats = Vec::with_capacity(flat_flags.len());

    for (v, &flat) in vectors.iter().zip(flat_flags.iter()) {
        if flat || v.len() != dim {
            centered_vecs.push(vec![0.0; dim]);
            centered_flats.push(true);
            continue;
        }
        let mut res = Vec::with_capacity(dim);
        let mut norm_sq = 0.0_f64;
        for (&x, &m) in v.iter().zip(mean_vec.iter()) {
            let d = x - m;
            norm_sq += d * d;
            res.push(d);
        }
        let res_norm = norm_sq.sqrt();
        if res_norm < RESIDUAL_NORM_FLOOR {
            res.fill(0.0);
            centered_vecs.push(res);
            centered_flats.push(true);
        } else {
            let inv = 1.0 / res_norm;
            for d in &mut res {
                *d *= inv;
            }
            centered_vecs.push(res);
            centered_flats.push(false);
        }
    }

    (centered_vecs, centered_flats)
}

/// Construct a temporal-centered working copy when the episode has enough active frames
/// (`>= 40`) and exhibits a genuine static spatial/spectral bias (`||mean||_2 > 0.15`).
pub(super) fn build_working_fingerprint(fp: &EpisodeFingerprint) -> WorkingFingerprint<'_> {
    let orig_inv_half_norms = compute_inv_half_norms(&fp.vectors, &fp.flat_flags);
    if let Some(mean_vec) = compute_temporal_mean(&fp.vectors, &fp.flat_flags) {
        let (centered_vecs, centered_flats) =
            center_and_renormalize_vectors(&fp.vectors, &fp.flat_flags, &mean_vec);
        let centered_inv_half_norms = compute_inv_half_norms(&centered_vecs, &centered_flats);
        return WorkingFingerprint {
            orig: fp,
            vectors: Cow::Owned(centered_vecs),
            flat_flags: Cow::Owned(centered_flats),
            orig_inv_half_norms,
            centered_inv_half_norms: Some(centered_inv_half_norms),
        };
    }

    WorkingFingerprint {
        orig: fp,
        vectors: Cow::Borrowed(&fp.vectors),
        flat_flags: Cow::Borrowed(&fp.flat_flags),
        orig_inv_half_norms,
        centered_inv_half_norms: None,
    }
}
