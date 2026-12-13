//! Show management, episode navigation, poster/export/import, and filesystem browsing endpoints.

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::intelligence::is_video_extension;
use crate::media::{guess_image_mime, invalidate_cached_show_poster, resolve_show_poster};
use crate::storage::{NotflixStore, UserScope, WatchHistoryExport};
use crate::util::{canonicalize_clean, expand_tilde_str, resolve_path};

use super::auth::{AdminScope, AuthScope};
use super::intros;
use super::uploads::resolve_managed_media_subdir;
use super::{
    deserialize_opt_lenient_string, json_no_store, opt_trimmed, parse_json, read_file_or_not_found,
    resolve_canonical, run_blocking, AppState,
};

// ---------------------------------------------------------------------------
// Request DTOs
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
pub(super) struct BrowseQuery {
    path: Option<String>,
}

#[derive(Deserialize, Default)]
pub(super) struct ShowDetailQuery {
    autosync: Option<String>,
}

#[derive(Deserialize, Default)]
struct EmptyReq {}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CreateShowReq {
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    folder_path: Option<String>,
    name: Option<String>,
    media_type: Option<String>,
    visibility: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UpdateShowReq {
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    name: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    visibility: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    media_type: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RescanReq {
    reset_order: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SelectEpisodeReq {
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    episode_id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReorderEpisodeReq {
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    episode_id: Option<String>,
    target_index: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BulkWatchedReq {
    episode_ids: Option<Vec<Value>>,
    watched: Option<bool>,
    reset_position: Option<bool>,
}

// ---------------------------------------------------------------------------
// Filesystem Browser Endpoint
// ---------------------------------------------------------------------------

fn ensure_within_jail(path: &Path, jail: Option<&Path>, err_msg: &str) -> Result<()> {
    if let Some(root) = jail {
        if !path.starts_with(root) {
            return Err(NotflixError::Forbidden(err_msg.to_string()));
        }
    }
    Ok(())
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

    let read_dir = std::fs::read_dir(&resolved).map_err(|e| {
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
            if let Some(ref root) = jail {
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
    let directories: Vec<Value> = dirs_out
        .into_iter()
        .map(|(_, name, path)| json!({ "name": name, "path": path.to_string_lossy().as_ref() }))
        .collect();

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

pub(super) async fn handle_fs_browse(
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

// ---------------------------------------------------------------------------
// Shows Endpoints
// ---------------------------------------------------------------------------

pub(super) async fn handle_list_shows(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
) -> Result<Response> {
    let shows = state.with_store(move |s| s.list_shows_for(&scope)).await?;
    Ok(json_no_store(StatusCode::OK, json!({ "shows": shows })))
}

pub(super) async fn handle_create_show(
    State(state): State<AppState>,
    AdminScope(_scope, maybe_user): AdminScope,
    body: Bytes,
) -> Result<Response> {
    let req: CreateShowReq = parse_json(&body)?;
    let folder_path = opt_trimmed(req.folder_path)
        .ok_or_else(|| NotflixError::BadRequest("folder_path is required".to_string()))?;
    let media_type = opt_trimmed(req.media_type);
    let visibility = opt_trimmed(req.visibility);

    let auth_enabled = state.server_config.auth_enabled;
    let media_root = state.server_config.media_root.clone();
    let owner_id = maybe_user.map(|u| u.id);

    let (show, ll) = state
        .with_store(move |store| {
            if let Some(ref root) = media_root {
                let jail = resolve_canonical(root);
                let resolved = resolve_canonical(&expand_tilde_str(&folder_path));
                ensure_within_jail(
                    &resolved,
                    Some(&jail),
                    "Folder path must be inside the server media root",
                )?;
            }

            if auth_enabled || media_type.is_some() || visibility.is_some() {
                store.add_show_with_meta(
                    &folder_path,
                    req.name.as_deref(),
                    media_type.as_deref().unwrap_or("tv"),
                    owner_id.as_deref(),
                    visibility.as_deref().unwrap_or("shared"),
                    false,
                )
            } else {
                store.add_show(&folder_path, req.name.as_deref())
            }
        })
        .await?;

    if show.media_type != "movie" && ll.len() >= 2 {
        intros::enqueue_background_scan(&state, show.id.clone(), false);
    }
    state.notify_background_processor();

    Ok(json_no_store(
        StatusCode::CREATED,
        json!({ "show": show, "linked_list": ll.to_json() }),
    ))
}

pub(super) async fn handle_get_show(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    Query(query): Query<ShowDetailQuery>,
) -> Result<Response> {
    let autosync = matches!(query.autosync.as_deref(), Some("1" | "true" | "yes"));
    let (show, ll, diff) = state
        .with_store(move |store| {
            if autosync {
                match store.rescan_show_for(&show_id, false, &scope) {
                    Ok(Some((show, ll, diff))) => return Ok((show, ll, Some(diff))),
                    Ok(None) | Err(NotflixError::NotFound(_)) | Err(NotflixError::Forbidden(_)) => {
                    }
                    Err(e) => return Err(e),
                }
            }

            let (show, ll) = store
                .get_show_for(&show_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            Ok((show, ll, None))
        })
        .await?;

    let is_multi_ep_tv = show.media_type != "movie" && ll.len() >= 2;
    let mut notify_bg = false;
    if let Some(ref d) = diff {
        if d.added > 0 {
            if is_multi_ep_tv {
                intros::enqueue_background_scan(&state, show.id.clone(), false);
            }
            notify_bg = true;
        }
    }
    if show.intro_scanned_at.is_none() && is_multi_ep_tv {
        notify_bg = true;
    }
    if notify_bg {
        state.notify_background_processor();
    }

    let payload = match diff {
        Some(d) => json!({
            "show": show,
            "linked_list": ll.to_json(),
            "diff": d,
        }),
        None => json!({
            "show": show,
            "linked_list": ll.to_json(),
        }),
    };

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_rename_show(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: UpdateShowReq = parse_json(&body)?;
    if req.name.is_none() && req.visibility.is_none() && req.media_type.is_none() {
        return Err(NotflixError::BadRequest(
            "At least one of name, visibility, or media_type is required".to_string(),
        ));
    }

    let sid = show_id.clone();
    let (updated, meta_changed, became_tv_multi_ep) = state
        .with_store(move |store| {
            let prev = store.get_show_for(&sid, &scope)?;
            let updated = store
                .update_show_meta_for(
                    &sid,
                    req.name.as_deref(),
                    req.visibility.as_deref(),
                    req.media_type.as_deref(),
                    &scope,
                )?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            let name_changed = prev
                .as_ref()
                .map_or(req.name.is_some(), |(p, _)| p.name != updated.name);
            let media_type_changed = prev.as_ref().map_or(req.media_type.is_some(), |(p, _)| {
                p.media_type != updated.media_type
            });
            let became_tv = prev.as_ref().is_some_and(|(p, ll)| {
                p.media_type == "movie" && updated.media_type == "tv" && ll.len() >= 2
            });
            if name_changed || media_type_changed {
                let db_dir = store.db_dir();
                invalidate_cached_show_poster(&db_dir, &sid);
            }
            Ok((updated, name_changed || media_type_changed, became_tv))
        })
        .await?;

    if meta_changed {
        state.notify_background_processor();
    }
    if became_tv_multi_ep {
        intros::enqueue_background_scan(&state, show_id, false);
    }

    Ok(json_no_store(StatusCode::OK, json!({ "show": updated })))
}

pub(super) async fn handle_delete_show(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
) -> Result<Response> {
    let sid = show_id.clone();
    let deleted_show = state
        .with_store(move |store| {
            let deleted = store
                .delete_show_for(&sid, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            let db_dir = store.db_dir();
            invalidate_cached_show_poster(&db_dir, &sid);
            Ok(deleted)
        })
        .await?;
    state.intro_jobs.remove(&show_id);

    if deleted_show.is_managed_upload {
        if let Some(media_root) = state.server_config.media_root.clone() {
            let folder_path = PathBuf::from(&deleted_show.folder_path);
            let _ = run_blocking(move || {
                if let Some(safe_dir) = resolve_managed_media_subdir(&folder_path, &media_root) {
                    if let Err(err) = std::fs::remove_dir_all(&safe_dir) {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            tracing::warn!(
                                "Failed to remove managed upload directory {}: {err}",
                                safe_dir.display()
                            );
                        }
                    }
                }
            })
            .await;
        }
    }

    Ok(json_no_store(StatusCode::OK, json!({ "deleted": true })))
}

pub(super) async fn handle_rescan_show(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: RescanReq = parse_json(&body)?;
    let reset_order = req.reset_order.unwrap_or(false);
    let (show, ll, diff) = state
        .with_store(move |s| s.rescan_show_for(&show_id, reset_order, &scope))
        .await?
        .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;

    if diff.added > 0 {
        if show.media_type != "movie" && ll.len() >= 2 {
            intros::enqueue_background_scan(&state, show.id.clone(), false);
        }
        state.notify_background_processor();
    }

    Ok(json_no_store(
        StatusCode::OK,
        json!({ "show": show, "linked_list": ll.to_json(), "diff": diff }),
    ))
}

pub(super) async fn handle_next_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let _: EmptyReq = parse_json(&body)?;
    let payload = state
        .with_store(move |store| handle_step(store, &show_id, true, &scope))
        .await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_prev_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let _: EmptyReq = parse_json(&body)?;
    let payload = state
        .with_store(move |store| handle_step(store, &show_id, false, &scope))
        .await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

fn handle_step(
    store: &NotflixStore,
    show_id: &str,
    forward: bool,
    scope: &UserScope,
) -> Result<Value> {
    let boundary_key = if forward { "at_end" } else { "at_start" };
    let res = if forward {
        store.advance_next_for(show_id, scope)?
    } else {
        store.step_prev_for(show_id, scope)?
    };

    let Some((node, ll)) = res else {
        let (_, ll) = store
            .get_show_for(show_id, scope)?
            .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
        return Ok(json!({
            "episode": Value::Null,
            boundary_key: true,
            "linked_list": ll.to_json(),
        }));
    };

    let at_boundary = if forward {
        ll.next_id_of(&node.id).is_none()
    } else {
        ll.prev_id_of(&node.id).is_none()
    };
    let ep_json = ll.node_to_json(&node.id, ll.index_of(&node.id));

    Ok(json!({
        "episode": ep_json,
        boundary_key: at_boundary,
        "linked_list": ll.to_json(),
    }))
}

pub(super) async fn handle_select_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: SelectEpisodeReq = parse_json(&body)?;
    let episode_id = opt_trimmed(req.episode_id)
        .ok_or_else(|| NotflixError::BadRequest("episode_id is required".to_string()))?;

    let payload = state
        .with_store(move |store| {
            let node = store
                .select_episode_for(&show_id, &episode_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show or episode not found".to_string()))?;
            let (_, ll) = store
                .get_show_for(&show_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            let ep_json = ll.node_to_json(&node.id, ll.index_of(&node.id));
            Ok(json!({ "episode": ep_json, "linked_list": ll.to_json() }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_reorder_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: ReorderEpisodeReq = parse_json(&body)?;
    let (Some(episode_id), Some(target_idx)) = (opt_trimmed(req.episode_id), req.target_index)
    else {
        return Err(NotflixError::BadRequest(
            "episode_id and integer target_index are required".to_string(),
        ));
    };

    let ll = state
        .with_store(move |store| {
            store
                .reorder_episode_for(&show_id, &episode_id, target_idx as isize, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show or episode not found".to_string()))
        })
        .await?;
    Ok(json_no_store(
        StatusCode::OK,
        json!({ "linked_list": ll.to_json() }),
    ))
}

pub(super) async fn handle_bulk_watched(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: BulkWatchedReq = parse_json(&body)?;
    let raw_ids = req
        .episode_ids
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            NotflixError::BadRequest("episode_ids must be a non-empty list".to_string())
        })?;
    let episode_ids: Vec<String> = raw_ids
        .into_iter()
        .map(|v| match v {
            Value::String(s) => s,
            other => other.to_string(),
        })
        .collect();
    let watched = req.watched.unwrap_or(true);
    let reset_position = req.reset_position.unwrap_or(false);

    let ll = state
        .with_store(move |store| {
            store
                .set_episodes_watched_for(&show_id, &episode_ids, watched, reset_position, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))
        })
        .await?;
    Ok(json_no_store(
        StatusCode::OK,
        json!({ "linked_list": ll.to_json() }),
    ))
}

// ---------------------------------------------------------------------------
// Show Poster & Watch History Export/Import Endpoints
// ---------------------------------------------------------------------------

pub(super) async fn handle_show_poster(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
) -> Result<Response> {
    let (bytes, mime) = state
        .with_store(move |store| {
            let (show, _) = store
                .get_show_for(&show_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            let db_dir = store.db_dir();
            let poster_path = resolve_show_poster(Path::new(&show.folder_path), &db_dir, &show_id)
                .ok_or_else(|| NotflixError::NotFound("Poster not found".to_string()))?;
            let data = read_file_or_not_found(&poster_path, "Poster not found")?;
            Ok((data, guess_image_mime(&poster_path)))
        })
        .await?;

    Ok(state.cached_binary_response(mime, 3600, bytes))
}

pub(super) async fn handle_export_library(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
) -> Result<Response> {
    let export = state
        .with_store(move |s| s.export_watch_history_for(&scope))
        .await?;
    let mut resp = json_no_store(StatusCode::OK, export);
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"notflix-watch-history.json\""),
    );
    Ok(resp)
}

pub(super) async fn handle_import_library(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    body: Bytes,
) -> Result<Response> {
    let export: WatchHistoryExport = parse_json(&body)?;
    let summary = state
        .with_store(move |s| s.import_watch_history_for(&export, &scope))
        .await?;
    Ok(json_no_store(
        StatusCode::OK,
        json!({ "ok": true, "summary": summary }),
    ))
}
