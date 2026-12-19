//! Automatic discovery, validation, and background downloading of `ffmpeg` and `ffprobe`.
//!
//! Resolves user-configured binaries (`NOTFLIX_FFMPEG_PATH` / `NOTFLIX_FFPROBE_PATH`),
//! system `PATH` binaries, and Notflix-managed binaries stored alongside the database
//! (`<db_dir>/bin` or `NOTFLIX_FFMPEG_DIR`).

mod download;
mod manager;
mod resolve;

pub use download::download_tool_binary;
pub use manager::{init_ffmpeg_manager, FfmpegManager, FfmpegStatus};
pub use resolve::{
    asset_name_for, auto_ffmpeg_enabled, binary_filename_for, cleanup_stale_partial_downloads,
    default_ffmpeg_dir, platform_asset_suffix_for, resolve_ffmpeg, resolve_ffmpeg_in,
    resolve_ffprobe, resolve_ffprobe_in, resolve_tool_with, validate_executable_magic_for_os,
};

/// Default GitHub Releases base URL serving static `ffmpeg` and `ffprobe` binaries.
pub const DEFAULT_FFMPEG_BASE_URL: &str =
    "https://github.com/eugeneware/ffmpeg-static/releases/download/b6.1.1";

/// Minimum accepted size for a downloaded `ffmpeg` or `ffprobe` binary (1 MiB).
pub const DEFAULT_MIN_BINARY_BYTES: u64 = 1024 * 1024;

/// Maximum accepted size for a downloaded `ffmpeg` or `ffprobe` binary (200 MiB).
pub const MAX_BINARY_BYTES: u64 = 200 * 1024 * 1024;

/// Default read timeout (in seconds) for binary downloads.
pub const DEFAULT_DOWNLOAD_TIMEOUT_SEC: f64 = 120.0;
