//! Optional server-side FFmpeg acoustic fingerprinting (24-band FFT + 12-bin Chroma + CMN).

use std::borrow::Cow;
use std::f64::consts::PI;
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

const SPECTRAL_FREQS_4K: [f64; NUM_SPECTRAL_BANDS] = [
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

struct FftPlan {
    n: usize,
    sub_window: usize,
    bit_rev: Vec<usize>,
    stage_twiddles: Vec<Vec<(f64, f64)>>,
    hann: Vec<f64>,
}

impl FftPlan {
    fn new(fft_len: usize, sub_window: usize) -> Self {
        let n = fft_len.max(2).next_power_of_two();
        let bits = n.trailing_zeros() as usize;
        let bit_rev = (0..n)
            .map(|i| i.reverse_bits() >> (usize::BITS as usize - bits))
            .collect();

        let mut stage_twiddles = Vec::with_capacity(bits);
        for stage in 0..bits {
            let half = 1usize << stage;
            let len = half << 1;
            let twiddles = (0..half)
                .map(|k| {
                    let angle = -2.0 * PI * (k as f64) / (len as f64);
                    (angle.cos(), angle.sin())
                })
                .collect();
            stage_twiddles.push(twiddles);
        }

        let win_len = sub_window.min(n);
        let hann = if win_len <= 1 {
            vec![1.0; win_len]
        } else {
            let denom = (win_len - 1) as f64;
            (0..win_len)
                .map(|i| 0.5 * (1.0 - ((2.0 * PI * (i as f64)) / denom).cos()))
                .collect()
        };

        Self {
            n,
            sub_window: win_len,
            bit_rev,
            stage_twiddles,
            hann,
        }
    }

    fn power_spectrum(
        &self,
        samples: &[i16],
        re: &mut [f64],
        im: &mut [f64],
        power_out: &mut [f64],
    ) {
        let copy_len = samples.len().min(self.sub_window);
        for i in 0..copy_len {
            re[i] = f64::from(samples[i]) * self.hann[i];
        }
        re[copy_len..self.n].fill(0.0);
        im[..self.n].fill(0.0);

        for (i, &j) in self.bit_rev.iter().enumerate() {
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }

        for (stage_idx, twiddles) in self.stage_twiddles.iter().enumerate() {
            let half = 1usize << stage_idx;
            let step = half << 1;
            for start in (0..self.n).step_by(step) {
                for (k, &(wr, wi)) in twiddles.iter().enumerate() {
                    let i0 = start + k;
                    let i1 = i0 + half;
                    let tr = re[i1] * wr - im[i1] * wi;
                    let ti = re[i1] * wi + im[i1] * wr;
                    let u_r = re[i0];
                    let u_i = im[i0];
                    re[i0] = u_r + tr;
                    im[i0] = u_i + ti;
                    re[i1] = u_r - tr;
                    im[i1] = u_i - ti;
                }
            }
        }

        let half_n = self.n / 2;
        for (dst, (&r, &im_v)) in power_out[..=half_n]
            .iter_mut()
            .zip(re[..=half_n].iter().zip(im[..=half_n].iter()))
        {
            *dst = r * r + im_v * im_v;
        }
    }
}

static FFT_PLAN_512: LazyLock<FftPlan> =
    LazyLock::new(|| FftPlan::new(SUB_WINDOW_SAMPLES_4K, SUB_WINDOW_SAMPLES_4K));

static FFT_PLAN_1024: LazyLock<FftPlan> =
    LazyLock::new(|| FftPlan::new(SUB_WINDOW_SAMPLES_8K, SUB_WINDOW_SAMPLES_8K));

static SPECTRAL_BINS_4K: LazyLock<[(usize, usize); NUM_SPECTRAL_BANDS]> =
    LazyLock::new(|| build_spectral_bins(AUDIO_SAMPLE_RATE, SUB_WINDOW_SAMPLES_4K));

static SPECTRAL_BINS_8K: LazyLock<[(usize, usize); NUM_SPECTRAL_BANDS]> =
    LazyLock::new(|| build_spectral_bins(HIGH_RES_AUDIO_SAMPLE_RATE, SUB_WINDOW_SAMPLES_8K));

static CHROMA_BINS_8K: LazyLock<Vec<(usize, usize)>> =
    LazyLock::new(|| build_chroma_bins(HIGH_RES_AUDIO_SAMPLE_RATE, SUB_WINDOW_SAMPLES_8K));

fn build_spectral_centers(sample_rate: usize) -> [f64; NUM_SPECTRAL_BANDS] {
    if sample_rate == AUDIO_SAMPLE_RATE {
        return SPECTRAL_FREQS_4K;
    }
    let mut centers = [0.0; NUM_SPECTRAL_BANDS];
    let sr = sample_rate as f64;
    let f_min = 70.0_f64;
    let f_max = (0.475 * sr).max(f_min);
    let ratio = f_max / f_min;
    for (i, freq) in centers.iter_mut().enumerate() {
        *freq = f_min * ratio.powf((i as f64) / ((NUM_SPECTRAL_BANDS - 1) as f64));
    }
    centers
}

fn build_spectral_bins(sample_rate: usize, fft_len: usize) -> [(usize, usize); NUM_SPECTRAL_BANDS] {
    let centers = build_spectral_centers(sample_rate);
    let df = (sample_rate as f64) / (fft_len as f64);
    let max_bin = (fft_len / 2).saturating_sub(1).max(1);
    let mut bins = [(1usize, 1usize); NUM_SPECTRAL_BANDS];

    for b in 0..NUM_SPECTRAL_BANDS {
        let lower_hz = if b == 0 {
            centers[0] / (centers[1] / centers[0]).sqrt()
        } else {
            (centers[b - 1] * centers[b]).sqrt()
        };
        let upper_hz = if b + 1 == NUM_SPECTRAL_BANDS {
            centers[b] * (centers[b] / centers[b - 1]).sqrt()
        } else {
            (centers[b] * centers[b + 1]).sqrt()
        };

        let center_bin = ((centers[b] / df).round() as usize).clamp(1, max_bin);
        let lo = ((lower_hz / df).round() as usize)
            .clamp(1, max_bin)
            .min(center_bin);
        let hi = ((upper_hz / df).round() as usize)
            .clamp(1, max_bin)
            .max(center_bin);
        bins[b] = (lo, hi);
    }

    bins
}

fn build_chroma_bins(sample_rate: usize, fft_len: usize) -> Vec<(usize, usize)> {
    let sr = sample_rate as f64;
    let f_max = 0.475 * sr;
    let max_bin = (fft_len / 2).saturating_sub(1).max(1);
    let mut out = Vec::new();
    for semitone in 0usize..96 {
        let freq = C2_HZ * 2.0_f64.powf((semitone as f64) / 12.0);
        if freq >= f_max {
            break;
        }
        let bin = ((freq * (fft_len as f64)) / sr).round() as usize;
        out.push((semitone % NUM_CHROMA_BINS, bin.clamp(1, max_bin)));
    }
    out
}

fn fft_plan_for(fft_len: usize, sub_window: usize) -> Cow<'static, FftPlan> {
    if fft_len == SUB_WINDOW_SAMPLES_4K && sub_window == SUB_WINDOW_SAMPLES_4K {
        Cow::Borrowed(&*FFT_PLAN_512)
    } else if fft_len == SUB_WINDOW_SAMPLES_8K && sub_window == SUB_WINDOW_SAMPLES_8K {
        Cow::Borrowed(&*FFT_PLAN_1024)
    } else {
        Cow::Owned(FftPlan::new(fft_len, sub_window))
    }
}

