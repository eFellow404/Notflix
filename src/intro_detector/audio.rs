//! Optional server-side FFmpeg acoustic fingerprinting (24-band Goertzel + 12-bin Chroma + CMN).

use std::borrow::Cow;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

use super::{build_fingerprint_owned, EpisodeFingerprint};
use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::util::run_command_with_timeout;

/// Default scan window from the start of each episode (8 minutes covers cold open + intro).
pub const DEFAULT_AUDIO_SCAN_SEC: f64 = 480.0;
/// High-resolution mono sample rate (Hz) used for server-side FFmpeg audio analysis.
pub const HIGH_RES_AUDIO_SAMPLE_RATE: usize = 8000;
/// Default frame step size (seconds) for high-resolution server-side audio fingerprinting.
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
const C2_HZ: f64 = 65.406_391_325_149_66;

const GOERTZEL_FREQS_4K: [f64; NUM_SPECTRAL_BANDS] = [
    70.0, 81.0, 94.0, 108.0, 125.0, 145.0, 168.0, 194.0, 224.0, 260.0, 300.0, 348.0, 402.0, 466.0,
    539.0, 624.0, 722.0, 836.0, 968.0, 1120.0, 1296.0, 1500.0, 1700.0, 1920.0,
];
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(45);
const TAIL_FFMPEG_TIMEOUT: Duration = Duration::from_secs(15);

/// Result of server-side PCM audio analysis, pairing the normalized fingerprint with
/// a fine-grained 100ms RMS energy envelope for silence-boundary snapping.
#[derive(Debug, Clone)]
pub struct AudioAnalysis {
    pub fingerprint: EpisodeFingerprint,
    pub rms_envelope: Vec<f64>,
    pub rms_step_sec: f64,
}

static GOERTZEL_COEFFS_4K: LazyLock<[f64; NUM_SPECTRAL_BANDS]> = LazyLock::new(|| {
    let mut coeffs = [0.0; NUM_SPECTRAL_BANDS];
    for (i, &freq) in GOERTZEL_FREQS_4K.iter().enumerate() {
        coeffs[i] = 2.0 * ((2.0 * std::f64::consts::PI * freq) / (AUDIO_SAMPLE_RATE as f64)).cos();
    }
    coeffs
});

static GOERTZEL_COEFFS_8K: LazyLock<[f64; NUM_SPECTRAL_BANDS]> =
    LazyLock::new(|| build_spectral_coeffs(HIGH_RES_AUDIO_SAMPLE_RATE));

static CHROMA_COEFFS_8K: LazyLock<Vec<(usize, f64)>> =
    LazyLock::new(|| build_chroma_coeffs(HIGH_RES_AUDIO_SAMPLE_RATE));

fn build_spectral_coeffs(sample_rate: usize) -> [f64; NUM_SPECTRAL_BANDS] {
    let mut coeffs = [0.0; NUM_SPECTRAL_BANDS];
    let sr = sample_rate as f64;
    let f_min = 70.0_f64;
    let f_max = (0.475 * sr).max(f_min);
    let ratio = f_max / f_min;
    for (i, coeff) in coeffs.iter_mut().enumerate() {
        let freq = f_min * ratio.powf((i as f64) / ((NUM_SPECTRAL_BANDS - 1) as f64));
        *coeff = 2.0 * ((2.0 * std::f64::consts::PI * freq) / sr).cos();
    }
    coeffs
}

fn build_chroma_coeffs(sample_rate: usize) -> Vec<(usize, f64)> {
    let sr = sample_rate as f64;
    let f_max = 0.475 * sr;
    let mut out = Vec::new();
    for semitone in 0usize..96 {
        let freq = C2_HZ * 2.0_f64.powf((semitone as f64) / 12.0);
        if freq >= f_max {
            break;
        }
        let coeff = 2.0 * ((2.0 * std::f64::consts::PI * freq) / sr).cos();
        out.push((semitone % NUM_CHROMA_BINS, coeff));
    }
    out
}

fn spectral_coeffs_for_rate(sample_rate: usize) -> Cow<'static, [f64; NUM_SPECTRAL_BANDS]> {
    if sample_rate == AUDIO_SAMPLE_RATE {
        Cow::Borrowed(&*GOERTZEL_COEFFS_4K)
    } else if sample_rate == HIGH_RES_AUDIO_SAMPLE_RATE {
        Cow::Borrowed(&*GOERTZEL_COEFFS_8K)
    } else {
        Cow::Owned(build_spectral_coeffs(sample_rate))
    }
}

fn chroma_coeffs_for_rate(sample_rate: usize) -> Option<Cow<'static, [(usize, f64)]>> {
    if sample_rate < HIGH_RES_AUDIO_SAMPLE_RATE {
        None
    } else if sample_rate == HIGH_RES_AUDIO_SAMPLE_RATE {
        Some(Cow::Borrowed(CHROMA_COEFFS_8K.as_slice()))
    } else {
        Some(Cow::Owned(build_chroma_coeffs(sample_rate)))
    }
}

