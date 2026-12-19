//! Chunked ciphertext upload handlers and stale vault upload cleanup.

use std::path::Path;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::server::http::{
    decode_b64url, encode_b64url, json_no_store, opt_trimmed, parse_json, resolve_canonical,
};
use crate::server::upload_common::{
    check_disk_and_quota, cleanup_stale_part_files, move_file_atomic, validate_safe_id,
    write_body_chunk_to_part, CHUNK_SIZE_BYTES,
};
use crate::server::AppState;
use crate::storage::{NotflixStore, VaultUploadSessionRecord};
use crate::util::utc_now;

use super::{unlink_vault_blobs, vault_blob_path, VaultAuth};

const NFV1_MAGIC: &[u8; 4] = b"NFV1";
const NFV1_HEADER_LEN: usize = 64;
const MIN_BLOB_CHUNK_SIZE: u64 = 1024;
const MAX_BLOB_CHUNK_SIZE: u64 = 16 * 1024 * 1024;
const MAX_PLAIN_BLOB_BYTES: u64 = 50 * 1024 * 1024 * 1024; // 50 GiB
const MAX_CIPHER_BLOB_BYTES: u64 = MAX_PLAIN_BLOB_BYTES + 256 * 1024 * 1024;
const STALE_VAULT_UPLOAD_MAX_AGE_SECS: i64 = 24 * 60 * 60;

fn validate_blob_kind(raw: &str) -> Result<String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty()
        || clean.len() > 32
        || !clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(NotflixError::BadRequest(
            "Invalid blob_kind (1-32 ASCII letters, digits, '-', or '_')".to_string(),
        ));
    }
    Ok(clean)
}

fn validate_nfv1_envelope(
    header_bytes: &[u8],
    chunk_size: u64,
    plain_size: u64,
    total_cipher_bytes: u64,
) -> Result<()> {
    if header_bytes.len() != NFV1_HEADER_LEN || &header_bytes[..4] != NFV1_MAGIC {
        return Err(NotflixError::BadRequest(
            "header_bytes must be a 64-byte NFV1 header".to_string(),
        ));
    }
    if !(MIN_BLOB_CHUNK_SIZE..=MAX_BLOB_CHUNK_SIZE).contains(&chunk_size) {
        return Err(NotflixError::BadRequest(format!(
            "chunk_size must be between {MIN_BLOB_CHUNK_SIZE} and {MAX_BLOB_CHUNK_SIZE} bytes"
        )));
    }
    if plain_size > MAX_PLAIN_BLOB_BYTES {
        return Err(NotflixError::PayloadTooLarge(
            "Blob exceeds maximum allowed size of 50 GiB".to_string(),
        ));
    }
    if total_cipher_bytes > MAX_CIPHER_BLOB_BYTES {
        return Err(NotflixError::PayloadTooLarge(
            "Ciphertext exceeds maximum allowed size".to_string(),
        ));
    }

    let num_chunks = if plain_size == 0 {
        0
    } else {
        plain_size.div_ceil(chunk_size)
    };
    let min_cipher = plain_size.saturating_add(num_chunks.saturating_mul(16));
    let max_cipher = (NFV1_HEADER_LEN as u64)
        .saturating_add(plain_size)
        .saturating_add(num_chunks.saturating_mul(64));

    if total_cipher_bytes < min_cipher || total_cipher_bytes > max_cipher {
        return Err(NotflixError::BadRequest(
            "total_cipher_bytes is inconsistent with plain_size and chunk_size".to_string(),
        ));
    }
    if plain_size == 0 && total_cipher_bytes == 0 {
        return Err(NotflixError::BadRequest(
            "total_cipher_bytes must be greater than 0".to_string(),
        ));
    }
    Ok(())
}

