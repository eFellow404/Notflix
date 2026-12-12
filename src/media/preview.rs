//! Live seekbar preview frame extraction and cached storyboard sprite generation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    atomic_rename_file, is_jpeg_bytes, is_valid_jpeg_file, sanitize_episode_id, TempFileGuard,
};
use crate::ffmpeg_bin::{resolve_ffmpeg, resolve_ffprobe};
use crate::util::run_command_with_timeout;

/// Width of each individual frame tile inside a storyboard sprite sheet, in pixels.
pub const STORYBOARD_TILE_WIDTH: u32 = 240;
/// Height of each individual frame tile inside a storyboard sprite sheet, in pixels.
pub const STORYBOARD_TILE_HEIGHT: u32 = 135;

const STORYBOARD_COLS: u32 = 12;
const STORYBOARD_MAX_FRAMES: usize = 240;
const PREVIEW_FRAME_TIMEOUT: Duration = Duration::from_secs(6);
const STORYBOARD_GEN_TIMEOUT: Duration = Duration::from_secs(90);
const PROBE_DURATION_TIMEOUT: Duration = Duration::from_secs(8);

/// Layout and timing metadata describing a generated storyboard sprite sheet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoryboardMeta {
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub interval_sec: f64,
    pub frame_count: usize,
    pub duration_sec: f64,
}

/// Compute an adaptive storyboard grid layout capped at [`STORYBOARD_MAX_FRAMES`].
///
/// Returns `None` if `duration_sec` is non-finite or shorter than 2 seconds.
pub fn compute_storyboard_layout(duration_sec: f64) -> Option<StoryboardMeta> {
    if !duration_sec.is_finite() || duration_sec < 2.0 {
        return None;
    }

    let interval_sec = (duration_sec / (STORYBOARD_MAX_FRAMES as f64 - 1.0))
        .ceil()
        .max(2.0);
    let frame_count =
        ((duration_sec / interval_sec).floor() as usize + 1).clamp(1, STORYBOARD_MAX_FRAMES);
    let cols = STORYBOARD_COLS.min(frame_count as u32).max(1);
    let rows = (frame_count as u32).div_ceil(cols);

    Some(StoryboardMeta {
        width: STORYBOARD_TILE_WIDTH,
        height: STORYBOARD_TILE_HEIGHT,
        cols,
        rows,
        interval_sec,
        frame_count,
        duration_sec,
    })
}

/// Extract a single scaled JPEG preview frame at `timestamp_sec` directly to memory.
pub fn extract_preview_frame_jpeg(video_path: &Path, timestamp_sec: f64) -> Option<Vec<u8>> {
    if !timestamp_sec.is_finite() || timestamp_sec < 0.0 || !video_path.is_file() {
        return None;
    }
    let ffmpeg_bin = resolve_ffmpeg()?;
    let ts_str = format!("{timestamp_sec:.2}");

    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args([
        "-v",
        "error",
        "-noaccurate_seek",
        "-ss",
        &ts_str,
        "-threads",
        "1",
        "-i",
    ])
    .arg(video_path)
    .args([
        "-an",
        "-sn",
        "-dn",
        "-frames:v",
        "1",
        "-vf",
        "scale=320:-2:flags=fast_bilinear",
        "-f",
        "image2pipe",
        "-vcodec",
        "mjpeg",
        "-q:v",
        "6",
        "pipe:1",
    ]);

    let outcome = run_command_with_timeout(&mut cmd, PREVIEW_FRAME_TIMEOUT, false);
    if outcome.success() && is_jpeg_bytes(&outcome.stdout) {
        Some(outcome.stdout)
    } else {
        None
    }
}

/// Probe total media duration in seconds using `ffprobe`.
pub fn probe_media_duration_sec(video_path: &Path) -> Option<f64> {
    if !video_path.is_file() {
        return None;
    }
    let ffprobe_bin = resolve_ffprobe()?;

    let mut cmd = Command::new(ffprobe_bin);
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ])
    .arg(video_path);

    let outcome = run_command_with_timeout(&mut cmd, PROBE_DURATION_TIMEOUT, false);
    if !outcome.success() {
        return None;
    }
    let parsed: f64 = outcome.stdout_lossy_trimmed().parse().ok()?;
    if parsed.is_finite() && parsed > 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn storyboard_paths_for_safe_id(cache_dir: &Path, safe_id: &str) -> (PathBuf, PathBuf, PathBuf) {
    let sprites_dir = cache_dir.join("sprites");
    let jpg_path = sprites_dir.join(format!("{safe_id}.jpg"));
    let json_path = sprites_dir.join(format!("{safe_id}.json"));
    (sprites_dir, jpg_path, json_path)
}

