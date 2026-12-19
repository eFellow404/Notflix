//! Filesystem directory browsing endpoint with optional media-root jailing.

use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::intelligence::is_video_extension;
use crate::server::auth::AdminScope;
use crate::server::http::{json_no_store, resolve_canonical, run_blocking};
use crate::server::AppState;
use crate::util::{canonicalize_clean, expand_tilde_str, resolve_path};

#[derive(Deserialize, Default)]
pub(in crate::server) struct BrowseQuery {
    path: Option<String>,
}

pub(super) fn ensure_within_jail(path: &Path, jail: Option<&Path>, err_msg: &str) -> Result<()> {
    if let Some(root) = jail {
        if !path.starts_with(root) {
            return Err(NotflixError::Forbidden(err_msg.to_string()));
        }
    }
    Ok(())
}

fn collect_dir_entries(resolved: &Path, jail: Option<&Path>) -> Result<(Vec<Value>, usize)> {
    let read_dir = std::fs::read_dir(resolved).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            NotflixError::Forbidden("Permission denied reading directory".to_string())
        } else {
            NotflixError::Io(e)
        }
    })?;

    let mut dirs_out: Vec<(String, String, PathBuf)> = Vec::new();
    let mut direct_video_count = 0usize;

    for entry in read_dir.flatten() {
        let path = entry.path();
        let Some(name_os) = path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if let Some(root) = jail {
                if !canonicalize_clean(&path).is_ok_and(|c| c.starts_with(root)) {
                    continue;
                }
            }
            let name_owned = name.into_owned();
            dirs_out.push((name_owned.to_lowercase(), name_owned, path));
        } else if meta.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(is_video_extension)
        {
            direct_video_count += 1;
        }
    }

    dirs_out.sort_by(|a, b| a.0.cmp(&b.0));
    let directories = dirs_out
        .into_iter()
        .map(|(_, name, path)| json!({ "name": name, "path": path.to_string_lossy().as_ref() }))
        .collect();
    Ok((directories, direct_video_count))
}

fn browse_directory(target: &Path, media_root: Option<&Path>) -> Result<Value> {
    const JAIL_ERR: &str = "Path is outside the allowed media root";
    let jail = media_root.map(resolve_canonical);

    let resolved = match canonicalize_clean(target) {
        Ok(canon) => canon,
        Err(e) => {
            ensure_within_jail(&resolve_path(target), jail.as_deref(), JAIL_ERR)?;
            return Err(if e.kind() == std::io::ErrorKind::NotFound {
                NotflixError::NotFound(format!("Directory not found: {}", target.display()))
            } else {
                NotflixError::BadRequest(format!("Cannot resolve path: {e}"))
            });
        }
    };

    ensure_within_jail(&resolved, jail.as_deref(), JAIL_ERR)?;
    if !resolved.is_dir() {
        return Err(NotflixError::NotFound(format!(
            "Directory not found: {}",
            resolved.display()
        )));
    }

    let (directories, direct_video_count) = collect_dir_entries(&resolved, jail.as_deref())?;

    let parent = resolved
        .parent()
        .filter(|p| *p != resolved.as_path())
        .filter(|p| match jail.as_deref() {
            Some(root) => resolved.as_path() != root && p.starts_with(root),
            None => true,
        })
        .map(|p| p.to_string_lossy().into_owned());

    Ok(json!({
        "path": resolved.to_string_lossy().as_ref(),
        "parent": parent,
        "directories": directories,
        "direct_video_count": direct_video_count,
    }))
}

pub(in crate::server) async fn handle_fs_browse(
    State(state): State<AppState>,
    _admin: AdminScope,
    Query(query): Query<BrowseQuery>,
) -> Result<Response> {
    let raw_path = query.path.as_deref().unwrap_or_default().trim();
    let media_root = state.server_config.media_root.clone();
    let target = if raw_path.is_empty() {
        media_root
            .clone()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        expand_tilde_str(raw_path)
    };

    let payload = run_blocking(move || browse_directory(&target, media_root.as_deref())).await??;
    Ok(json_no_store(StatusCode::OK, payload))
}
