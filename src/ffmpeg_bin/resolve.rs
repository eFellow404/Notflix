//! Platform asset naming, executable resolution, magic-byte validation, and `.part` cleanup.

use std::fs;
use std::path::{Path, PathBuf};

use crate::storage::default_db_path;
use crate::util::{
    env_var_trimmed, parse_env_flag_enabled, resolve_path,
    validate_executable_magic_for_os as util_validate_magic,
};

/// Return the upstream release asset suffix for the given `(os, arch)` pair.
pub fn platform_asset_suffix_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("windows", "x86_64") => Some("win32-x64"),
        _ => None,
    }
}

/// Return the upstream release asset filename for `tool` on the given `(os, arch)` pair.
pub fn asset_name_for(tool: &str, os: &str, arch: &str) -> Option<String> {
    platform_asset_suffix_for(os, arch).map(|suffix| format!("{tool}-{suffix}"))
}

/// Return the local executable filename for `tool` on `os`.
pub fn binary_filename_for(tool: &str, os: &str) -> String {
    if os == "windows" {
        format!("{tool}.exe")
    } else {
        tool.to_string()
    }
}

/// Validate executable header magic bytes for the specified target OS (`"linux"`, `"windows"`, `"macos"`).
pub fn validate_executable_magic_for_os(bytes: &[u8], os: &str) -> bool {
    util_validate_magic(bytes, os)
}

fn auto_ffmpeg_enabled_from_env(cli_disabled: bool, env_value: Option<&str>) -> bool {
    !cli_disabled && parse_env_flag_enabled(env_value)
}

/// Return whether automatic `ffmpeg`/`ffprobe` downloading is enabled.
pub fn auto_ffmpeg_enabled(cli_disabled: bool) -> bool {
    let env_value = std::env::var("NOTFLIX_AUTO_FFMPEG").ok();
    auto_ffmpeg_enabled_from_env(cli_disabled, env_value.as_deref())
}

/// Resolve the managed directory where Notflix stores downloaded `ffmpeg`/`ffprobe` binaries.
pub fn default_ffmpeg_dir() -> PathBuf {
    if let Some(env_dir) = env_var_trimmed("NOTFLIX_FFMPEG_DIR") {
        return resolve_path(Path::new(&env_dir));
    }
    default_db_path()
        .parent()
        .map(|p| p.join("bin"))
        .unwrap_or_else(|| PathBuf::from("bin"))
}

/// Resolve a tool executable using explicit env override, `PATH` lookup, and managed directory fallback.
pub fn resolve_tool_with(
    env_path: Option<&Path>,
    path_lookup: Option<PathBuf>,
    managed_dir: &Path,
    tool: &str,
) -> Option<PathBuf> {
    if let Some(p) = env_path.filter(|p| p.is_file()) {
        return Some(p.to_path_buf());
    }
    if let Some(p) = path_lookup.filter(|p| p.is_file()) {
        return Some(p);
    }
    let managed = managed_dir.join(binary_filename_for(tool, std::env::consts::OS));
    if managed.is_file() {
        return Some(managed);
    }
    None
}

fn env_override_path(var_name: &str) -> Option<PathBuf> {
    env_var_trimmed(var_name).map(|val| resolve_path(Path::new(&val)))
}

/// Resolve `ffmpeg` checking `NOTFLIX_FFMPEG_PATH`, `PATH`, and `managed_dir`.
pub fn resolve_ffmpeg_in(managed_dir: &Path) -> Option<PathBuf> {
    let env_path = env_override_path("NOTFLIX_FFMPEG_PATH");
    let path_lookup = which::which("ffmpeg").ok();
    resolve_tool_with(env_path.as_deref(), path_lookup, managed_dir, "ffmpeg")
}

/// Resolve `ffprobe` checking `NOTFLIX_FFPROBE_PATH`, `PATH`, and `managed_dir`.
pub fn resolve_ffprobe_in(managed_dir: &Path) -> Option<PathBuf> {
    let env_path = env_override_path("NOTFLIX_FFPROBE_PATH");
    let path_lookup = which::which("ffprobe").ok();
    resolve_tool_with(env_path.as_deref(), path_lookup, managed_dir, "ffprobe")
}

/// Resolve `ffmpeg` using the default managed directory.
pub fn resolve_ffmpeg() -> Option<PathBuf> {
    resolve_ffmpeg_in(&default_ffmpeg_dir())
}

/// Resolve `ffprobe` using the default managed directory.
pub fn resolve_ffprobe() -> Option<PathBuf> {
    resolve_ffprobe_in(&default_ffmpeg_dir())
}

/// Best-effort removal of stale `*.part.*` temporary downloads in `dir`.
pub fn cleanup_stale_partial_downloads(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().contains(".part.") {
            let path = entry.path();
            if path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_ffmpeg_env_parsing_respects_cli_and_falsey_values() {
        assert!(!auto_ffmpeg_enabled_from_env(true, None));
        assert!(!auto_ffmpeg_enabled_from_env(true, Some("1")));
        assert!(auto_ffmpeg_enabled_from_env(false, None));
        assert!(auto_ffmpeg_enabled_from_env(false, Some("1")));
        assert!(auto_ffmpeg_enabled_from_env(false, Some("true")));
        for disabled in ["0", "false", "FALSE", " no ", "Off"] {
            assert!(!auto_ffmpeg_enabled_from_env(false, Some(disabled)));
        }
    }
}
