//! Server-side FFmpeg visual frame fingerprinting (`16x12` RGB24 -> 72-dim YCbCr vectors).

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::{build_fingerprint_owned, EpisodeFingerprint, MIN_STEP_SEC};
use crate::ffmpeg_bin::resolve_ffmpeg;
use crate::util::run_command_with_timeout;

/// Width (pixels) of downscaled RGB24 frames decoded for server-side visual fingerprinting.
pub const VISUAL_WIDTH: usize = 16;
/// Height (pixels) of downscaled RGB24 frames decoded for server-side visual fingerprinting.
pub const VISUAL_HEIGHT: usize = 12;
/// Byte size of one `16x12` packed RGB24 frame.
pub const VISUAL_FRAME_BYTES: usize = VISUAL_WIDTH * VISUAL_HEIGHT * 3;

const MIN_VISUAL_FRAMES: usize = 8;
const MIN_VISUAL_LUMA_STD: f64 = 8.0;
const VISUAL_FFMPEG_TIMEOUT: Duration = Duration::from_secs(45);
const LUMA_BLOCKS_W: usize = VISUAL_WIDTH / 2;
const LUMA_BLOCKS_H: usize = VISUAL_HEIGHT / 2;
const CHROMA_BLOCKS_W: usize = VISUAL_WIDTH / 4;
const CHROMA_BLOCKS_H: usize = VISUAL_HEIGHT / 4;
const CB_OFFSET: usize = LUMA_BLOCKS_W * LUMA_BLOCKS_H;
const CR_OFFSET: usize = CB_OFFSET + CHROMA_BLOCKS_W * CHROMA_BLOCKS_H;
const VISUAL_DIM: usize = CR_OFFSET + CHROMA_BLOCKS_W * CHROMA_BLOCKS_H;
const NUM_PIXELS_F64: f64 = (VISUAL_WIDTH * VISUAL_HEIGHT) as f64;

/// Extract a visual [`EpisodeFingerprint`] from raw `16x12` RGB24 frames.
///
/// Each frame is converted to BT.601 YCbCr, pooled into `8x6` luma (48 dims) plus
/// `4x3` Cb (12 dims) and `4x3` Cr (12 dims) = 72 dimensions, and flagged as flat when
/// frame luma standard deviation is below `8.0`.
pub fn extract_visual_fingerprint_from_rgb24(
    rgb: &[u8],
    episode_id: &str,
    step_sec: f64,
    duration_sec: f64,
    offset_sec: f64,
) -> Option<EpisodeFingerprint> {
    if !step_sec.is_finite() || step_sec <= 0.0 {
        return None;
    }

    let frame_count = rgb.len() / VISUAL_FRAME_BYTES;
    if frame_count < MIN_VISUAL_FRAMES {
        return None;
    }

    let mut raw_vectors = Vec::with_capacity(frame_count);
    let mut flat_flags = Vec::with_capacity(frame_count);

    for frame in rgb.chunks_exact(VISUAL_FRAME_BYTES) {
        let mut vec = vec![0.0_f64; VISUAL_DIM];
        let mut y_sum = 0.0_f64;
        let mut y_sq_sum = 0.0_f64;

        for row in 0..VISUAL_HEIGHT {
            for col in 0..VISUAL_WIDTH {
                let base = (row * VISUAL_WIDTH + col) * 3;
                let r = f64::from(frame[base]);
                let g = f64::from(frame[base + 1]);
                let b = f64::from(frame[base + 2]);

                let y = 0.299 * r + 0.587 * g + 0.114 * b;
                let cb = -0.1687 * r - 0.3313 * g + 0.5 * b;
                let cr = 0.5 * r - 0.4187 * g - 0.0813 * b;

                y_sum += y;
                y_sq_sum += y * y;

                let l_idx = (row / 2) * LUMA_BLOCKS_W + (col / 2);
                vec[l_idx] += y;

                let c_idx = (row / 4) * CHROMA_BLOCKS_W + (col / 4);
                vec[CB_OFFSET + c_idx] += cb;
                vec[CR_OFFSET + c_idx] += cr;
            }
        }

        let y_mean = y_sum / NUM_PIXELS_F64;
        let y_var = (y_sq_sum / NUM_PIXELS_F64 - y_mean * y_mean).max(0.0);
        let is_flat = y_var.sqrt() < MIN_VISUAL_LUMA_STD;

        for v in &mut vec[..CB_OFFSET] {
            *v *= 0.25;
        }
        // Offset Cb/Cr block averages by +128.0 into [0, 255] so neutral colors do not introduce
        // a systematic Y-vs-chroma offset across all frames before L2 normalization.
        for v in &mut vec[CB_OFFSET..] {
            *v = 128.0 + *v * 0.0625;
        }

        raw_vectors.push(vec);
        flat_flags.push(is_flat);
    }

    let effective_dur = if duration_sec.is_finite() && duration_sec > 0.0 {
        duration_sec
    } else {
        (frame_count as f64) * step_sec.max(MIN_STEP_SEC)
    };

    Some(
        build_fingerprint_owned(
            episode_id,
            step_sec,
            raw_vectors,
            flat_flags,
            effective_dur,
            "visual",
            MIN_VISUAL_LUMA_STD,
        )
        .with_offset(offset_sec),
    )
}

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

/// Extract a server-side visual [`EpisodeFingerprint`] from `[start_sec, start_sec + max_sec)`
/// via `ffmpeg`.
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
