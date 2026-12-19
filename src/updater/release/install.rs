//! Streaming GitHub Release binary download, magic validation, and atomic executable swap.

use std::io::{Read, Write};
use std::path::Path;

use crate::updater::backup::run_pre_update_backup;
use crate::updater::{UpdateResult, DEFAULT_FETCH_TIMEOUT_SEC};
use crate::util::{build_http_agent, clamp_timeout_secs, http_user_agent, utc_now};

use super::{
    append_file_suffix, inspect_release_from_url, is_transient_http_status, release_latest_api_url,
    release_result_base, validate_binary_magic,
};

/// Maximum allowed download size for a release binary (128 MiB).
const MAX_RELEASE_BINARY_BYTES: u64 = 128 * 1024 * 1024;

/// Streaming buffer size used while writing release binaries to disk (64 KiB).
const STREAM_CHUNK_BYTES: usize = 65_536;

fn fetch_release_binary_response(
    download_url: &str,
    timeout_sec: f64,
) -> std::result::Result<ureq::Response, (&'static str, String)> {
    let connect_timeout = clamp_timeout_secs(timeout_sec, 1.0, 60.0, DEFAULT_FETCH_TIMEOUT_SEC);
    let read_timeout = clamp_timeout_secs(timeout_sec, 30.0, 120.0, 30.0);
    let agent = build_http_agent(connect_timeout, read_timeout);
    let user_agent = http_user_agent();

    let resp = match agent
        .get(download_url)
        .set("User-Agent", &user_agent)
        .set("Accept", "application/octet-stream")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Transport(_)) => {
            return Err((
                "offline",
                "Offline or failed to download release binary.".to_string(),
            ));
        }
        Err(ureq::Error::Status(code, _)) => {
            let status = if is_transient_http_status(code) {
                "offline"
            } else {
                "error"
            };
            return Err((
                status,
                format!("Release binary download failed (HTTP {code})."),
            ));
        }
    };

    if let Some(content_len) = resp
        .header("Content-Length")
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        if content_len > MAX_RELEASE_BINARY_BYTES {
            return Err((
                "error",
                "Downloaded release binary exceeds 128 MiB safety limit.".to_string(),
            ));
        }
    }

    Ok(resp)
}

fn write_and_validate_release_stream(
    resp: ureq::Response,
    staged: &Path,
) -> std::result::Result<(), (&'static str, String)> {
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(staged).map_err(|err| {
        (
            "error",
            format!("Failed to write staged release binary: {err}"),
        )
    })?;

    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut header = [0u8; 4];
    let mut header_len = 0usize;
    let mut magic_checked = false;
    let mut total_bytes = 0u64;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err((
                    "offline",
                    format!("Failed while downloading release binary: {err}"),
                ));
            }
        };

        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > MAX_RELEASE_BINARY_BYTES {
            return Err((
                "error",
                "Downloaded release binary exceeds 128 MiB safety limit.".to_string(),
            ));
        }

        let chunk = &buf[..n];
        if !magic_checked {
            let take = (4 - header_len).min(chunk.len());
            header[header_len..header_len + take].copy_from_slice(&chunk[..take]);
            header_len += take;
            if header_len == 4 {
                if !validate_binary_magic(&header) {
                    return Err((
                        "error",
                        "Downloaded release binary failed integrity check.".to_string(),
                    ));
                }
                magic_checked = true;
            }
        }

        file.write_all(chunk).map_err(|err| {
            (
                "error",
                format!("Failed to write staged release binary: {err}"),
            )
        })?;
    }

    if !magic_checked {
        return Err((
            "error",
            "Downloaded release binary failed integrity check.".to_string(),
        ));
    }

    file.flush().map_err(|err| {
        (
            "error",
            format!("Failed to write staged release binary: {err}"),
        )
    })?;
    Ok(())
}

fn stream_release_binary_to_staged(
    download_url: &str,
    staged: &Path,
    timeout_sec: f64,
) -> std::result::Result<(), (&'static str, String)> {
    let resp = fetch_release_binary_response(download_url, timeout_sec)?;
    let write_res = write_and_validate_release_stream(resp, staged);
    if write_res.is_err() {
        let _ = std::fs::remove_file(staged);
    }
    write_res
}