impl Clone for FftPlan {
    fn clone(&self) -> Self {
        Self {
            n: self.n,
            sub_window: self.sub_window,
            bit_rev: self.bit_rev.clone(),
            stage_twiddles: self.stage_twiddles.clone(),
            hann: self.hann.clone(),
        }
    }
}

fn spectral_bins_for_rate(
    sample_rate: usize,
    fft_len: usize,
) -> Cow<'static, [(usize, usize); NUM_SPECTRAL_BANDS]> {
    if sample_rate == AUDIO_SAMPLE_RATE && fft_len == SUB_WINDOW_SAMPLES_4K {
        Cow::Borrowed(&*SPECTRAL_BINS_4K)
    } else if sample_rate == HIGH_RES_AUDIO_SAMPLE_RATE && fft_len == SUB_WINDOW_SAMPLES_8K {
        Cow::Borrowed(&*SPECTRAL_BINS_8K)
    } else {
        Cow::Owned(build_spectral_bins(sample_rate, fft_len))
    }
}

fn chroma_bins_for_rate(
    sample_rate: usize,
    fft_len: usize,
) -> Option<Cow<'static, [(usize, usize)]>> {
    if sample_rate < HIGH_RES_AUDIO_SAMPLE_RATE {
        None
    } else if sample_rate == HIGH_RES_AUDIO_SAMPLE_RATE && fft_len == SUB_WINDOW_SAMPLES_8K {
        Some(Cow::Borrowed(CHROMA_BINS_8K.as_slice()))
    } else {
        Some(Cow::Owned(build_chroma_bins(sample_rate, fft_len)))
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

/// Accumulate 24 log-scaled spectral band energies from an FFT power spectrum.
fn accumulate_spectral_bands(
    power: &[f64],
    bins: &[(usize, usize); NUM_SPECTRAL_BANDS],
    inv_n: f64,
    acc: &mut [f64; NUM_SPECTRAL_BANDS],
) {
    for (b, &(lo, hi)) in bins.iter().enumerate() {
        let mut sum = 0.0_f64;
        for &p in &power[lo..=hi] {
            sum += p;
        }
        let avg_power = sum / ((hi - lo + 1) as f64);
        acc[b] += (avg_power * inv_n).ln_1p();
    }
}

/// Accumulate 12 pitch-class log-power sums from an FFT power spectrum.
fn accumulate_chroma_bins(
    power: &[f64],
    chroma_bins: &[(usize, usize)],
    inv_n: f64,
    sums: &mut [f64; NUM_CHROMA_BINS],
) {
    for &(pc, bin) in chroma_bins {
        sums[pc] += (power[bin] * inv_n).ln_1p();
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

    let inv_n = 1.0 / (sub_window as f64);
    let total_samples = (3 * sub_window) as f64;
    let step_count = pcm.len() / samples_per_step;
    let mut raw_vectors = Vec::with_capacity(step_count);
    let mut flat_flags = Vec::with_capacity(step_count);

    let mut fft_re = vec![0.0_f64; fft_len];
    let mut fft_im = vec![0.0_f64; fft_len];
    let mut power_buf = vec![0.0_f64; fft_len / 2 + 1];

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

        for sub in [c1, c2, c3] {
            fft_plan.power_spectrum(sub, &mut fft_re, &mut fft_im, &mut power_buf);
            accumulate_spectral_bands(&power_buf, &spectral_bins, inv_n, &mut spectral_acc);
            if let Some(ref c_bins) = chroma_bins {
                accumulate_chroma_bins(&power_buf, c_bins, inv_n, &mut chroma_sums);
            }
        }

        let mut vec = Vec::with_capacity(dim);
        for val in spectral_acc {
            vec.push(val / 3.0);
        }

        if chroma_bins.is_some() {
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
/// - Computes 24 log-spaced FFT spectral bands from 70 Hz up to `0.475 * sample_rate`.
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

/// Decode mono s16le PCM bytes from `file_path` via single-threaded `ffmpeg`.
fn run_ffmpeg_pcm(
    file_path: &Path,
    pre_input_args: &[&str],
    post_input_args: &[&str],
    sample_rate: usize,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let ffmpeg_bin = resolve_ffmpeg()?;
    if !file_path.exists() {
        return None;
    }

    let sample_rate_str = sample_rate.to_string();
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(pre_input_args)
        .args(["-threads", "1", "-i"])
        .arg(file_path)
        .args(post_input_args)
        .args([
            "-vn",
            "-sn",
            "-dn",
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
    start_sec: f64,
    max_sec: f64,
    step_sec: f64,
    compute_rms: bool,
) -> Option<AudioAnalysis> {
    if !max_sec.is_finite() || max_sec <= 0.0 {
        return None;
    }
    let clamped_start = if start_sec.is_finite() && start_sec > 0.0 {
        start_sec
    } else {
        0.0
    };
    let max_sec_str = format!("{max_sec:.3}");
    let start_sec_str = format!("{clamped_start:.3}");
    let stdout = if clamped_start > 0.0 {
        run_ffmpeg_pcm(
            file_path,
            &["-v", "error", "-ss", &start_sec_str],
            &["-t", &max_sec_str],
            HIGH_RES_AUDIO_SAMPLE_RATE,
            FFMPEG_TIMEOUT,
        )?
    } else {
        run_ffmpeg_pcm(
            file_path,
            &["-v", "error"],
            &["-t", &max_sec_str],
            HIGH_RES_AUDIO_SAMPLE_RATE,
            FFMPEG_TIMEOUT,
        )?
    };

    let pcm = bytes_to_pcm_i16(&stdout);
    drop(stdout);
    let mut analysis = extract_audio_analysis_from_pcm_inner(
        &pcm,
        HIGH_RES_AUDIO_SAMPLE_RATE,
        episode_id,
        step_sec,
        compute_rms,
    )?;
    if clamped_start > 0.0 {
        analysis.fingerprint = analysis.fingerprint.with_offset(clamped_start);
    }
    Some(analysis)
}

/// Extract high-resolution (8 kHz) spectral+chroma audio analysis and 100ms RMS envelope for
/// `[start_sec, start_sec + max_sec)` via single-threaded `ffmpeg`.
pub fn extract_audio_analysis_window(
    file_path: &Path,
    episode_id: &str,
    start_sec: f64,
    max_sec: f64,
    step_sec: f64,
) -> Option<AudioAnalysis> {
    extract_audio_analysis_inner(file_path, episode_id, start_sec, max_sec, step_sec, true)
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
    extract_audio_analysis_window(file_path, episode_id, 0.0, max_sec, step_sec)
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
    extract_audio_analysis_inner(file_path, episode_id, 0.0, max_sec, step_sec, false)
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
        &[],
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