/// Remove stale uncommitted vault upload sessions (>24h) and orphaned `.part` files.
pub fn cleanup_stale_vault_uploads(store: &NotflixStore, media_root: &Path) -> usize {
    let mut cleaned = 0usize;
    if let Ok(paths) = store.list_stale_vault_upload_sessions(STALE_VAULT_UPLOAD_MAX_AGE_SECS) {
        for p in paths {
            let _ = std::fs::remove_file(&p);
            cleaned += 1;
        }
    }

    cleaned += cleanup_stale_part_files(media_root, STALE_VAULT_UPLOAD_MAX_AGE_SECS, |stem| {
        store
            .get_vault_upload_session(stem)
            .ok()
            .flatten()
            .is_some()
    });
    cleaned
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct VaultUploadInitReq {
    blob_kind: Option<String>,
    item_id: Option<String>,
    total_cipher_bytes: Option<u64>,
    plain_size: Option<u64>,
    chunk_size: Option<u64>,
    header_bytes: Option<String>,
}

struct ParsedVaultUploadInit {
    blob_kind: String,
    item_id: Option<String>,
    total_cipher_bytes: u64,
    plain_size: u64,
    chunk_size: u64,
    header_bytes: Vec<u8>,
}

impl ParsedVaultUploadInit {
    fn parse(req: VaultUploadInitReq) -> Result<Self> {
        let blob_kind = validate_blob_kind(
            req.blob_kind
                .as_deref()
                .ok_or_else(|| NotflixError::BadRequest("blob_kind is required".to_string()))?,
        )?;
        let item_id = opt_trimmed(req.item_id)
            .map(|s| validate_safe_id(&s, "item_id"))
            .transpose()?;
        let total_cipher_bytes = req.total_cipher_bytes.ok_or_else(|| {
            NotflixError::BadRequest("total_cipher_bytes is required".to_string())
        })?;
        let plain_size = req
            .plain_size
            .ok_or_else(|| NotflixError::BadRequest("plain_size is required".to_string()))?;
        let chunk_size = req
            .chunk_size
            .ok_or_else(|| NotflixError::BadRequest("chunk_size is required".to_string()))?;
        let header_b64 = opt_trimmed(req.header_bytes)
            .ok_or_else(|| NotflixError::BadRequest("header_bytes is required".to_string()))?;
        let header_bytes = decode_b64url(&header_b64, "header_bytes")?;
        validate_nfv1_envelope(&header_bytes, chunk_size, plain_size, total_cipher_bytes)?;
        Ok(Self {
            blob_kind,
            item_id,
            total_cipher_bytes,
            plain_size,
            chunk_size,
            header_bytes,
        })
    }
}

#[derive(Deserialize, Default)]
pub(in crate::server) struct VaultChunkQuery {
    offset: Option<u64>,
}

pub(in crate::server) async fn handle_vault_upload_init(
    State(state): State<AppState>,
    auth: VaultAuth,
    body: Bytes,
) -> Result<Response> {
    let init = ParsedVaultUploadInit::parse(parse_json(&body)?)?;

    let payload = state
        .blocking(move |st| {
            if let Some(ref iid) = init.item_id {
                if let Some(existing) = st.store.get_vault_item_record(iid)? {
                    if !auth.scope.is_admin() && existing.owner_user_id != auth.user.id {
                        return Err(NotflixError::Forbidden(
                            "You do not have permission to attach blobs to this vault item"
                                .to_string(),
                        ));
                    }
                }
            }

            std::fs::create_dir_all(auth.media_root.join(".uploads"))?;
            std::fs::create_dir_all(auth.media_root.join("vault"))?;
            let canon_media_root = resolve_canonical(&auth.media_root);
            check_disk_and_quota(st, &canon_media_root, &auth.user, init.total_cipher_bytes)?;

            let upload_id = Uuid::new_v4().to_string();
            let blob_id = Uuid::new_v4().to_string();
            let part_path = canon_media_root
                .join(".uploads")
                .join(format!("{upload_id}.part"));
            std::fs::File::create(&part_path)?;

            let now = utc_now();
            let rec = VaultUploadSessionRecord {
                id: upload_id.clone(),
                user_id: auth.user.id.clone(),
                blob_id: blob_id.clone(),
                item_id: init.item_id.clone(),
                blob_kind: init.blob_kind,
                total_cipher_bytes: init.total_cipher_bytes as i64,
                received_bytes: 0,
                plain_size: init.plain_size as i64,
                chunk_size: init.chunk_size as i64,
                header_bytes: init.header_bytes,
                part_path: part_path.to_string_lossy().into_owned(),
                status: "uploading".to_string(),
                created_at: now.clone(),
                updated_at: now,
            };
            st.store.create_vault_upload_session(&rec)?;

            Ok(json!({
                "upload_id": upload_id,
                "blob_id": blob_id,
                "item_id": init.item_id,
                "chunk_size": init.chunk_size,
                "upload_chunk_size": CHUNK_SIZE_BYTES,
                "offset": 0,
                "received_bytes": 0,
                "total_cipher_bytes": init.total_cipher_bytes,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::CREATED, payload))
}

pub(in crate::server) async fn handle_vault_upload_chunk(
    State(state): State<AppState>,
    auth: VaultAuth,
    headers: HeaderMap,
    AxumPath(upload_id): AxumPath<String>,
    Query(query): Query<VaultChunkQuery>,
    body: Body,
) -> Result<Response> {
    let offset = query.offset.ok_or_else(|| {
        NotflixError::BadRequest("offset query parameter is required".to_string())
    })?;

    let uid_lookup = upload_id.clone();
    let user_id = auth.user.id.clone();
    let session = state
        .with_store(move |s| {
            let sess = s.get_vault_upload_session(&uid_lookup)?.ok_or_else(|| {
                NotflixError::NotFound("Vault upload session not found".to_string())
            })?;
            if sess.user_id != user_id {
                return Err(NotflixError::Forbidden(
                    "You do not have permission to write to this upload session".to_string(),
                ));
            }
            Ok(sess)
        })
        .await?;

    if session.status != "uploading" {
        return Err(NotflixError::Conflict(
            "Vault upload session is already completed".to_string(),
        ));
    }

    let expected_offset = session.received_bytes.max(0) as u64;
    if offset != expected_offset {
        return Err(NotflixError::Conflict(format!(
            "Offset mismatch: expected {expected_offset}, got {offset}"
        )));
    }

    let total_cipher_bytes = session.total_cipher_bytes.max(0) as u64;
    let max_remaining = total_cipher_bytes.saturating_sub(offset);
    let written = write_body_chunk_to_part(
        &session.part_path,
        offset,
        max_remaining,
        "total_cipher_bytes",
        &headers,
        body,
    )
    .await?;

    let new_received = offset.saturating_add(written);
    let uid_update = upload_id.clone();
    state
        .with_store(move |s| s.update_vault_upload_received(&uid_update, new_received as i64))
        .await?;

    Ok(json_no_store(
        StatusCode::OK,
        json!({
            "upload_id": upload_id,
            "blob_id": session.blob_id,
            "received_bytes": new_received,
            "total_cipher_bytes": total_cipher_bytes,
            "remaining_bytes": total_cipher_bytes.saturating_sub(new_received),
        }),
    ))
}

pub(in crate::server) async fn handle_vault_upload_complete(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(upload_id): AxumPath<String>,
) -> Result<Response> {
    let payload = state
        .blocking(move |st| {
            let session = st
                .store
                .get_vault_upload_session(&upload_id)?
                .ok_or_else(|| {
                    NotflixError::NotFound("Vault upload session not found".to_string())
                })?;
            if session.user_id != auth.user.id {
                return Err(NotflixError::Forbidden(
                    "You do not have permission to complete this upload session".to_string(),
                ));
            }
            if session.status != "uploading" {
                return Err(NotflixError::Conflict(
                    "Vault upload session is already completed".to_string(),
                ));
            }
            if session.received_bytes != session.total_cipher_bytes {
                return Err(NotflixError::BadRequest(format!(
                    "Upload is incomplete: received {} of {} bytes",
                    session.received_bytes, session.total_cipher_bytes
                )));
            }

            let vault_dir = auth.media_root.join("vault");
            std::fs::create_dir_all(&vault_dir)?;
            let final_path = vault_blob_path(&auth.media_root, &session.blob_id)?;
            let canon_vault_dir = resolve_canonical(&vault_dir);
            if !final_path.starts_with(&canon_vault_dir) {
                return Err(NotflixError::Forbidden(
                    "Blob path escapes vault directory".to_string(),
                ));
            }

            move_file_atomic(Path::new(&session.part_path), &final_path)?;
            let final_str = final_path.to_string_lossy().into_owned();
            st.store
                .finalize_vault_upload_blob(&upload_id, &final_str)?;

            Ok(json!({
                "completed": true,
                "upload_id": upload_id,
                "blob_id": session.blob_id,
                "blob_kind": session.blob_kind,
                "cipher_size": session.total_cipher_bytes,
                "plain_size": session.plain_size,
                "chunk_size": session.chunk_size,
                "header_bytes": encode_b64url(&session.header_bytes),
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_vault_upload_delete(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(upload_id): AxumPath<String>,
) -> Result<Response> {
    state
        .blocking(move |st| {
            let session = st
                .store
                .get_vault_upload_session(&upload_id)?
                .ok_or_else(|| {
                    NotflixError::NotFound("Vault upload session not found".to_string())
                })?;
            if session.user_id != auth.user.id && !auth.scope.is_admin() {
                return Err(NotflixError::Forbidden(
                    "You do not have permission to delete this upload session".to_string(),
                ));
            }
            st.store.delete_vault_upload_session(&upload_id)?;
            let _ = std::fs::remove_file(&session.part_path);
            if session.status == "completed" {
                unlink_vault_blobs(&auth.media_root, &[session.blob_id]);
            }
            Ok(())
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, json!({ "deleted": true })))
}