fn load_cached_storyboard_for_safe_id(
    cache_dir: &Path,
    safe_id: &str,
) -> Option<(PathBuf, StoryboardMeta)> {
    let (_, jpg_path, json_path) = storyboard_paths_for_safe_id(cache_dir, safe_id);
    if !is_valid_jpeg_file(&jpg_path) {
        return None;
    }

    let raw_json = fs::read_to_string(&json_path).ok()?;
    let meta: StoryboardMeta = serde_json::from_str(&raw_json).ok()?;
    if meta.width != STORYBOARD_TILE_WIDTH
        || meta.height != STORYBOARD_TILE_HEIGHT
        || meta.frame_count == 0
        || meta.cols == 0
        || meta.rows == 0
        || !meta.interval_sec.is_finite()
        || meta.interval_sec <= 0.0
    {
        return None;
    }

    Some((jpg_path, meta))
}

/// Load a previously generated storyboard sprite JPEG and metadata JSON from `cache_dir`.
pub fn load_cached_storyboard(
    cache_dir: &Path,
    episode_id: &str,
) -> Option<(PathBuf, StoryboardMeta)> {
    let safe_id = sanitize_episode_id(episode_id);
    load_cached_storyboard_for_safe_id(cache_dir, &safe_id)
}

fn try_generate_storyboard_sprite(
    ffmpeg_bin: &Path,
    video_path: &Path,
    out_jpg: &Path,
    filter: &str,
    skip_non_key: bool,
) -> bool {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-v", "error", "-y", "-threads", "0"]);
    if skip_non_key {
        cmd.args(["-skip_frame", "nokey"]);
    }
    cmd.arg("-i")
        .arg(video_path)
        .args([
            "-an",
            "-sn",
            "-dn",
            "-vf",
            filter,
            "-frames:v",
            "1",
            "-q:v",
            "7",
        ])
        .arg(out_jpg);

    let outcome = run_command_with_timeout(&mut cmd, STORYBOARD_GEN_TIMEOUT, false);
    if outcome.success() && is_valid_jpeg_file(out_jpg) {
        true
    } else {
        let _ = fs::remove_file(out_jpg);
        false
    }
}

/// Return a cached storyboard sprite sheet for `episode_id`, or generate and atomically
/// cache one from `video_path` using `ffmpeg`.
pub fn generate_or_load_storyboard(
    video_path: &Path,
    cache_dir: &Path,
    episode_id: &str,
    duration_hint_sec: f64,
) -> Option<(PathBuf, StoryboardMeta)> {
    let safe_id = sanitize_episode_id(episode_id);
    if let Some(cached) = load_cached_storyboard_for_safe_id(cache_dir, &safe_id) {
        return Some(cached);
    }

    if !video_path.is_file() {
        return None;
    }
    let ffmpeg_bin = resolve_ffmpeg()?;

    let duration = if duration_hint_sec.is_finite() && duration_hint_sec >= 2.0 {
        duration_hint_sec
    } else {
        probe_media_duration_sec(video_path)?
    };
    let meta = compute_storyboard_layout(duration)?;

    let (sprites_dir, jpg_path, json_path) = storyboard_paths_for_safe_id(cache_dir, &safe_id);
    fs::create_dir_all(&sprites_dir).ok()?;

    let token = Uuid::new_v4();
    let part_jpg = sprites_dir.join(format!("{safe_id}.{token}.part.jpg"));
    let part_json = sprites_dir.join(format!("{safe_id}.{token}.part.json"));
    let _guard = TempFileGuard::new(vec![part_jpg.clone(), part_json.clone()]);

    let filter = format!(
        "fps=1/{:.0},scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:black,tile={}x{}",
        meta.interval_sec, meta.width, meta.height, meta.width, meta.height, meta.cols, meta.rows
    );

    let generated =
        try_generate_storyboard_sprite(&ffmpeg_bin, video_path, &part_jpg, &filter, true)
            || try_generate_storyboard_sprite(&ffmpeg_bin, video_path, &part_jpg, &filter, false);
    if !generated {
        return None;
    }

    let json_bytes = serde_json::to_vec(&meta).ok()?;
    fs::write(&part_json, json_bytes).ok()?;

    if !atomic_rename_file(&part_jpg, &jpg_path) || !atomic_rename_file(&part_json, &json_path) {
        return load_cached_storyboard_for_safe_id(cache_dir, &safe_id);
    }

    Some((jpg_path, meta))
}
