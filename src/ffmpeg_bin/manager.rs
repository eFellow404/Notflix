//! Thread-safe status tracking and background download orchestration for `ffmpeg`/`ffprobe`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::download::download_tool_binary;
use super::resolve::{
    asset_name_for, auto_ffmpeg_enabled, cleanup_stale_partial_downloads, default_ffmpeg_dir,
    resolve_ffmpeg_in, resolve_ffprobe_in,
};
use super::{DEFAULT_DOWNLOAD_TIMEOUT_SEC, DEFAULT_FFMPEG_BASE_URL, DEFAULT_MIN_BINARY_BYTES};
use crate::util::env_var_trimmed;

/// Current availability and download progress of `ffmpeg` and `ffprobe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegStatus {
    pub status: String,
    pub progress_pct: Option<u8>,
    pub message: String,
    pub ffmpeg_available: bool,
    pub ffprobe_available: bool,
}

fn ready_message(has_ffprobe: bool) -> String {
    if has_ffprobe {
        "ffmpeg and ffprobe are ready.".to_string()
    } else {
        "ffmpeg is ready (ffprobe unavailable).".to_string()
    }
}

fn resolve_base_url(base_url: Option<&str>) -> String {
    let raw = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| env_var_trimmed("NOTFLIX_FFMPEG_BASE_URL"))
        .unwrap_or_else(|| DEFAULT_FFMPEG_BASE_URL.to_string());
    raw.trim_end_matches('/').to_string()
}

/// Thread-safe coordinator tracking `ffmpeg`/`ffprobe` availability and downloads.
#[derive(Debug)]
pub struct FfmpegManager {
    state: Mutex<FfmpegStatus>,
    managed_dir: Option<PathBuf>,
}

impl Default for FfmpegManager {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegManager {
    fn initial_status(has_ffmpeg: bool, has_ffprobe: bool, disabled: bool) -> FfmpegStatus {
        if has_ffmpeg {
            FfmpegStatus {
                status: "ready".to_string(),
                progress_pct: Some(100),
                message: ready_message(has_ffprobe),
                ffmpeg_available: true,
                ffprobe_available: has_ffprobe,
            }
        } else if disabled {
            FfmpegStatus {
                status: "disabled".to_string(),
                progress_pct: None,
                message: "Automatic ffmpeg download is disabled.".to_string(),
                ffmpeg_available: false,
                ffprobe_available: has_ffprobe,
            }
        } else {
            FfmpegStatus {
                status: "unavailable".to_string(),
                progress_pct: None,
                message: "ffmpeg is not installed yet.".to_string(),
                ffmpeg_available: false,
                ffprobe_available: has_ffprobe,
            }
        }
    }

    /// Create a manager using the default managed binary directory.
    pub fn new() -> Self {
        let dir = default_ffmpeg_dir();
        let has_ffmpeg = resolve_ffmpeg_in(&dir).is_some();
        let has_ffprobe = resolve_ffprobe_in(&dir).is_some();
        Self {
            state: Mutex::new(Self::initial_status(has_ffmpeg, has_ffprobe, false)),
            managed_dir: None,
        }
    }

    /// Create a manager with automatic downloading disabled.
    pub fn new_disabled() -> Self {
        let dir = default_ffmpeg_dir();
        let has_ffmpeg = resolve_ffmpeg_in(&dir).is_some();
        let has_ffprobe = resolve_ffprobe_in(&dir).is_some();
        Self {
            state: Mutex::new(Self::initial_status(has_ffmpeg, has_ffprobe, true)),
            managed_dir: None,
        }
    }

    /// Create a manager pinned to an explicit managed binary directory.
    pub fn with_dir(dir: PathBuf) -> Self {
        let has_ffmpeg = resolve_ffmpeg_in(&dir).is_some();
        let has_ffprobe = resolve_ffprobe_in(&dir).is_some();
        Self {
            state: Mutex::new(Self::initial_status(has_ffmpeg, has_ffprobe, false)),
            managed_dir: Some(dir),
        }
    }

    fn effective_dir(&self) -> PathBuf {
        self.managed_dir.clone().unwrap_or_else(default_ffmpeg_dir)
    }

