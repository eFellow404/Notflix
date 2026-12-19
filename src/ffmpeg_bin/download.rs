//! Streaming HTTP download, magic-byte validation, and atomic placement of managed binaries.

use std::fs::{self, File};
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::resolve::{binary_filename_for, validate_executable_magic_for_os};
use super::{DEFAULT_DOWNLOAD_TIMEOUT_SEC, MAX_BINARY_BYTES};
#[cfg(unix)]
use crate::util::set_executable_permissions;
use crate::util::{build_http_agent, clamp_timeout_secs, http_user_agent};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_CHUNK_BYTES: usize = 65_536;
const MIN_DOWNLOAD_TIMEOUT_SEC: f64 = 5.0;
const MAX_DOWNLOAD_TIMEOUT_SEC: f64 = 600.0;

static PART_COUNTER: AtomicU64 = AtomicU64::new(0);

/// RAII guard that removes a staged temporary download file on drop unless disarmed.
struct TempFileGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl<'a> TempFileGuard<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(self.path);
        }
    }
}

fn fetch_binary_response(
    tool: &str,
    url: &str,
    timeout_sec: f64,
) -> Result<(ureq::Response, Option<u64>), String> {
    let read_timeout = clamp_timeout_secs(
        timeout_sec,
        MIN_DOWNLOAD_TIMEOUT_SEC,
        MAX_DOWNLOAD_TIMEOUT_SEC,
        DEFAULT_DOWNLOAD_TIMEOUT_SEC,
    );
    let agent = build_http_agent(HTTP_CONNECT_TIMEOUT, read_timeout);
    let user_agent = http_user_agent();

    let response = agent
        .get(url)
        .set("User-Agent", &user_agent)
        .call()
        .map_err(|err| match err {
            ureq::Error::Status(code, _) => format!("HTTP {code} while downloading {tool}"),
            ureq::Error::Transport(transport) => {
                format!("Network error while downloading {tool}: {transport}")
            }
        })?;

    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("Unexpected HTTP status {status} for {tool}"));
    }

    let content_length = response
        .header("Content-Length")
        .and_then(|value| value.trim().parse::<u64>().ok());

    if let Some(len) = content_length.filter(|&len| len > MAX_BINARY_BYTES) {
        return Err(format!(
            "Refusing to download {tool}: Content-Length ({len} bytes) exceeds {} MiB limit",
            MAX_BINARY_BYTES / (1024 * 1024)
        ));
    }

    Ok((response, content_length))
}

fn stream_and_validate_to_file<F>(
    tool: &str,
    response: ureq::Response,
    content_length: Option<u64>,
    temp_path: &Path,
    os: &str,
    min_bytes: u64,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(u8),
{
    let file = File::create(temp_path).map_err(|err| {
        format!(
            "Failed to create temporary file {}: {err}",
            temp_path.display()
        )
    })?;
    let mut writer = BufWriter::new(file);
    let mut reader = response.into_reader();

    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let mut magic = [0u8; 4];
    let mut magic_len: usize = 0;
    let mut magic_checked = false;
    let mut total_bytes: u64 = 0;
    let mut last_pct: Option<u8> = None;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("Failed while reading {tool} download: {err}")),
        };

        if magic_len < 4 {
            let copy_len = (4 - magic_len).min(n);
            magic[magic_len..magic_len + copy_len].copy_from_slice(&buf[..copy_len]);
            magic_len += copy_len;
        }

        if !magic_checked && magic_len >= 4 {
            if !validate_executable_magic_for_os(&magic[..magic_len], os) {
                return Err(
                    "Downloaded file is not a valid executable for this platform".to_string(),
                );
            }
            magic_checked = true;
        }

        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > MAX_BINARY_BYTES {
            return Err(format!(
                "Downloaded {tool} binary exceeds {} MiB safety limit",
                MAX_BINARY_BYTES / (1024 * 1024)
            ));
        }

        writer
            .write_all(&buf[..n])
            .map_err(|err| format!("Failed writing temporary file for {tool}: {err}"))?;

        if let Some(expected) = content_length.filter(|&expected| expected > 0) {
            let pct = ((u128::from(total_bytes) * 100) / u128::from(expected)).min(100) as u8;
            if last_pct != Some(pct) {
                last_pct = Some(pct);
                on_progress(pct);
            }
        }
    }

    if !magic_checked && !validate_executable_magic_for_os(&magic[..magic_len], os) {
        return Err("Downloaded file is not a valid executable for this platform".to_string());
    }

    writer
        .flush()
        .map_err(|err| format!("Failed to flush temporary file for {tool}: {err}"))?;

    // Drop the buffered file handle before chmodding or renaming (required on Windows).
    drop(writer);

    if total_bytes < min_bytes {
        return Err(format!(
            "Downloaded {tool} binary is too small ({total_bytes} bytes < {min_bytes} bytes minimum)"
        ));
    }

    Ok(())
}

fn finalize_downloaded_binary(
    tool: &str,
    temp_path: &Path,
    final_path: &Path,
) -> Result<(), String> {
    #[cfg(unix)]
    set_executable_permissions(temp_path)
        .map_err(|err| format!("Failed to set executable permissions on {tool}: {err}"))?;

    #[cfg(windows)]
    {
        if let Err(err) = fs::remove_file(final_path) {
            if err.kind() != ErrorKind::NotFound {
                return Err(format!(
                    "Failed to replace existing {tool} binary at {}: {err}",
                    final_path.display()
                ));
            }
        }
    }

    fs::rename(temp_path, final_path).map_err(|err| {
        format!(
            "Failed to move downloaded {tool} into place at {}: {err}",
            final_path.display()
        )
    })
}

/// Stream a binary from `url` to a temporary file in `target_dir`, validate its executable
/// header and size bounds, mark executable on Unix, and atomically rename into place.
pub fn download_tool_binary<F>(
    tool: &str,
    url: &str,
    target_dir: &Path,
    os: &str,
    min_bytes: u64,
    timeout_sec: f64,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u8),
{
    fs::create_dir_all(target_dir).map_err(|err| {
        format!(
            "Failed to create binary directory {}: {err}",
            target_dir.display()
        )
    })?;

    let (response, content_length) = fetch_binary_response(tool, url, timeout_sec)?;

    let final_name = binary_filename_for(tool, os);
    let final_path = target_dir.join(&final_name);
    let seq = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = target_dir.join(format!("{final_name}.part.{}.{seq}", std::process::id()));
    let mut temp_guard = TempFileGuard::new(&temp_path);

    stream_and_validate_to_file(
        tool,
        response,
        content_length,
        &temp_path,
        os,
        min_bytes,
        &mut on_progress,
    )?;
    finalize_downloaded_binary(tool, &temp_path, &final_path)?;
    temp_guard.disarm();

    Ok(final_path)
}
