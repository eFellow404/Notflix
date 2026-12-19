//! Server-side FFmpeg audio extraction wrappers around `notflix_core::intro_detector`.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use notflix_core::intro_detector::{
    bytes_to_pcm_i16, extract_audio_analysis_from_pcm_inner, AudioAnalysis, EpisodeFingerprint,
    HIGH_RES_AUDIO_SAMPLE_RATE,
};

use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::util::run_command_with_timeout;

const FFMPEG_TIMEOUT: Duration = Duration::from_secs(45);
const TAIL_FFMPEG_TIMEOUT: Duration = Duration::from_secs(15);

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
pub fn extract_audio_analysis(
    file_path: &Path,
    episode_id: &str,
    max_sec: f64,
    step_sec: f64,
) -> Option<AudioAnalysis> {
    extract_audio_analysis_window(file_path, episode_id, 0.0, max_sec, step_sec)
}

/// Extract compact spectral+chroma audio fingerprints via `ffmpeg` at 8 kHz.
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
