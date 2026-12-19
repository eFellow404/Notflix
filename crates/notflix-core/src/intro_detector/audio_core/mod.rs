//! Pure-Rust acoustic fingerprinting (24-band FFT + 12-bin Chroma + CMN).

mod fft;

use serde::{Deserialize, Serialize};

use self::fft::{
    accumulate_chroma_bins, accumulate_spectral_bands, chroma_bins_for_rate, fft_plan_for,
    spectral_bins_for_rate,
};
use super::{build_fingerprint_owned, EpisodeFingerprint};

/// Default scan window from the start of each episode (8 minutes covers cold open + intro).
pub const DEFAULT_AUDIO_SCAN_SEC: f64 = 480.0;
/// High-resolution mono sample rate (Hz) used for audio analysis.
pub const HIGH_RES_AUDIO_SAMPLE_RATE: usize = 8000;
/// Default frame step size (seconds) for high-resolution audio fingerprinting.
pub const DEFAULT_AUDIO_STEP_SEC: f64 = 0.5;

const AUDIO_SAMPLE_RATE: usize = 4000;
const MIN_AUDIO_PCM_SEC: usize = 10;
const SUB_WINDOW_SAMPLES_4K: usize = 512;
const SUB_WINDOW_SAMPLES_8K: usize = 1024;
const SILENCE_RMS_THRESHOLD: f64 = 45.0;
const CMN_MIN_ACTIVE_FRAMES: usize = 30;
const NUM_SPECTRAL_BANDS: usize = 24;
const NUM_CHROMA_BINS: usize = 12;
const RMS_STEP_SEC: f64 = 0.1;

/// Result of PCM audio analysis, pairing the normalized fingerprint with
/// a fine-grained 100ms RMS energy envelope for silence-boundary snapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioAnalysis {
    pub fingerprint: EpisodeFingerprint,
    pub rms_envelope: Vec<f64>,
    pub rms_step_sec: f64,
}

#[inline]
fn window_energy_i64(samples: &[i16]) -> i64 {
    samples
        .iter()
        .map(|&s| {
            let v = i64::from(s);
            v * v
        })
        .sum()
}

fn compute_rms_envelope(pcm: &[i16], sample_rate: usize) -> Vec<f64> {
    let chunk_samples = (sample_rate / 10).max(1);
    pcm.chunks(chunk_samples)
        .map(|chunk| {
            let sum_sq: f64 = chunk
                .iter()
                .map(|&s| {
                    let v = f64::from(s);
                    v * v
                })
                .sum();
            (sum_sq / (chunk.len() as f64)).sqrt()
        })
        .collect()
}

/// Convert packed little-endian signed 16-bit PCM bytes into `Vec<i16>`.
pub fn bytes_to_pcm_i16(raw: &[u8]) -> Vec<i16> {
    let usable = raw.len() - (raw.len() % 2);
    raw[..usable]
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect()
}

struct FrameExtractor {
    samples_per_step: usize,
    sub_window: usize,
    fft_plan: std::borrow::Cow<'static, fft::FftPlan>,
    spectral_bins: std::borrow::Cow<'static, [(usize, usize); NUM_SPECTRAL_BANDS]>,
    chroma_bins: Option<std::borrow::Cow<'static, [(usize, usize)]>>,
    inv_chroma_counts: [f64; NUM_CHROMA_BINS],
    dim: usize,
    inv_n: f64,
    total_samples: f64,
    fft_re: Vec<f64>,
    fft_im: Vec<f64>,
    power_buf: Vec<f64>,
}

impl FrameExtractor {
    fn new(sample_rate: usize, step_sec: f64) -> Self {
        let sub_window_cap = if sample_rate >= HIGH_RES_AUDIO_SAMPLE_RATE {
            SUB_WINDOW_SAMPLES_8K
        } else {
            SUB_WINDOW_SAMPLES_4K
        };
        let samples_per_step = ((sample_rate as f64 * step_sec) as usize).max(256);
        let sub_window = samples_per_step.min(sub_window_cap);
        let fft_len = sub_window.next_power_of_two().max(64);
        let fft_plan = fft_plan_for(fft_len, sub_window);
        let spectral_bins = spectral_bins_for_rate(sample_rate, fft_len);
        let chroma_bins = chroma_bins_for_rate(sample_rate, fft_len);
        let dim = if chroma_bins.is_some() {
            NUM_SPECTRAL_BANDS + NUM_CHROMA_BINS
        } else {
            NUM_SPECTRAL_BANDS
        };

        let mut inv_chroma_counts = [0.0_f64; NUM_CHROMA_BINS];
        if let Some(ref c_bins) = chroma_bins {
            let mut counts = [0usize; NUM_CHROMA_BINS];
            for &(pc, _) in c_bins.iter() {
                counts[pc] += 1;
            }
            for pc in 0..NUM_CHROMA_BINS {
                if counts[pc] > 0 {
                    inv_chroma_counts[pc] = 1.0 / ((counts[pc] * 3) as f64);
                }
            }
        }

        Self {
            samples_per_step,
            sub_window,
            fft_plan,
            spectral_bins,
            chroma_bins,
            inv_chroma_counts,
            dim,
            inv_n: 1.0 / (sub_window as f64),
            total_samples: (3 * sub_window) as f64,
            fft_re: vec![0.0_f64; fft_len],
            fft_im: vec![0.0_f64; fft_len],
            power_buf: vec![0.0_f64; fft_len / 2 + 1],
        }
    }

