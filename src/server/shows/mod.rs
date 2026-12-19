//! Show management, episode navigation, poster/export/import, and filesystem browsing endpoints.

mod browse;
mod navigation;

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use crate::error::{NotflixError, Result};
use crate::media::{guess_image_mime, invalidate_cached_show_poster, resolve_show_poster};
use crate::server::auth::{AdminScope, AuthScope};
use crate::server::http::{
    deserialize_opt_lenient_string, json_no_store, opt_trimmed, parse_json, read_file_or_not_found,
    resolve_canonical, run_blocking,
};
use crate::server::intros::maybe_enqueue_intro_scan;
use crate::server::uploads::resolve_managed_media_subdir;
use crate::server::AppState;
use crate::storage::WatchHistoryExport;
use crate::util::expand_tilde_str;

use browse::ensure_within_jail;
pub(in crate::server) use browse::handle_fs_browse;
pub(in crate::server) use navigation::{
    handle_bulk_watched, handle_next_episode, handle_prev_episode, handle_reorder_episode,
    handle_select_episode,
};

#[derive(Deserialize, Default)]
pub(in crate::server) struct ShowDetailQuery {
    autosync: Option<String>,
}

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

pub(in crate::server) async fn handle_list_shows(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
) -> Result<Response> {
    let shows = state.with_store(move |s| s.list_shows_for(&scope)).await?;
    Ok(json_no_store(StatusCode::OK, json!({ "shows": shows })))
}

pub(in crate::server) async fn handle_create_show(
    State(state): State<AppState>,
    AdminScope(maybe_user): AdminScope,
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

    maybe_enqueue_intro_scan(&state, &show, &ll);
    state.notify_background_processor();

    Ok(json_no_store(
        StatusCode::CREATED,
        json!({ "show": show, "linked_list": ll.to_json() }),
    ))
}

pub(in crate::server) async fn handle_get_show(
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
            maybe_enqueue_intro_scan(&state, &show, &ll);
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

pub(in crate::server) async fn handle_rename_show(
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
    let (updated, meta_changed, maybe_scan_ll) = state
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
            let scan_ll = prev.and_then(|(p, ll)| {
                if p.media_type == "movie" && updated.media_type == "tv" {
                    Some(ll)
                } else {
                    None
                }
            });
            if name_changed || media_type_changed {
                let db_dir = store.db_dir();
                invalidate_cached_show_poster(&db_dir, &sid);
            }
            Ok((updated, name_changed || media_type_changed, scan_ll))
        })
        .await?;

    if meta_changed {
        state.notify_background_processor();
    }
    if let Some(ll) = maybe_scan_ll {
        maybe_enqueue_intro_scan(&state, &updated, &ll);
    }

    Ok(json_no_store(StatusCode::OK, json!({ "show": updated })))
}

pub(in crate::server) async fn handle_delete_show(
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

pub(in crate::server) async fn handle_rescan_show(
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
        maybe_enqueue_intro_scan(&state, &show, &ll);
        state.notify_background_processor();
    }

    Ok(json_no_store(
        StatusCode::OK,
        json!({ "show": show, "linked_list": ll.to_json(), "diff": diff }),
    ))
}

pub(in crate::server) async fn handle_show_poster(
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

pub(in crate::server) async fn handle_export_library(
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

pub(in crate::server) async fn handle_import_library(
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
