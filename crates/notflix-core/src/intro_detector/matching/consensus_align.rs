//! Stage 2a: Pairwise anchor core selection and reference-to-core alignment.

use super::pairwise::{find_best_shared_segment, DiagonalScratch, PairMatch};
use super::{
    collect_active_vectors, dot, pick_preferred_phase, Phase, PhaseAccumulators,
    WorkingFingerprint, FLAT_SIM, STEP_TOLERANCE_SEC,
};

pub(super) struct AnchorCandidate {
    pub(super) ref_idx: usize,
    pub(super) start: usize,
    pub(super) end: usize,
    total_score: f64,
    support: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct AlignedRef {
    pub(super) ref_idx: usize,
    pub(super) offset: isize,
    pub(super) phase: Phase,
}

struct CoreAlignment {
    offset: isize,
    phase: Phase,
    mean_sim: f64,
    matched_ratio: f64,
    matched_mean: f64,
}

fn best_phase_alignment(
    acc: &PhaseAccumulators,
    phase: Phase,
    offset_min: isize,
    num_active: usize,
    min_matched_frames: usize,
) -> Option<(f64, CoreAlignment)> {
    let mut best: Option<(f64, CoreAlignment)> = None;
    for oi in 0..acc.compared.len() {
        let comp = acc.compared[oi];
        if comp > 0 && acc.matched[oi] >= min_matched_frames {
            let ratio = (acc.matched[oi] as f64) / (num_active as f64);
            let mean_sim = acc.sim_sum[oi] / (comp as f64);
            let matched_mean = acc.matched_sum[oi] / (acc.matched[oi] as f64);
            let score = ratio * mean_sim;
            if !best.as_ref().is_some_and(|b| score <= b.0) {
                best = Some((
                    score,
                    CoreAlignment {
                        offset: offset_min + oi as isize,
                        phase,
                        mean_sim,
                        matched_ratio: ratio,
                        matched_mean,
                    },
                ));
            }
        }
    }
    best
}

fn correlate_core_offsets(
    active_core: &[(usize, &[f64])],
    active_ep: &[(usize, &[f64])],
    n: usize,
    inv_half_norms: &[f64],
    offset_min: isize,
    num_offsets: usize,
    match_thresh: f64,
) -> (PhaseAccumulators, PhaseAccumulators) {
    let mut ex = PhaseAccumulators::new(num_offsets);
    let mut hs = PhaseAccumulators::new(num_offsets);
    let mut dots = vec![FLAT_SIM; n];

    for &(k, cv) in active_core {
        dots.fill(FLAT_SIM);
        for &(j, ev) in active_ep {
            if cv.len() == ev.len() {
                dots[j] = dot(cv, ev);
            }
        }

        let k_isize = k as isize;
        let oi_start = (0isize - k_isize - offset_min).max(0) as usize;
        let oi_end_ex = ((n as isize) - k_isize - offset_min).min(num_offsets as isize);
        if oi_end_ex <= oi_start as isize {
            continue;
        }
        let oi_end = oi_end_ex as usize;

        for oi in oi_start..oi_end {
            let j = (offset_min + oi as isize + k_isize) as usize;
            let s = dots[j];
            if s > FLAT_SIM {
                ex.record(oi, s, match_thresh);
            }
            if j + 1 < n {
                let inv = inv_half_norms[j];
                if inv > 0.0 {
                    let s1 = dots[j + 1];
                    if s > FLAT_SIM && s1 > FLAT_SIM {
                        let sh = (s + s1) * inv;
                        hs.record(oi, sh, match_thresh);
                    }
                }
            }
        }
    }

    (ex, hs)
}

/// Align one reference episode's working vectors against the anchor core `[core_start..core_end)`
/// using exact and global half-step correlation (zero ±1 halo, supporting partial/negative offsets
/// so episodes without a recap still align cleanly to a recap+intro anchor core).
fn align_ref_to_core(
    ep_wf: &WorkingFingerprint<'_>,
    core_vecs: &[Vec<f64>],
    core_flats: &[bool],
    min_frames: usize,
    sim_threshold: f64,
) -> Option<CoreAlignment> {
    let n = ep_wf.vectors.len();
    let core_len = core_vecs.len();
    let min_overlap = min_frames.min(core_len);
    if n < min_overlap || core_len == 0 {
        return None;
    }

    let active_core = collect_active_vectors(core_vecs, core_flats);
    let num_active = active_core.len();
    if num_active < (((core_len as f64) * 0.4) as usize).max(3) {
        return None;
    }

    let active_ep = collect_active_vectors(&ep_wf.vectors, &ep_wf.flat_flags);
    if active_ep.is_empty() {
        return None;
    }

    let offset_min = -((core_len - min_overlap) as isize);
    let offset_max = (n - min_overlap) as isize;
    let num_offsets = (offset_max - offset_min + 1) as usize;
    let match_thresh = sim_threshold - 0.04;

    let (ex, hs) = correlate_core_offsets(
        &active_core,
        &active_ep,
        n,
        ep_wf.inv_half_norms(),
        offset_min,
        num_offsets,
        match_thresh,
    );

    let min_matched_frames = ((min_overlap as f64) * 0.60).ceil() as usize;
    let best_ex = best_phase_alignment(
        &ex,
        Phase::Exact,
        offset_min,
        num_active,
        min_matched_frames,
    );
    let best_hs = best_phase_alignment(
        &hs,
        Phase::HalfStep,
        offset_min,
        num_active,
        min_matched_frames,
    );

    pick_preferred_phase(best_ex, best_hs)
}

/// Run Stage 1 5-second block discovery across every reference pair, reusing scratch buffers.
pub(super) fn collect_pair_matches(
    working_refs: &[WorkingFingerprint<'_>],
    min_intro_sec: f64,
    max_intro_sec: f64,
    sim_threshold: f64,
) -> Vec<((usize, usize), PairMatch)> {
    let mut pair_matches = Vec::new();
    let mut grid_scratch = Vec::new();
    let mut diag_scratch = DiagonalScratch::default();

    for i in 0..working_refs.len() {
        for j in (i + 1)..working_refs.len() {
            if let Some(m) = find_best_shared_segment(
                &working_refs[i],
                &working_refs[j],
                min_intro_sec,
                max_intro_sec,
                sim_threshold,
                &mut grid_scratch,
                &mut diag_scratch,
            ) {
                pair_matches.push(((i, j), m));
            }
        }
    }

    pair_matches
}

/// Cluster overlapping pairwise spans on each reference episode to pick the anchor core
/// with highest multi-episode support and cumulative quality score.
pub(super) fn select_anchor_core(
    pair_matches: &[((usize, usize), PairMatch)],
) -> Option<AnchorCandidate> {
    if pair_matches.is_empty() {
        return None;
    }

    let mut candidates: Vec<AnchorCandidate> = Vec::with_capacity(pair_matches.len() * 2);
    for &((i, j), m) in pair_matches {
        for (ep_idx, s, e) in [(i, m.start_a, m.end_a), (j, m.start_b, m.end_b)] {
            let mut support = 1usize;
            let mut total_score = m.score;
            for &((u, v), other) in pair_matches {
                if (u, v) == (i, j) {
                    continue;
                }
                let other_span = if u == ep_idx {
                    Some((other.start_a, other.end_a))
                } else if v == ep_idx {
                    Some((other.start_b, other.end_b))
                } else {
                    None
                };
                if let Some((o_start, o_end)) = other_span {
                    let ov = e.min(o_end).saturating_sub(s.max(o_start));
                    let union = e.max(o_end) - s.min(o_start);
                    if union > 0 && (ov as f64) / (union as f64) >= 0.5 {
                        support += 1;
                        total_score += other.score;
                    }
                }
            }
            candidates.push(AnchorCandidate {
                ref_idx: ep_idx,
                start: s,
                end: e,
                total_score,
                support,
            });
        }
    }

    candidates.sort_by(|a, b| {
        b.support
            .cmp(&a.support)
            .then_with(|| b.total_score.total_cmp(&a.total_score))
    });
    candidates.into_iter().next()
}

/// Align all reference episodes against the winning anchor core.
pub(super) fn align_references_to_core(
    working_refs: &[WorkingFingerprint<'_>],
    anchor: &AnchorCandidate,
    step: f64,
    min_frames: usize,
    sim_threshold: f64,
) -> Vec<AlignedRef> {
    let anchor_wf = &working_refs[anchor.ref_idx];
    let core_vecs = &anchor_wf.vectors[anchor.start..anchor.end];
    let core_flats = &anchor_wf.flat_flags[anchor.start..anchor.end];

    let mut aligned_refs = Vec::with_capacity(working_refs.len());
    aligned_refs.push(AlignedRef {
        ref_idx: anchor.ref_idx,
        offset: anchor.start as isize,
        phase: Phase::Exact,
    });

    for (r_idx, wf) in working_refs.iter().enumerate() {
        if r_idx == anchor.ref_idx {
            continue;
        }
        if (wf.orig.step_sec - step).abs() > STEP_TOLERANCE_SEC {
            continue;
        }
        let Some(aln) = align_ref_to_core(wf, core_vecs, core_flats, min_frames, sim_threshold)
        else {
            continue;
        };
        let accepted = (aln.matched_ratio >= 0.55 && aln.mean_sim >= sim_threshold - 0.04)
            || (aln.matched_ratio >= 0.45 && aln.matched_mean >= sim_threshold);
        if accepted {
            aligned_refs.push(AlignedRef {
                ref_idx: r_idx,
                offset: aln.offset,
                phase: aln.phase,
            });
        }
    }

    aligned_refs
}