    fn extract_step(&mut self, frame: &[i16]) -> (Vec<f64>, bool) {
        let slack = self.samples_per_step.saturating_sub(self.sub_window);
        let c1 = &frame[..self.sub_window];
        let c2 = &frame[slack / 2..slack / 2 + self.sub_window];
        let c3 = &frame[slack..slack + self.sub_window];

        let energy_sum = window_energy_i64(c1) + window_energy_i64(c2) + window_energy_i64(c3);
        let rms = ((energy_sum as f64) / self.total_samples).sqrt();
        if rms < SILENCE_RMS_THRESHOLD {
            return (vec![0.0; self.dim], true);
        }

        let mut spectral_acc = [0.0_f64; NUM_SPECTRAL_BANDS];
        let mut chroma_sums = [0.0_f64; NUM_CHROMA_BINS];

        for sub in [c1, c2, c3] {
            self.fft_plan.power_spectrum(
                sub,
                &mut self.fft_re,
                &mut self.fft_im,
                &mut self.power_buf,
            );
            accumulate_spectral_bands(
                &self.power_buf,
                &self.spectral_bins,
                self.inv_n,
                &mut spectral_acc,
            );
            if let Some(ref c_bins) = self.chroma_bins {
                accumulate_chroma_bins(&self.power_buf, c_bins, self.inv_n, &mut chroma_sums);
            }
        }

        let mut vec = Vec::with_capacity(self.dim);
        for val in spectral_acc {
            vec.push(val / 3.0);
        }

        if self.chroma_bins.is_some() {
            let mut chroma = [0.0_f64; NUM_CHROMA_BINS];
            for pc in 0..NUM_CHROMA_BINS {
                chroma[pc] = chroma_sums[pc] * self.inv_chroma_counts[pc];
            }
            let chroma_mean = chroma.iter().sum::<f64>() / (NUM_CHROMA_BINS as f64);
            for c in chroma {
                vec.push(c - chroma_mean);
            }
        }

        (vec, false)
    }
}

fn extract_frame_features(
    pcm: &[i16],
    sample_rate: usize,
    step_sec: f64,
) -> (Vec<Vec<f64>>, Vec<bool>, usize) {
    let mut extractor = FrameExtractor::new(sample_rate, step_sec);
    let step_count = pcm.len() / extractor.samples_per_step;
    let mut raw_vectors = Vec::with_capacity(step_count);
    let mut flat_flags = Vec::with_capacity(step_count);

    let mut offset = 0;
    while offset + extractor.samples_per_step <= pcm.len() {
        let frame = &pcm[offset..offset + extractor.samples_per_step];
        let (vec, flat) = extractor.extract_step(frame);
        raw_vectors.push(vec);
        flat_flags.push(flat);
        offset += extractor.samples_per_step;
    }

    (raw_vectors, flat_flags, extractor.dim)
}

fn apply_cmn_in_place(raw_vectors: &mut [Vec<f64>], flat_flags: &[bool], dim: usize) {
    let active_count = flat_flags.iter().filter(|&&f| !f).count();
    if active_count < CMN_MIN_ACTIVE_FRAMES {
        return;
    }

    let mut band_means_buf = [0.0_f64; NUM_SPECTRAL_BANDS + NUM_CHROMA_BINS];
    let band_means = &mut band_means_buf[..dim];
    for (vec, &flat) in raw_vectors.iter().zip(flat_flags.iter()) {
        if !flat {
            for (m, &v) in band_means.iter_mut().zip(vec.iter()) {
                *m += v;
            }
        }
    }
    let inv_active = 1.0 / (active_count as f64);
    for m in band_means.iter_mut() {
        *m *= inv_active;
    }
    for (vec, &flat) in raw_vectors.iter_mut().zip(flat_flags.iter()) {
        if !flat {
            for (v, &m) in vec.iter_mut().zip(band_means.iter()) {
                *v -= m;
            }
        }
    }
}

/// Core PCM analysis routine with configurable RMS envelope computation.
pub fn extract_audio_analysis_from_pcm_inner(
    pcm: &[i16],
    sample_rate: usize,
    episode_id: &str,
    step_sec: f64,
    compute_rms: bool,
) -> Option<AudioAnalysis> {
    if sample_rate == 0
        || !step_sec.is_finite()
        || step_sec <= 0.0
        || pcm.len() < sample_rate.saturating_mul(MIN_AUDIO_PCM_SEC)
    {
        return None;
    }

    let rms_envelope = if compute_rms {
        compute_rms_envelope(pcm, sample_rate)
    } else {
        Vec::new()
    };

    let (mut raw_vectors, flat_flags, dim) = extract_frame_features(pcm, sample_rate, step_sec);
    apply_cmn_in_place(&mut raw_vectors, &flat_flags, dim);

    let fingerprint = build_fingerprint_owned(
        episode_id,
        step_sec,
        raw_vectors,
        flat_flags,
        (pcm.len() as f64) / (sample_rate as f64),
        "audio",
        0.0,
    );

    Some(AudioAnalysis {
        fingerprint,
        rms_envelope,
        rms_step_sec: RMS_STEP_SEC,
    })
}

/// Build an [`AudioAnalysis`] from mono signed 16-bit PCM samples at `sample_rate` Hz.
pub fn extract_audio_analysis_from_pcm(
    pcm: &[i16],
    sample_rate: usize,
    episode_id: &str,
    step_sec: f64,
) -> Option<AudioAnalysis> {
    extract_audio_analysis_from_pcm_inner(pcm, sample_rate, episode_id, step_sec, true)
}

/// Build an audio [`EpisodeFingerprint`] directly from 4 kHz mono signed 16-bit PCM samples.
pub fn extract_audio_fingerprint_from_pcm(
    pcm: &[i16],
    episode_id: &str,
    step_sec: f64,
) -> Option<EpisodeFingerprint> {
    extract_audio_analysis_from_pcm_inner(pcm, AUDIO_SAMPLE_RATE, episode_id, step_sec, false)
        .map(|analysis| analysis.fingerprint)
}