    fn lock_state(&self) -> MutexGuard<'_, FfmpegStatus> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_status(
        &self,
        status: &str,
        progress_pct: Option<u8>,
        message: impl Into<String>,
        ffmpeg_available: bool,
        ffprobe_available: bool,
    ) -> FfmpegStatus {
        let mut state = self.lock_state();
        state.status = status.to_string();
        state.progress_pct = progress_pct;
        state.message = message.into();
        state.ffmpeg_available = ffmpeg_available;
        state.ffprobe_available = ffprobe_available;
        state.clone()
    }

    fn finish_status(&self, has_ffmpeg: bool, has_ffprobe: bool) -> FfmpegStatus {
        let (status, progress_pct, message) = if has_ffmpeg {
            ("ready", Some(100), ready_message(has_ffprobe))
        } else {
            ("unavailable", None, "ffmpeg is unavailable.".to_string())
        };
        self.set_status(status, progress_pct, message, has_ffmpeg, has_ffprobe)
    }

    /// Return the current status snapshot, refreshing live availability when idle.
    pub fn snapshot(&self) -> FfmpegStatus {
        {
            let state = self.lock_state();
            if state.status == "downloading" {
                return state.clone();
            }
        }

        let dir = self.effective_dir();
        let has_ffmpeg = resolve_ffmpeg_in(&dir).is_some();
        let has_ffprobe = resolve_ffprobe_in(&dir).is_some();

        let mut state = self.lock_state();
        if state.status != "downloading" {
            state.ffmpeg_available = has_ffmpeg;
            state.ffprobe_available = has_ffprobe;
            if has_ffmpeg && state.status != "ready" {
                state.status = "ready".to_string();
                state.progress_pct = Some(100);
                state.message = ready_message(has_ffprobe);
            }
        }
        state.clone()
    }

    /// Return `true` only while `ffmpeg` itself is still being downloaded.
    ///
    /// Once `ffmpeg` is available, callers (such as audio intro detection) can proceed
    /// without waiting for the optional `ffprobe` download to complete.
    pub fn is_downloading(&self) -> bool {
        let state = self.lock_state();
        state.status == "downloading" && !state.ffmpeg_available
    }

    /// Return `true` while any managed download (`ffmpeg` or `ffprobe`) is in progress.
    pub fn is_any_downloading(&self) -> bool {
        let state = self.lock_state();
        state.status == "downloading"
    }

    /// Block the current thread in 1-second intervals until any active download finishes
    /// (waiting for `ffprobe` too when `wait_for_ffprobe` is `true`) or `max_wait` elapses,
    /// then return whether `ffmpeg` is available.
    pub fn wait_until_ready(&self, max_wait: Duration, wait_for_ffprobe: bool) -> bool {
        let deadline = Instant::now() + max_wait;
        loop {
            let still_downloading = if wait_for_ffprobe {
                self.is_any_downloading()
            } else {
                self.is_downloading()
            };
            if !still_downloading {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(Duration::from_secs(1)));
        }
        resolve_ffmpeg_in(&self.effective_dir()).is_some()
    }

    /// Transition status to `"downloading"` with 0% progress and the given message.
    pub fn mark_downloading(&self, message: impl Into<String>) {
        let mut state = self.lock_state();
        state.status = "downloading".to_string();
        state.progress_pct = Some(0);
        state.message = message.into();
    }

    fn download_managed_tool(
        &self,
        tool: &str,
        asset: &str,
        base_url: &str,
        dir: &Path,
        os: &str,
        timeout_sec: f64,
    ) -> Result<PathBuf, String> {
        let url = format!("{base_url}/{asset}");
        println!(
            "[ffmpeg] Downloading {tool} ({asset}) into {}...",
            dir.display()
        );
        download_tool_binary(
            tool,
            &url,
            dir,
            os,
            DEFAULT_MIN_BINARY_BYTES,
            timeout_sec,
            |pct| {
                let mut state = self.lock_state();
                state.progress_pct = Some(pct);
            },
        )
    }

    /// Ensure `ffmpeg` (and `ffprobe`) are installed, downloading missing binaries into
    /// `target_dir` (or this manager's directory) from `base_url` / `NOTFLIX_FFMPEG_BASE_URL`.
    pub fn ensure_binaries(
        &self,
        target_dir: Option<&Path>,
        base_url: Option<&str>,
        timeout_sec: f64,
    ) -> FfmpegStatus {
        let dir = target_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| self.effective_dir());
        cleanup_stale_partial_downloads(&dir);

        let mut has_ffmpeg = resolve_ffmpeg_in(&dir).is_some();
        let mut has_ffprobe = resolve_ffprobe_in(&dir).is_some();

