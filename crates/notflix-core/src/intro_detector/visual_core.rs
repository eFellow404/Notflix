//! Pure-Rust visual frame fingerprinting (`16x12` RGB24 -> 72-dim YCbCr vectors).

use super::{build_fingerprint_owned, EpisodeFingerprint, MIN_STEP_SEC};

/// Width (pixels) of downscaled RGB24 frames decoded for visual fingerprinting.
pub const VISUAL_WIDTH: usize = 16;
/// Height (pixels) of downscaled RGB24 frames decoded for visual fingerprinting.
pub const VISUAL_HEIGHT: usize = 12;
/// Byte size of one `16x12` packed RGB24 frame.
pub const VISUAL_FRAME_BYTES: usize = VISUAL_WIDTH * VISUAL_HEIGHT * 3;

const MIN_VISUAL_FRAMES: usize = 8;
const MIN_VISUAL_LUMA_STD: f64 = 8.0;
const LUMA_BLOCKS_W: usize = VISUAL_WIDTH / 2;
const LUMA_BLOCKS_H: usize = VISUAL_HEIGHT / 2;
const CHROMA_BLOCKS_W: usize = VISUAL_WIDTH / 4;
const CHROMA_BLOCKS_H: usize = VISUAL_HEIGHT / 4;
const CB_OFFSET: usize = LUMA_BLOCKS_W * LUMA_BLOCKS_H;
const CR_OFFSET: usize = CB_OFFSET + CHROMA_BLOCKS_W * CHROMA_BLOCKS_H;
const VISUAL_DIM: usize = CR_OFFSET + CHROMA_BLOCKS_W * CHROMA_BLOCKS_H;
const NUM_PIXELS_F64: f64 = (VISUAL_WIDTH * VISUAL_HEIGHT) as f64;

/// Extract a visual [`EpisodeFingerprint`] from raw `16x12` RGB24 frames.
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
