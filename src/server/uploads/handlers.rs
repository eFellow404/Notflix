//! HTTP handlers for plaintext chunked media uploads.

use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::intelligence::scan_and_order_folder;
use crate::linked_list::LinkedListJson;
use crate::server::http::{json_no_store, opt_trimmed, parse_json, resolve_canonical};
use crate::server::intros::maybe_enqueue_intro_scan;
use crate::server::upload_common::{
    check_disk_and_quota, move_file_atomic, write_body_chunk_to_part, CHUNK_SIZE_BYTES,
};
use crate::server::AppState;
use crate::storage::{
    validate_media_type, validate_visibility, NotflixStore, ShowSummary, UploadSessionRecord,
    UserScope,
};
use crate::util::{canonicalize_clean, utc_now};

use super::paths::{
    remove_empty_managed_dir, resolve_upload_destination, sanitize_relative_path, validate_batch_id,
};
use super::{UploadAuth, UploadBatchInfo};

const MAX_UPLOAD_FILE_BYTES: u64 = 50 * 1024 * 1024 * 1024; // 50 GiB

fn load_owned_session(
    store: &NotflixStore,
    upload_id: &str,
    user_id: &str,
    admin_scope: Option<&UserScope>,
    forbidden_msg: &str,
) -> Result<UploadSessionRecord> {
    let session = store
        .get_upload_session(upload_id)?
        .ok_or_else(|| NotflixError::NotFound("Upload session not found".to_string()))?;
    let allowed = session.user_id == user_id || admin_scope.is_some_and(UserScope::is_admin);
    if !allowed {
        return Err(NotflixError::Forbidden(forbidden_msg.to_string()));
    }
    Ok(session)
}

fn rescan_uploaded_show(
    state: &AppState,
    show_id: &str,
    scope: &UserScope,
) -> Result<(Option<ShowSummary>, LinkedListJson)> {
    let (_, ll, _) = state
        .store
        .rescan_show_for(show_id, false, scope)?
        .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
    let summary = state.store.get_show_summary_for(show_id, scope)?;
    if let Some(ref sum) = summary {
        maybe_enqueue_intro_scan(state, &sum.show, &ll);
    }
    state.notify_background_processor();
    Ok((summary, ll.to_json()))
}