fn install_staged_executable(staged: &Path, target_exe: &Path) -> std::result::Result<(), String> {
    #[cfg(unix)]
    {
        if let Err(err) = crate::util::set_executable_permissions(staged) {
            let _ = std::fs::remove_file(staged);
            return Err(format!(
                "Failed to set executable permissions on updated binary: {err}"
            ));
        }
        if let Err(err) = std::fs::rename(staged, target_exe) {
            let _ = std::fs::remove_file(staged);
            return Err(format!(
                "Failed to replace executable with updated binary: {err}"
            ));
        }
    }

    #[cfg(windows)]
    {
        let old_path = append_file_suffix(target_exe, ".old");
        let _ = std::fs::remove_file(&old_path);
        let moved_existing = if target_exe.exists() {
            if let Err(err) = std::fs::rename(target_exe, &old_path) {
                let _ = std::fs::remove_file(staged);
                return Err(format!("Failed to move running executable aside: {err}"));
            }
            true
        } else {
            false
        };

        if let Err(err) = std::fs::rename(staged, target_exe) {
            if moved_existing {
                let _ = std::fs::rename(&old_path, target_exe);
            }
            let _ = std::fs::remove_file(staged);
            return Err(format!("Failed to install updated executable: {err}"));
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        if let Err(err) = std::fs::rename(staged, target_exe) {
            let _ = std::fs::remove_file(staged);
            return Err(format!(
                "Failed to replace executable with updated binary: {err}"
            ));
        }
    }

    Ok(())
}

/// Download and atomically install a GitHub Release binary to `target_exe`, backing up `db_path` first.
pub fn apply_release_update_to_path(
    api_url: &str,
    target_exe: &Path,
    current_sha: &str,
    db_path: Option<&Path>,
    timeout_sec: f64,
) -> UpdateResult {
    let (resolved, check_res) = match inspect_release_from_url(api_url, current_sha, timeout_sec) {
        Ok(pair) => pair,
        Err(res) => return *res,
    };

    let backup_str = match run_pre_update_backup(db_path, "release", &check_res) {
        Ok(path) => path,
        Err(res) => return *res,
    };

    let make_err = |status: &str, msg: String, backup: Option<String>| -> UpdateResult {
        let mut res = UpdateResult::from_check(status, msg, utc_now(), &check_res);
        res.backup_path = backup;
        res
    };

    let staged = append_file_suffix(target_exe, ".new");
    if let Err((status, msg)) =
        stream_release_binary_to_staged(&resolved.download_url, &staged, timeout_sec)
    {
        return make_err(status, msg, backup_str);
    }

    if let Err(msg) = install_staged_executable(&staged, target_exe) {
        return make_err("error", msg, backup_str);
    }

    let local = (!current_sha.trim().is_empty()).then(|| current_sha.trim().to_string());
    let mut res = UpdateResult::base(
        "updated",
        format!(
            "Updated to {}. Restart Notflix to run the new version.",
            resolved.tag_name
        ),
        utc_now(),
    )
    .with_local_sha(local.clone())
    .with_old_sha(local)
    .with_branch_remote(
        Some("release".to_string()),
        Some("github-releases".to_string()),
    );
    res.remote_sha = Some(resolved.tag_name);
    res.remote_short_sha = resolved.remote_short_sha;
    res.updated = true;
    res.restart_required = true;
    res.backup_path = backup_str;
    res
}

/// Download and install the latest GitHub Release binary for the running Notflix executable.
pub fn apply_release_update(
    repo_slug: &str,
    db_path: Option<&Path>,
    timeout_sec: f64,
) -> UpdateResult {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            return release_result_base(
                "error",
                format!("Could not determine current executable path: {err}"),
                crate::BUILD_SHA,
            );
        }
    };
    let api_url = release_latest_api_url(repo_slug);
    apply_release_update_to_path(&api_url, &exe, crate::BUILD_SHA, db_path, timeout_sec)
}