        if has_ffmpeg && has_ffprobe {
            return self.finish_status(true, true);
        }

        let effective_base = resolve_base_url(base_url);
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let (Some(ffmpeg_asset), Some(ffprobe_asset)) = (
            asset_name_for("ffmpeg", os, arch),
            asset_name_for("ffprobe", os, arch),
        ) else {
            let (status, progress_pct) = if has_ffmpeg {
                ("ready", Some(100))
            } else {
                ("unavailable", None)
            };
            return self.set_status(
                status,
                progress_pct,
                format!("Automatic ffmpeg download is not supported on {os}-{arch}."),
                has_ffmpeg,
                has_ffprobe,
            );
        };

        let start_msg = if !has_ffmpeg {
            "Downloading ffmpeg..."
        } else {
            "Downloading ffprobe..."
        };
        self.set_status("downloading", Some(0), start_msg, has_ffmpeg, has_ffprobe);

        if !has_ffmpeg {
            match self.download_managed_tool(
                "ffmpeg",
                &ffmpeg_asset,
                &effective_base,
                &dir,
                os,
                timeout_sec,
            ) {
                Ok(path) => {
                    has_ffmpeg = true;
                    self.set_status(
                        "downloading",
                        Some(100),
                        "Installed ffmpeg.",
                        true,
                        has_ffprobe,
                    );
                    println!("[ffmpeg] Installed ffmpeg to {}", path.display());
                }
                Err(err) => {
                    println!(
                        "[ffmpeg] Auto-download skipped ({err}); falling back to chapter/visual detection."
                    );
                    return self.set_status(
                        "unavailable",
                        None,
                        format!("ffmpeg auto-download skipped: {err}"),
                        false,
                        has_ffprobe,
                    );
                }
            }
        }

        if !has_ffprobe {
            self.set_status(
                "downloading",
                Some(0),
                "Downloading ffprobe...",
                has_ffmpeg,
                false,
            );
            match self.download_managed_tool(
                "ffprobe",
                &ffprobe_asset,
                &effective_base,
                &dir,
                os,
                timeout_sec,
            ) {
                Ok(path) => {
                    has_ffprobe = true;
                    println!("[ffmpeg] Installed ffprobe to {}", path.display());
                }
                Err(err) => {
                    println!("[ffmpeg] Optional ffprobe download failed ({err}).");
                }
            }
        }

        self.finish_status(has_ffmpeg, has_ffprobe)
    }
}

/// Create an [`FfmpegManager`] and spawn a background download task when auto-download is enabled
/// and either `ffmpeg` or `ffprobe` is missing.
pub fn init_ffmpeg_manager(no_ffmpeg_download: bool) -> Arc<FfmpegManager> {
    if !auto_ffmpeg_enabled(no_ffmpeg_download) {
        return Arc::new(FfmpegManager::new_disabled());
    }
    let manager = Arc::new(FfmpegManager::new());
    let dir = default_ffmpeg_dir();
    if resolve_ffmpeg_in(&dir).is_none() || resolve_ffprobe_in(&dir).is_none() {
        manager.mark_downloading("Downloading ffmpeg/ffprobe...");
        let bg_ffmpeg = Arc::clone(&manager);
        tokio::task::spawn_blocking(move || {
            let _ = bg_ffmpeg.ensure_binaries(None, None, DEFAULT_DOWNLOAD_TIMEOUT_SEC);
        });
    }
    manager
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_is_downloading_releases_once_ffmpeg_is_available() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manager = FfmpegManager::with_dir(tmp.path().to_path_buf());
        {
            let mut st = manager.lock_state();
            st.status = "downloading".to_string();
            st.ffmpeg_available = false;
            st.ffprobe_available = false;
        }
        assert!(manager.is_downloading());
        assert!(manager.is_any_downloading());

        {
            let mut st = manager.lock_state();
            st.ffmpeg_available = true;
        }
        assert!(!manager.is_downloading());
        assert!(manager.is_any_downloading());

        {
            let mut st = manager.lock_state();
            st.status = "ready".to_string();
        }
        assert!(!manager.is_any_downloading());
    }

    #[test]
    fn manager_wait_until_ready_returns_immediately_when_idle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manager = FfmpegManager::with_dir(tmp.path().to_path_buf());
        {
            let mut st = manager.lock_state();
            st.status = "ready".to_string();
        }
        let start = Instant::now();
        let _ = manager.wait_until_ready(Duration::from_secs(5), true);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