fn index_uploaded_batch(
    state: &AppState,
    user_id: &str,
    batch_id: &str,
    info: &UploadBatchInfo,
    canon_media_root: &Path,
    scope: &UserScope,
) -> Result<(Option<ShowSummary>, LinkedListJson)> {
    if !info.dest_dir.is_dir() {
        state.upload_batches.remove(user_id, batch_id);
        return Err(NotflixError::BadRequest(
            "No supported video files were uploaded".to_string(),
        ));
    }

    let analyzed = scan_and_order_folder(&info.dest_dir)?;
    if analyzed.is_empty() {
        remove_empty_managed_dir(&info.dest_dir, canon_media_root);
        state.upload_batches.remove(user_id, batch_id);
        return Err(NotflixError::BadRequest(
            "No supported video files were uploaded".to_string(),
        ));
    }

    let dest_str = info.dest_dir.to_string_lossy();
    let (show, ll) = state.store.add_show_with_meta(
        &dest_str,
        Some(&info.show_name),
        &info.media_type,
        Some(user_id),
        &info.visibility,
        true,
    )?;
    state.upload_batches.remove(user_id, batch_id);
    let summary = state.store.get_show_summary_for(&show.id, scope)?;
    if let Some(ref sum) = summary {
        maybe_enqueue_intro_scan(state, &sum.show, &ll);
    }
    state.notify_background_processor();
    Ok((summary, ll.to_json()))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UploadInitReq {
    relative_path: Option<String>,
    filename: Option<String>,
    total_bytes: Option<u64>,
    target_show_id: Option<String>,
    batch_id: Option<String>,
    show_name: Option<String>,
    media_type: Option<String>,
    visibility: Option<String>,
}

struct ParsedUploadInit {
    relative_path: String,
    total_bytes: u64,
    target_show_id: Option<String>,
    batch_id: Option<String>,
    show_name: Option<String>,
    media_type: String,
    visibility: String,
}

impl ParsedUploadInit {
    fn parse(req: UploadInitReq) -> Result<Self> {
        let raw_rel = opt_trimmed(req.relative_path)
            .or_else(|| opt_trimmed(req.filename))
            .ok_or_else(|| NotflixError::BadRequest("relative_path is required".to_string()))?;
        let relative_path = sanitize_relative_path(&raw_rel)?;
        let total_bytes = req
            .total_bytes
            .ok_or_else(|| NotflixError::BadRequest("total_bytes is required".to_string()))?;
        if total_bytes == 0 {
            return Err(NotflixError::BadRequest(
                "total_bytes must be greater than 0".to_string(),
            ));
        }
        if total_bytes > MAX_UPLOAD_FILE_BYTES {
            return Err(NotflixError::PayloadTooLarge(
                "File exceeds maximum allowed size of 50 GiB".to_string(),
            ));
        }

        let batch_id = opt_trimmed(req.batch_id)
            .map(|s| validate_batch_id(&s))
            .transpose()?;
        let media_type = match opt_trimmed(req.media_type) {
            Some(raw) => validate_media_type(&raw)?,
            None => "tv",
        }
        .to_string();
        let visibility = match opt_trimmed(req.visibility) {
            Some(raw) => validate_visibility(&raw)?,
            None => "shared",
        }
        .to_string();

        Ok(Self {
            relative_path,
            total_bytes,
            target_show_id: opt_trimmed(req.target_show_id),
            batch_id,
            show_name: opt_trimmed(req.show_name),
            media_type,
            visibility,
        })
    }
}

#[derive(Deserialize, Default)]
pub(in crate::server) struct ChunkQuery {
    offset: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UploadCompleteReq {
    defer_scan: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UploadFinalizeReq {
    target_show_id: Option<String>,
    batch_id: Option<String>,
    show_name: Option<String>,
    media_type: Option<String>,
    visibility: Option<String>,
}

pub(in crate::server) async fn handle_upload_init(
    State(state): State<AppState>,
    auth: UploadAuth,
    body: Bytes,
) -> Result<Response> {
    let init = ParsedUploadInit::parse(parse_json(&body)?)?;
    let total_bytes = init.total_bytes;
    let relative_path = init.relative_path;
    let target_show_id = init.target_show_id;

    let payload = state
        .blocking(move |st| {
            for sub in [".uploads", "tv", "movies"] {
                std::fs::create_dir_all(auth.media_root.join(sub))?;
            }
            let canon_media_root = resolve_canonical(&auth.media_root);
            check_disk_and_quota(st, &canon_media_root, &auth.user, total_bytes)?;

            let (batch_id, dest) = resolve_upload_destination(
                st,
                &canon_media_root,
                &auth,
                target_show_id.as_deref(),
                init.batch_id,
                init.show_name,
                init.media_type,
                init.visibility,
            )?;

            let upload_id = Uuid::new_v4().to_string();
            let part_path = canon_media_root
                .join(".uploads")
                .join(format!("{upload_id}.part"));
            std::fs::File::create(&part_path)?;

            let now = utc_now();
            let rec = UploadSessionRecord {
                id: upload_id.clone(),
                user_id: auth.user.id.clone(),
                batch_id: batch_id.clone(),
                target_show_id: target_show_id.clone(),
                show_name: dest.show_name,
                media_type: dest.media_type,
                visibility: dest.visibility,
                relative_path,
                total_bytes: total_bytes as i64,
                received_bytes: 0,
                part_path: part_path.to_string_lossy().into_owned(),
                dest_dir: dest.dest_dir.to_string_lossy().into_owned(),
                created_at: now.clone(),
                updated_at: now,
            };
            st.store.create_upload_session(&rec)?;

            Ok(json!({
                "upload_id": upload_id,
                "batch_id": batch_id,
                "target_show_id": target_show_id,
                "chunk_size": CHUNK_SIZE_BYTES,
                "offset": 0,
                "received_bytes": 0,
                "total_bytes": total_bytes,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::CREATED, payload))
}

pub(in crate::server) async fn handle_upload_chunk(
    State(state): State<AppState>,
    auth: UploadAuth,
    headers: HeaderMap,
    AxumPath(upload_id): AxumPath<String>,
    Query(query): Query<ChunkQuery>,
    body: Body,
) -> Result<Response> {
    let offset = query.offset.ok_or_else(|| {
        NotflixError::BadRequest("offset query parameter is required".to_string())
    })?;

    let uid_lookup = upload_id.clone();
    let user_id = auth.user.id.clone();
    let session = state
        .with_store(move |s| {
            load_owned_session(
                s,
                &uid_lookup,
                &user_id,
                None,
                "You do not have permission to write to this upload session",
            )
        })
        .await?;

    let expected_offset = session.received_bytes.max(0) as u64;
    if offset != expected_offset {
        return Err(NotflixError::Conflict(format!(
            "Offset mismatch: expected {expected_offset}, got {offset}"
        )));
    }

    let total_bytes = session.total_bytes.max(0) as u64;
    let max_remaining = total_bytes.saturating_sub(offset);
    let written = write_body_chunk_to_part(
        &session.part_path,
        offset,
        max_remaining,
        "total_bytes",
        &headers,
        body,
    )
    .await?;

    let new_received = offset.saturating_add(written);
    let uid_update = upload_id.clone();
    state
        .with_store(move |s| s.update_upload_received(&uid_update, new_received as i64))
        .await?;

    Ok(json_no_store(
        StatusCode::OK,
        json!({
            "upload_id": upload_id,
            "received_bytes": new_received,
            "total_bytes": total_bytes,
            "remaining_bytes": total_bytes.saturating_sub(new_received),
        }),
    ))
}

pub(in crate::server) async fn handle_upload_complete(
    State(state): State<AppState>,
    auth: UploadAuth,
    AxumPath(upload_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: UploadCompleteReq = parse_json(&body)?;
    let defer_scan = req.defer_scan.unwrap_or(false);

    let payload = state
        .blocking(move |st| {
            let session = load_owned_session(
                &st.store,
                &upload_id,
                &auth.user.id,
                None,
                "You do not have permission to complete this upload session",
            )?;
            if session.received_bytes != session.total_bytes {
                return Err(NotflixError::BadRequest(format!(
                    "Upload is incomplete: received {} of {} bytes",
                    session.received_bytes, session.total_bytes
                )));
            }

            let clean_rel = sanitize_relative_path(&session.relative_path)?;
            let canon_media_root = resolve_canonical(&auth.media_root);
            let dest_dir = PathBuf::from(&session.dest_dir);
            let final_path = dest_dir.join(&clean_rel);

            let parent = final_path
                .parent()
                .ok_or_else(|| NotflixError::BadRequest("Invalid destination path".to_string()))?;
            std::fs::create_dir_all(parent)?;
            if !canonicalize_clean(parent)?.starts_with(&canon_media_root) {
                return Err(NotflixError::Forbidden(
                    "Destination path escapes media root".to_string(),
                ));
            }

            move_file_atomic(Path::new(&session.part_path), &final_path)?;

            let batch_info = UploadBatchInfo {
                dest_dir,
                show_name: session.show_name,
                media_type: session.media_type,
                visibility: session.visibility,
            };
            if session.target_show_id.is_none() {
                st.upload_batches
                    .insert_if_absent(&auth.user.id, &session.batch_id, || batch_info.clone());
            }
            st.store.delete_upload_session(&upload_id)?;

            if defer_scan {
                return Ok(json!({
                    "completed": true,
                    "batch_id": session.batch_id,
                    "target_show_id": session.target_show_id,
                }));
            }

            let (summary, linked_list) = if let Some(ref sid) = session.target_show_id {
                rescan_uploaded_show(st, sid, &auth.scope)?
            } else {
                index_uploaded_batch(
                    st,
                    &auth.user.id,
                    &session.batch_id,
                    &batch_info,
                    &canon_media_root,
                    &auth.scope,
                )?
            };

            Ok(json!({
                "completed": true,
                "batch_id": session.batch_id,
                "show": summary,
                "linked_list": linked_list,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_upload_finalize(
    State(state): State<AppState>,
    auth: UploadAuth,
    body: Bytes,
) -> Result<Response> {
    let req: UploadFinalizeReq = parse_json(&body)?;
    let target_show_id = opt_trimmed(req.target_show_id);
    let batch_id_opt = opt_trimmed(req.batch_id)
        .map(|s| validate_batch_id(&s))
        .transpose()?;
    let show_name_override = opt_trimmed(req.show_name);
    let media_type_override = opt_trimmed(req.media_type)
        .map(|s| validate_media_type(&s).map(ToString::to_string))
        .transpose()?;
    let visibility_override = opt_trimmed(req.visibility)
        .map(|s| validate_visibility(&s).map(ToString::to_string))
        .transpose()?;

    let payload = state
        .blocking(move |st| {
            if let Some(ref sid) = target_show_id {
                let (summary, linked_list) = rescan_uploaded_show(st, sid, &auth.scope)?;
                return Ok(json!({ "show": summary, "linked_list": linked_list }));
            }

            let batch_id = batch_id_opt.ok_or_else(|| {
                NotflixError::BadRequest("batch_id or target_show_id is required".to_string())
            })?;
            let mut info = st
                .upload_batches
                .get_or_load(&st.store, &auth.user.id, &batch_id)?
                .ok_or_else(|| NotflixError::NotFound("Upload batch not found".to_string()))?;

            if let Some(name) = show_name_override {
                info.show_name = name;
            }
            if let Some(mt) = media_type_override {
                info.media_type = mt;
            }
            if let Some(vis) = visibility_override {
                info.visibility = vis;
            }

            let canon_media_root = resolve_canonical(&auth.media_root);
            let (summary, linked_list) = index_uploaded_batch(
                st,
                &auth.user.id,
                &batch_id,
                &info,
                &canon_media_root,
                &auth.scope,
            )?;
            Ok(json!({ "show": summary, "linked_list": linked_list }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_upload_cancel(
    State(state): State<AppState>,
    auth: UploadAuth,
    AxumPath(upload_id): AxumPath<String>,
) -> Result<Response> {
    state
        .with_store(move |s| {
            let session = load_owned_session(
                s,
                &upload_id,
                &auth.user.id,
                Some(&auth.scope),
                "You do not have permission to cancel this upload",
            )?;
            s.delete_upload_session(&upload_id)?;
            let _ = std::fs::remove_file(&session.part_path);
            Ok(())
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, json!({ "cancelled": true })))
}
