//! Zero-knowledge E2EE vault HTTP routes: opaque ciphertext chunked uploads, PQ key directory,
//! vault item CRUD, missing-recipient sharing, per-user encrypted playback state, and HTTP 206
//! ciphertext byte-range streaming.

mod items;
mod state_stream;
mod uploads;

use std::path::{Path, PathBuf};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::error::{NotflixError, Result};
use crate::server::http::{decode_b64url, resolve_canonical};
use crate::server::upload_common::{extract_media_user, validate_safe_id};
use crate::server::AppState;
use crate::storage::{UserRecord, UserScope, VaultItemKeyGrant};
use crate::util::canonicalize_clean;

pub(in crate::server) use items::{
    handle_create_vault_item, handle_delete_vault_item, handle_get_vault_item,
    handle_list_user_keys, handle_list_vault_items, handle_missing_recipients,
    handle_update_vault_item, handle_upsert_item_keys,
};
pub(in crate::server) use state_stream::{
    handle_get_vault_state, handle_stream_vault_blob_get, handle_stream_vault_blob_head,
    handle_upsert_vault_state,
};
pub use uploads::cleanup_stale_vault_uploads;
pub(in crate::server) use uploads::{
    handle_vault_upload_chunk, handle_vault_upload_complete, handle_vault_upload_delete,
    handle_vault_upload_init,
};

const MAX_ENCRYPTED_META_BYTES: usize = 512 * 1024;
const MAX_KEY_BYTES: usize = 16 * 1024;

pub(super) struct VaultAuth {
    pub(super) scope: UserScope,
    pub(super) user: UserRecord,
    pub(super) media_root: PathBuf,
}

impl FromRequestParts<AppState> for VaultAuth {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let (scope, user, media_root) = extract_media_user(
            state,
            &parts.headers,
            true,
            "Vault endpoints are not enabled on this server",
        )?;
        Ok(Self {
            scope,
            user,
            media_root,
        })
    }
}

pub(super) fn vault_blob_path(media_root: &Path, blob_id: &str) -> Result<PathBuf> {
    let safe_id = validate_safe_id(blob_id, "blob_id")?;
    let vault_dir = media_root.join("vault");
    Ok(vault_dir.join(format!("{safe_id}.enc")))
}

pub(super) fn unlink_vault_blobs(media_root: &Path, blob_ids: &[String]) {
    let vault_dir = resolve_canonical(&media_root.join("vault"));
    for bid in blob_ids {
        let Ok(safe_id) = validate_safe_id(bid, "blob_id") else {
            continue;
        };
        let candidate = vault_dir.join(format!("{safe_id}.enc"));
        if let Ok(canon) = canonicalize_clean(&candidate) {
            if canon.starts_with(&vault_dir) {
                let _ = std::fs::remove_file(canon);
            }
        }
    }
}

pub(super) fn decode_encrypted_metadata(raw: &str) -> Result<Vec<u8>> {
    let bytes = decode_b64url(raw, "encrypted_metadata")?;
    if bytes.is_empty() || bytes.len() > MAX_ENCRYPTED_META_BYTES {
        return Err(NotflixError::BadRequest(
            "encrypted_metadata must be non-empty and at most 512 KiB".to_string(),
        ));
    }
    Ok(bytes)
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub(super) struct KeyGrantReq {
    user_id: Option<String>,
    kem_ciphertext: Option<String>,
    wrapped_item_key: Option<String>,
}

pub(super) fn parse_key_grants(raw: Vec<KeyGrantReq>) -> Result<Vec<VaultItemKeyGrant>> {
    let mut out = Vec::with_capacity(raw.len());
    for g in raw {
        let user_id = crate::server::http::opt_trimmed(g.user_id)
            .ok_or_else(|| NotflixError::BadRequest("keys[].user_id is required".to_string()))?;
        let kem_b64 = crate::server::http::opt_trimmed(g.kem_ciphertext).ok_or_else(|| {
            NotflixError::BadRequest("keys[].kem_ciphertext is required".to_string())
        })?;
        let wrapped_b64 =
            crate::server::http::opt_trimmed(g.wrapped_item_key).ok_or_else(|| {
                NotflixError::BadRequest("keys[].wrapped_item_key is required".to_string())
            })?;
        let kem_ciphertext = decode_b64url(&kem_b64, "keys[].kem_ciphertext")?;
        let wrapped_item_key = decode_b64url(&wrapped_b64, "keys[].wrapped_item_key")?;
        if kem_ciphertext.is_empty() || kem_ciphertext.len() > MAX_KEY_BYTES {
            return Err(NotflixError::BadRequest(
                "keys[].kem_ciphertext must be non-empty and at most 16 KiB".to_string(),
            ));
        }
        if wrapped_item_key.is_empty() || wrapped_item_key.len() > MAX_KEY_BYTES {
            return Err(NotflixError::BadRequest(
                "keys[].wrapped_item_key must be non-empty and at most 16 KiB".to_string(),
            ));
        }
        out.push(VaultItemKeyGrant {
            user_id,
            kem_ciphertext,
            wrapped_item_key,
        });
    }
    Ok(out)
}