/// Compute exact `i64` sum-of-squares over an `i16` sub-window (`3 * 1024 * 2^30 << i64::MAX`).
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

/// Run a single Goertzel resonator over `samples` and return `(power / n).ln_1p()`.
#[inline]
fn goertzel_log_power(samples: &[f64], coeff: f64, inv_n: f64) -> f64 {
    let mut s1 = 0.0_f64;
    let mut s2 = 0.0_f64;
    for &sample in samples {
        let next = sample + coeff * s1 - s2;
        s2 = s1;
        s1 = next;
    }
    let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
    (power * inv_n).ln_1p()
}

/// Run 4 independent Goertzel resonators simultaneously in a single pass over `samples`.
#[inline]
fn goertzel_log_powers_4(samples: &[f64], coeffs: [f64; 4], inv_n: f64) -> [f64; 4] {
    let [c0, c1, c2, c3] = coeffs;
    let (mut s1_0, mut s2_0) = (0.0_f64, 0.0_f64);
    let (mut s1_1, mut s2_1) = (0.0_f64, 0.0_f64);
    let (mut s1_2, mut s2_2) = (0.0_f64, 0.0_f64);
    let (mut s1_3, mut s2_3) = (0.0_f64, 0.0_f64);

    for &x in samples {
        let n0 = x + c0 * s1_0 - s2_0;
        s2_0 = s1_0;
        s1_0 = n0;

        let n1 = x + c1 * s1_1 - s2_1;
        s2_1 = s1_1;
        s1_1 = n1;

        let n2 = x + c2 * s1_2 - s2_2;
        s2_2 = s1_2;
        s1_2 = n2;

        let n3 = x + c3 * s1_3 - s2_3;
        s2_3 = s1_3;
        s1_3 = n3;
    }

    [
        ((s1_0 * s1_0 + s2_0 * s2_0 - c0 * s1_0 * s2_0).max(0.0) * inv_n).ln_1p(),
        ((s1_1 * s1_1 + s2_1 * s2_1 - c1 * s1_1 * s2_1).max(0.0) * inv_n).ln_1p(),
        ((s1_2 * s1_2 + s2_2 * s2_2 - c2 * s1_2 * s2_2).max(0.0) * inv_n).ln_1p(),
        ((s1_3 * s1_3 + s2_3 * s2_3 - c3 * s1_3 * s2_3).max(0.0) * inv_n).ln_1p(),
    ]
}

/// Accumulate 24 log-scaled spectral band energies directly into `acc` using 4-wide Goertzel.
fn accumulate_spectral_bands(
    samples: &[f64],
    coeffs: &[f64; NUM_SPECTRAL_BANDS],
    inv_n: f64,
    acc: &mut [f64; NUM_SPECTRAL_BANDS],
) {
    for (idx, chunk) in coeffs.chunks_exact(4).enumerate() {
        let powers =
            goertzel_log_powers_4(samples, [chunk[0], chunk[1], chunk[2], chunk[3]], inv_n);
        let base = idx * 4;
        acc[base] += powers[0];
        acc[base + 1] += powers[1];
        acc[base + 2] += powers[2];
        acc[base + 3] += powers[3];
    }
}

/// Accumulate 12 pitch-class log-power sums across semitone Goertzel resonators using 4-wide pass.
fn accumulate_chroma_bins(
    samples: &[f64],
    chroma_coeffs: &[(usize, f64)],
    inv_n: f64,
    sums: &mut [f64; NUM_CHROMA_BINS],
) {
    let mut chunks = chroma_coeffs.chunks_exact(4);
    for chunk in &mut chunks {
        let powers = goertzel_log_powers_4(
            samples,
            [chunk[0].1, chunk[1].1, chunk[2].1, chunk[3].1],
            inv_n,
        );
        sums[chunk[0].0] += powers[0];
        sums[chunk[1].0] += powers[1];
        sums[chunk[2].0] += powers[2];
        sums[chunk[3].0] += powers[3];
    }
    for &(pc, coeff) in chunks.remainder() {
        sums[pc] += goertzel_log_power(samples, coeff, inv_n);
    }
}

/// Compute a 100ms RMS energy envelope across the full PCM slice.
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

