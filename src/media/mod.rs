//! Media MIME helpers, HTTP 206 byte-range video streaming, audio track probing,
//! on-the-fly ffmpeg remuxing, and local artwork discovery.

mod artwork;
mod poster;
mod preview;
mod probe;
mod streaming;

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::ffmpeg_bin::resolve_ffmpeg;

pub use artwork::{
    find_existing_episode_thumbnail, find_or_generate_episode_thumbnail, find_show_poster,
    guess_image_mime,
};
pub use poster::{
    clean_poster_search_title, ensure_show_poster, find_cached_show_poster,
    invalidate_cached_show_poster, poster_cache_dir, resolve_show_poster, validate_image_magic,
};
pub use preview::{
    compute_storyboard_layout, extract_preview_frame_jpeg, generate_or_load_storyboard,
    load_cached_storyboard, probe_media_duration_sec, StoryboardMeta, STORYBOARD_TILE_HEIGHT,
    STORYBOARD_TILE_WIDTH,
};
pub use probe::{
    is_browser_compatible_audio_codec, parse_ffprobe_audio_streams, probe_audio_tracks, AudioTrack,
};
pub use streaming::{
    content_disposition_attachment, guess_video_mime, parse_range_header, stream_remuxed_download,
    stream_remuxed_video, stream_video_download, stream_video_file,
};

/// 256 KiB chunks for smooth seeking and low memory footprint.
pub const CHUNK_SIZE: usize = 256 * 1024;

/// Return `true` if `ffmpeg` is available (system `PATH` or auto-downloaded).
pub fn detect_ffmpeg() -> bool {
    resolve_ffmpeg().is_some()
}

/// Sanitize an episode ID into a safe filename stem for cache storage.
pub(super) fn sanitize_episode_id(episode_id: &str) -> String {
    let safe: String = episode_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "episode".to_string()
    } else {
        safe
    }
}

/// Return `true` if `bytes` begins with a JPEG SOI marker and has at least 4 bytes.
pub(super) fn is_jpeg_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8
}

/// Return `true` if `path` is a regular file with at least 4 bytes starting with a JPEG SOI marker.
pub(super) fn is_valid_jpeg_file(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() < 4 {
        return false;
    }
    let mut header = [0u8; 4];
    file.read_exact(&mut header).is_ok() && is_jpeg_bytes(&header)
}

/// Return `true` if `path` exists as a non-empty regular file.
pub(super) fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// RAII guard that removes temporary `.part` / `.tmp` files on drop if not yet renamed away.
pub(super) struct TempFileGuard {
    paths: Vec<PathBuf>,
}

impl TempFileGuard {
    pub(super) fn new(paths: Vec<PathBuf>) -> Self {
        Self { paths }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Rename `src` onto `dst`, falling back to remove-and-rename on Windows when `dst` already exists.
pub(super) fn atomic_rename_file(src: &Path, dst: &Path) -> bool {
    #[cfg(windows)]
    {
        std::fs::rename(src, dst).is_ok()
            || (dst.exists()
                && std::fs::remove_file(dst).is_ok()
                && std::fs::rename(src, dst).is_ok())
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst).is_ok()
    }
}
