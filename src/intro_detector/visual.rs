//! Server-side FFmpeg visual frame extraction wrappers around `notflix_core::intro_detector`.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use notflix_core::intro_detector::{
    extract_visual_fingerprint_from_rgb24, EpisodeFingerprint, MIN_STEP_SEC, VISUAL_FRAME_BYTES,
    VISUAL_HEIGHT, VISUAL_WIDTH,
};

use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::util::run_command_with_timeout;

const MIN_VISUAL_FRAMES: usize = 8;
const VISUAL_FFMPEG_TIMEOUT: Duration = Duration::from_secs(45);

fn run_ffmpeg_rgb24_mode(
    file_path: &Path,
    pre_input_args: &[&str],
    post_input_args: &[&str],
    step_sec: f64,
    skip_non_key: bool,
) -> Option<Vec<u8>> {
    let ffmpeg_bin = resolve_ffmpeg()?;
    if !file_path.exists() || !step_sec.is_finite() || step_sec <= 0.0 {
        return None;
    }

    let fps = 1.0 / step_sec.max(MIN_STEP_SEC);
    let vf_arg = format!("fps={fps:.6},scale={VISUAL_WIDTH}:{VISUAL_HEIGHT}:flags=fast_bilinear");

    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(pre_input_args).args(["-threads", "1"]);
    if skip_non_key {
        cmd.args(["-skip_frame", "nokey"]);
    }
    cmd.arg("-i").arg(file_path).args(post_input_args).args([
        "-an", "-sn", "-dn", "-vf", &vf_arg, "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
    ]);

    let outcome = run_command_with_timeout(&mut cmd, VISUAL_FFMPEG_TIMEOUT, false);
    if !outcome.success() || outcome.stdout.is_empty() {
        return None;
    }
    Some(outcome.stdout)
}

fn run_ffmpeg_rgb24(
    file_path: &Path,
    pre_input_args: &[&str],
    post_input_args: &[&str],
    step_sec: f64,
) -> Option<Vec<u8>> {
    if let Some(bytes) =
        run_ffmpeg_rgb24_mode(file_path, pre_input_args, post_input_args, step_sec, true)
    {
        if bytes.len() >= MIN_VISUAL_FRAMES * VISUAL_FRAME_BYTES {
            return Some(bytes);
        }
    }
    run_ffmpeg_rgb24_mode(file_path, pre_input_args, post_input_args, step_sec, false)
}

/// Extract a server-side visual [`EpisodeFingerprint`] from `[start_sec, start_sec + max_sec)`.
pub fn extract_visual_fingerprint(
    file_path: &Path,
    episode_id: &str,
    start_sec: f64,
    max_sec: f64,
    step_sec: f64,
    duration_sec: f64,
) -> Option<EpisodeFingerprint> {
    if !max_sec.is_finite() || max_sec <= 0.0 {
        return None;
    }

    let clamped_start = if start_sec.is_finite() && start_sec > 0.0 {
        start_sec
    } else {
        0.0
    };
    let max_sec_str = format!("{max_sec:.3}");
    let rgb = if clamped_start > 0.0 {
        let start_sec_str = format!("{clamped_start:.3}");
        run_ffmpeg_rgb24(
            file_path,
            &["-v", "error", "-ss", &start_sec_str],
            &["-t", &max_sec_str],
            step_sec,
        )?
    } else {
        run_ffmpeg_rgb24(file_path, &["-v", "error"], &["-t", &max_sec_str], step_sec)?
    };

    extract_visual_fingerprint_from_rgb24(&rgb, episode_id, step_sec, duration_sec, clamped_start)
}

/// Extract a tail visual [`EpisodeFingerprint`] covering the last `tail_sec` seconds via `ffmpeg -sseof`.
pub fn extract_tail_visual_fingerprint(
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
    let rgb = run_ffmpeg_rgb24(
        file_path,
        &["-v", "error", "-sseof", &sseof_arg],
        &[],
        step_sec,
    )?;
    extract_visual_fingerprint_from_rgb24(&rgb, episode_id, step_sec, duration_sec, 0.0)
}