fn extract_audio_analysis_from_pcm_inner(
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
    let spectral_coeffs = spectral_coeffs_for_rate(sample_rate);
    let chroma_coeffs = chroma_coeffs_for_rate(sample_rate);
    let dim = if chroma_coeffs.is_some() {
        NUM_SPECTRAL_BANDS + NUM_CHROMA_BINS
    } else {
        NUM_SPECTRAL_BANDS
    };

    let mut inv_chroma_counts = [0.0_f64; NUM_CHROMA_BINS];
    if let Some(ref c_coeffs) = chroma_coeffs {
        let mut counts = [0usize; NUM_CHROMA_BINS];
        for &(pc, _) in c_coeffs.iter() {
            counts[pc] += 1;
        }
        for pc in 0..NUM_CHROMA_BINS {
            if counts[pc] > 0 {
                inv_chroma_counts[pc] = 1.0 / ((counts[pc] * 3) as f64);
            }
        }
    }

    let sub_window_cap = if sample_rate >= HIGH_RES_AUDIO_SAMPLE_RATE {
        SUB_WINDOW_SAMPLES_8K
    } else {
        SUB_WINDOW_SAMPLES_4K
    };
    let samples_per_step = ((sample_rate as f64 * step_sec) as usize).max(256);
    let sub_window = samples_per_step.min(sub_window_cap);
    let inv_n = 1.0 / (sub_window as f64);
    let total_samples = (3 * sub_window) as f64;
    let step_count = pcm.len() / samples_per_step;
    let mut raw_vectors = Vec::with_capacity(step_count);
    let mut flat_flags = Vec::with_capacity(step_count);

    let mut work_buf = [0.0_f64; SUB_WINDOW_SAMPLES_8K];

    let mut offset = 0;
    while offset + samples_per_step <= pcm.len() {
        // Sample 3 evenly spaced sub-windows inside each step for crisp spectral stability
        let slack = samples_per_step.saturating_sub(sub_window);
        let c1 = &pcm[offset..offset + sub_window];
        let c2 = &pcm[offset + slack / 2..offset + slack / 2 + sub_window];
        let c3 = &pcm[offset + slack..offset + slack + sub_window];

        let energy_sum = window_energy_i64(c1) + window_energy_i64(c2) + window_energy_i64(c3);
        let rms = ((energy_sum as f64) / total_samples).sqrt();
        if rms < SILENCE_RMS_THRESHOLD {
            raw_vectors.push(vec![0.0; dim]);
            flat_flags.push(true);
            offset += samples_per_step;
            continue;
        }

        let mut spectral_acc = [0.0_f64; NUM_SPECTRAL_BANDS];
        let mut chroma_sums = [0.0_f64; NUM_CHROMA_BINS];
        let buf = &mut work_buf[..sub_window];

        for sub in [c1, c2, c3] {
            for (dst, &s) in buf.iter_mut().zip(sub.iter()) {
                *dst = f64::from(s);
            }
            accumulate_spectral_bands(buf, &spectral_coeffs, inv_n, &mut spectral_acc);
            if let Some(ref c_coeffs) = chroma_coeffs {
                accumulate_chroma_bins(buf, c_coeffs, inv_n, &mut chroma_sums);
            }
        }

        let mut vec = Vec::with_capacity(dim);
        for val in spectral_acc {
            vec.push(val / 3.0);
        }

        if chroma_coeffs.is_some() {
            let mut chroma = [0.0_f64; NUM_CHROMA_BINS];
            for pc in 0..NUM_CHROMA_BINS {
                chroma[pc] = chroma_sums[pc] * inv_chroma_counts[pc];
            }
            let chroma_mean = chroma.iter().sum::<f64>() / (NUM_CHROMA_BINS as f64);
            for c in chroma {
                vec.push(c - chroma_mean);
            }
        }

        raw_vectors.push(vec);
        flat_flags.push(false);
        offset += samples_per_step;
    }

    // Subtract per-band episode average across active frames (CMN) to remove constant 1/f tilt
    let active_count = flat_flags.iter().filter(|&&f| !f).count();
    if active_count >= CMN_MIN_ACTIVE_FRAMES {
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
///
/// - Computes a 100ms `rms_envelope` across the full `pcm` slice.
/// - Computes 24 log-spaced Goertzel spectral bands from 70 Hz up to `0.475 * sample_rate`.
/// - When `sample_rate >= 8000`, appends 12 mean-centered Pitch-Class Chroma bins (`36` dims total);
///   when `sample_rate < 8000`, emits the classic 24 spectral dimensions for full backwards compatibility.
/// - Applies per-episode Cepstral Mean Normalization (CMN) across active frames.
pub fn extract_audio_analysis_from_pcm(
    pcm: &[i16],
    sample_rate: usize,
    episode_id: &str,
    step_sec: f64,
) -> Option<AudioAnalysis> {
    extract_audio_analysis_from_pcm_inner(pcm, sample_rate, episode_id, step_sec, true)
}

/// Build an audio [`EpisodeFingerprint`] directly from 4 kHz mono signed 16-bit PCM samples.
///
/// Uses 24 log-spaced spectral bands on a uniform log-power scale and applies per-episode
/// temporal mean subtraction (Cepstral Mean Normalization) so constant `1/f` speech/room
/// spectral tilt never causes unrelated cold-open audio to match across episodes.
pub fn extract_audio_fingerprint_from_pcm(
    pcm: &[i16],
    episode_id: &str,
    step_sec: f64,
) -> Option<EpisodeFingerprint> {
    extract_audio_analysis_from_pcm_inner(pcm, AUDIO_SAMPLE_RATE, episode_id, step_sec, false)
        .map(|analysis| analysis.fingerprint)
}

/// Decode mono s16le PCM bytes from `file_path` via `ffmpeg` with caller-supplied pre-input args.
fn run_ffmpeg_pcm(
    file_path: &Path,
    pre_input_args: &[&str],
    sample_rate: usize,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let ffmpeg_bin = resolve_ffmpeg()?;
    if !file_path.exists() {
        return None;
    }

    let sample_rate_str = sample_rate.to_string();
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(pre_input_args).arg("-i").arg(file_path).args([
        "-vn",
        "-ac",
        "1",
        "-ar",
        &sample_rate_str,
        "-f",
        "s16le",
        "pipe:1",
    ]);

    let outcome = run_command_with_timeout(&mut cmd, timeout, false);
    if !outcome.success() || outcome.stdout.is_empty() {
        return None;
    }
    Some(outcome.stdout)
}

fn bytes_to_pcm_i16(stdout: &[u8]) -> Vec<i16> {
    let usable = stdout.len() - (stdout.len() % 2);
    stdout[..usable]
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect()
}

fn extract_audio_analysis_inner(
    file_path: &Path,
    episode_id: &str,
    max_sec: f64,
    step_sec: f64,
    compute_rms: bool,
) -> Option<AudioAnalysis> {
    let max_sec_str = (max_sec.max(0.0) as u64).to_string();
    let stdout = run_ffmpeg_pcm(
        file_path,
        &["-v", "error", "-t", &max_sec_str],
        HIGH_RES_AUDIO_SAMPLE_RATE,
        FFMPEG_TIMEOUT,
    )?;

    let pcm = bytes_to_pcm_i16(&stdout);
    drop(stdout);
    extract_audio_analysis_from_pcm_inner(
        &pcm,
        HIGH_RES_AUDIO_SAMPLE_RATE,
        episode_id,
        step_sec,
        compute_rms,
    )
}

/// Extract high-resolution (8 kHz) spectral+chroma audio analysis and 100ms RMS envelope via `ffmpeg`.
///
/// Returns `None` if `ffmpeg` is unavailable, times out, or decoding fails.
pub fn extract_audio_analysis(
    file_path: &Path,
    episode_id: &str,
    max_sec: f64,
    step_sec: f64,
) -> Option<AudioAnalysis> {
    extract_audio_analysis_inner(file_path, episode_id, max_sec, step_sec, true)
}

/// Extract compact spectral+chroma audio fingerprints via `ffmpeg` at 8 kHz.
///
/// Returns `None` if `ffmpeg` is unavailable, times out, or decoding fails.
pub fn extract_audio_fingerprint(
    file_path: &Path,
    episode_id: &str,
    max_sec: f64,
    step_sec: f64,
) -> Option<EpisodeFingerprint> {
    extract_audio_analysis_inner(file_path, episode_id, max_sec, step_sec, false)
        .map(|a| a.fingerprint)
}

/// Extract spectral+chroma audio fingerprints from the trailing `tail_sec` seconds of an episode.
///
/// Decodes mono 8 kHz s16le PCM directly via `ffmpeg -sseof` and records the full episode
/// `duration_sec` on the resulting fingerprint so tail offsets can be mapped back to absolute timestamps.
pub fn extract_tail_audio_fingerprint(
    file_path: &Path,
    episode_id: &str,
    duration_sec: f64,
    tail_sec: f64,
    step_sec: f64,
) -> Option<EpisodeFingerprint> {
    if !tail_sec.is_finite() || tail_sec <= 0.0 {
        return None;
    }

    let sseof_arg = format!("-{tail_sec:.1}");
    let stdout = run_ffmpeg_pcm(
        file_path,
        &["-hide_banner", "-loglevel", "error", "-sseof", &sseof_arg],
        HIGH_RES_AUDIO_SAMPLE_RATE,
        TAIL_FFMPEG_TIMEOUT,
    )?;

    let pcm = bytes_to_pcm_i16(&stdout);
    drop(stdout);
    let mut fp = extract_audio_analysis_from_pcm_inner(
        &pcm,
        HIGH_RES_AUDIO_SAMPLE_RATE,
        episode_id,
        step_sec,
        false,
    )?
    .fingerprint;
    if duration_sec.is_finite() && duration_sec > 0.0 {
        fp.duration_sec = duration_sec;
    }
    Some(fp)
}
