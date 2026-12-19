//! Per-user encrypted playback state and HTTP 206 ciphertext byte-range streaming.

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::error::{NotflixError, Result};
use crate::media::stream_video_file;
use crate::server::http::{
    decode_b64url, encode_b64url, json_no_store, opt_trimmed, parse_json, resolve_canonical,
};
use crate::server::upload_common::validate_safe_id;
use crate::server::AppState;
use crate::util::canonicalize_clean;

use super::{vault_blob_path, VaultAuth};

const MAX_ENCRYPTED_STATE_BYTES: usize = 64 * 1024;

#[derive(Deserialize, Default)]
#[serde(default)]
struct VaultStateReq {
    encrypted_state: Option<String>,
}

pub(in crate::server) async fn handle_get_vault_state(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(item_id): AxumPath<String>,
) -> Result<Response> {
    let user_id = auth.user.id.clone();
    let iid = item_id.clone();
    let rec = state
        .with_store(move |s| s.get_vault_user_state_record(&user_id, &iid))
        .await?;
    let (encrypted_state, updated_at) = match rec {
        Some(r) => (Some(encode_b64url(&r.encrypted_state)), Some(r.updated_at)),
        None => (None, None),
    };
    Ok(json_no_store(
        StatusCode::OK,
        json!({
            "item_id": item_id,
            "encrypted_state": encrypted_state,
            "updated_at": updated_at,
        }),
    ))
}

pub(in crate::server) async fn handle_upsert_vault_state(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(item_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: VaultStateReq = parse_json(&body)?;
    let state_b64 = opt_trimmed(req.encrypted_state)
        .ok_or_else(|| NotflixError::BadRequest("encrypted_state is required".to_string()))?;
    let encrypted_state = decode_b64url(&state_b64, "encrypted_state")?;
    if encrypted_state.is_empty() || encrypted_state.len() > MAX_ENCRYPTED_STATE_BYTES {
        return Err(NotflixError::BadRequest(
            "encrypted_state must be non-empty and at most 64 KiB".to_string(),
        ));
    }

    let user_id = auth.user.id.clone();
    let iid = item_id.clone();
    let updated_at = state
        .with_store(move |s| s.upsert_vault_user_state(&user_id, &iid, &encrypted_state))
        .await?;

    Ok(json_no_store(
        StatusCode::OK,
        json!({
            "ok": true,
            "item_id": item_id,
            "updated_at": updated_at,
        }),
    ))
}

async fn stream_vault_blob_inner(
    state: AppState,
    auth: VaultAuth,
    headers: HeaderMap,
    blob_id: String,
    head_only: bool,
) -> Response {
    let res: Result<Response> = async {
        let safe_id = validate_safe_id(&blob_id, "blob_id")?;
        let user_id = auth.user.id.clone();
        let _blob = state
            .with_store(move |s| s.get_vault_blob_for_user(&user_id, &safe_id))
            .await?
            .ok_or_else(|| NotflixError::NotFound("Vault blob not found".to_string()))?;

        let vault_dir = resolve_canonical(&auth.media_root.join("vault"));
        let file_path = vault_blob_path(&auth.media_root, &blob_id)?;
        let canon_path = canonicalize_clean(&file_path)
            .map_err(|_| NotflixError::NotFound("Vault blob file not found on disk".to_string()))?;
        if !canon_path.starts_with(&vault_dir) {
            return Err(NotflixError::Forbidden(
                "Vault blob path escapes vault directory".to_string(),
            ));
        }

        let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
        let mut resp = stream_video_file(&canon_path, range, head_only).await;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        Ok(resp)
    }
    .await;

    match res {
        Ok(resp) => resp,
        Err(NotflixError::NotFound(_)) if head_only => StatusCode::NOT_FOUND.into_response(),
        Err(e) => e.into_response(),
    }
}

pub(in crate::server) async fn handle_stream_vault_blob_get(
    State(state): State<AppState>,
    auth: VaultAuth,
    headers: HeaderMap,
    AxumPath(blob_id): AxumPath<String>,
) -> Response {
    stream_vault_blob_inner(state, auth, headers, blob_id, false).await
}

pub(in crate::server) async fn handle_stream_vault_blob_head(
    State(state): State<AppState>,
    auth: VaultAuth,
    headers: HeaderMap,
    AxumPath(blob_id): AxumPath<String>,
) -> Response {
    stream_vault_blob_inner(state, auth, headers, blob_id, true).await
}
