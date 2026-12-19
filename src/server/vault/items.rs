//! Vault item CRUD, PQ key directory, and missing-recipient sharing handlers.

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::server::http::{
    deserialize_double_option, encode_b64url, json_no_store, opt_trimmed, parse_json,
};
use crate::server::upload_common::validate_safe_id;
use crate::server::AppState;
use crate::storage::{
    validate_visibility, UserScope, VaultBlobRecord, VaultItemPatch, VaultItemWithKey,
    VaultMissingRecipient,
};

use super::{
    decode_encrypted_metadata, parse_key_grants, unlink_vault_blobs, KeyGrantReq, VaultAuth,
};

fn blob_to_json(blob: &VaultBlobRecord) -> Value {
    json!({
        "id": blob.id,
        "blob_kind": blob.blob_kind,
        "cipher_size": blob.cipher_size,
        "plain_size": blob.plain_size,
        "chunk_size": blob.chunk_size,
        "header_bytes": encode_b64url(&blob.header_bytes),
        "created_at": blob.created_at,
    })
}

fn item_to_json(entry: &VaultItemWithKey, caller: &UserScope) -> Value {
    let can_manage =
        caller.is_admin() || caller.user_id() == Some(entry.item.owner_user_id.as_str());
    let blobs: Vec<Value> = entry.blobs.iter().map(blob_to_json).collect();
    json!({
        "id": entry.item.id,
        "owner_user_id": entry.item.owner_user_id,
        "visibility": entry.item.visibility,
        "key_epoch": entry.item.key_epoch,
        "encrypted_metadata": encode_b64url(&entry.item.encrypted_metadata),
        "poster_blob_id": entry.item.poster_blob_id,
        "kem_ciphertext": encode_b64url(&entry.kem_ciphertext),
        "wrapped_item_key": encode_b64url(&entry.wrapped_item_key),
        "encrypted_state": entry.encrypted_state.as_deref().map(encode_b64url),
        "blobs": blobs,
        "can_manage": can_manage,
        "created_at": entry.item.created_at,
        "updated_at": entry.item.updated_at,
    })
}

fn missing_recipient_to_json(entry: &VaultMissingRecipient) -> Value {
    json!({
        "item_id": entry.item_id,
        "key_epoch": entry.key_epoch,
        "kem_ciphertext": encode_b64url(&entry.kem_ciphertext),
        "wrapped_item_key": encode_b64url(&entry.wrapped_item_key),
        "missing_users": entry.missing_users,
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CreateVaultItemReq {
    id: Option<String>,
    visibility: Option<String>,
    encrypted_metadata: Option<String>,
    poster_blob_id: Option<String>,
    upload_ids: Option<Vec<String>>,
    keys: Option<Vec<KeyGrantReq>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UpdateVaultItemReq {
    encrypted_metadata: Option<String>,
    #[serde(deserialize_with = "deserialize_double_option")]
    poster_blob_id: Option<Option<String>>,
    visibility: Option<String>,
    key_epoch: Option<i64>,
    add_upload_ids: Option<Vec<String>>,
    keys: Option<Vec<KeyGrantReq>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UpsertItemKeysReq {
    key_epoch: Option<i64>,
    keys: Option<Vec<KeyGrantReq>>,
    revoke_user_ids: Option<Vec<String>>,
    encrypted_metadata: Option<String>,
}

pub(in crate::server) async fn handle_list_user_keys(
    _auth: VaultAuth,
    State(state): State<AppState>,
) -> Result<Response> {
    let users = state.with_store(|s| s.list_user_public_keys()).await?;
    Ok(json_no_store(StatusCode::OK, json!({ "users": users })))
}

pub(in crate::server) async fn handle_list_vault_items(
    State(state): State<AppState>,
    auth: VaultAuth,
) -> Result<Response> {
    let user_id = auth.user.id.clone();
    let scope = auth.scope.clone();
    let items: Vec<Value> = state
        .with_store(move |s| {
            let rows = s.list_vault_items_for_user(&user_id)?;
            Ok(rows.iter().map(|r| item_to_json(r, &scope)).collect())
        })
        .await?;
    Ok(json_no_store(StatusCode::OK, json!({ "items": items })))
}

pub(in crate::server) async fn handle_create_vault_item(
    State(state): State<AppState>,
    auth: VaultAuth,
    body: Bytes,
) -> Result<Response> {
    let req: CreateVaultItemReq = parse_json(&body)?;
    let item_id = match opt_trimmed(req.id) {
        Some(raw) => validate_safe_id(&raw, "id")?,
        None => Uuid::new_v4().to_string(),
    };
    let visibility = match opt_trimmed(req.visibility) {
        Some(raw) => validate_visibility(&raw)?.to_string(),
        None => "private".to_string(),
    };
    let meta_b64 = opt_trimmed(req.encrypted_metadata)
        .ok_or_else(|| NotflixError::BadRequest("encrypted_metadata is required".to_string()))?;
    let encrypted_metadata = decode_encrypted_metadata(&meta_b64)?;
    let poster_blob_id = opt_trimmed(req.poster_blob_id)
        .map(|s| validate_safe_id(&s, "poster_blob_id"))
        .transpose()?;
    let upload_ids = req.upload_ids.unwrap_or_default();
    let key_grants = parse_key_grants(req.keys.unwrap_or_default())?;

    let owner_id = auth.user.id.clone();
    let scope = auth.scope.clone();
    let created = state
        .with_store(move |s| {
            s.create_vault_item(
                &owner_id,
                &item_id,
                &visibility,
                &encrypted_metadata,
                poster_blob_id.as_deref(),
                &upload_ids,
                &key_grants,
            )
        })
        .await?;

    Ok(json_no_store(
        StatusCode::CREATED,
        json!({ "item": item_to_json(&created, &scope) }),
    ))
}

pub(in crate::server) async fn handle_get_vault_item(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(item_id): AxumPath<String>,
) -> Result<Response> {
    let user_id = auth.user.id.clone();
    let scope = auth.scope.clone();
    let entry = state
        .with_store(move |s| s.get_vault_item_for_user(&user_id, &item_id))
        .await?
        .ok_or_else(|| NotflixError::NotFound("Vault item not found".to_string()))?;
    Ok(json_no_store(
        StatusCode::OK,
        json!({ "item": item_to_json(&entry, &scope) }),
    ))
}

pub(in crate::server) async fn handle_update_vault_item(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(item_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: UpdateVaultItemReq = parse_json(&body)?;
    let encrypted_metadata = req
        .encrypted_metadata
        .as_deref()
        .map(decode_encrypted_metadata)
        .transpose()?;
    let poster_blob_id = req
        .poster_blob_id
        .map(|opt| {
            opt_trimmed(opt)
                .map(|s| validate_safe_id(&s, "poster_blob_id"))
                .transpose()
        })
        .transpose()?;
    let visibility = opt_trimmed(req.visibility)
        .map(|v| validate_visibility(&v).map(ToString::to_string))
        .transpose()?;
    let new_key_grants = req.keys.map(parse_key_grants).transpose()?;
    let add_upload_ids = req.add_upload_ids.unwrap_or_default();

    let scope = auth.scope.clone();
    let caller_id = auth.user.id.clone();
    let updated = state
        .with_store(move |s| {
            let existing = s
                .get_vault_item_record(&item_id)?
                .ok_or_else(|| NotflixError::NotFound("Vault item not found".to_string()))?;
            if !scope.is_admin() && existing.owner_user_id != caller_id {
                return Err(NotflixError::Forbidden(
                    "Only the owner or an admin can modify this vault item".to_string(),
                ));
            }
            let patch = VaultItemPatch {
                encrypted_metadata,
                poster_blob_id,
                visibility,
                new_key_epoch: req.key_epoch,
                add_upload_ids,
                new_key_grants,
            };
            s.update_vault_item_meta(&item_id, &existing.owner_user_id, patch)?;
            s.get_vault_item_for_user(&caller_id, &item_id)
        })
        .await?
        .ok_or_else(|| NotflixError::NotFound("Vault item not found".to_string()))?;

    Ok(json_no_store(
        StatusCode::OK,
        json!({ "item": item_to_json(&updated, &auth.scope) }),
    ))
}

pub(in crate::server) async fn handle_delete_vault_item(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(item_id): AxumPath<String>,
) -> Result<Response> {
    let deleted_count = state
        .blocking(move |st| {
            let existing = st
                .store
                .get_vault_item_record(&item_id)?
                .ok_or_else(|| NotflixError::NotFound("Vault item not found".to_string()))?;
            if !auth.scope.is_admin() && existing.owner_user_id != auth.user.id {
                return Err(NotflixError::Forbidden(
                    "Only the owner or an admin can delete this vault item".to_string(),
                ));
            }
            let blob_ids = st.store.delete_vault_item(&item_id)?;
            unlink_vault_blobs(&auth.media_root, &blob_ids);
            Ok(blob_ids.len())
        })
        .await?;

    Ok(json_no_store(
        StatusCode::OK,
        json!({ "deleted": true, "deleted_blobs": deleted_count }),
    ))
}

pub(in crate::server) async fn handle_missing_recipients(
    State(state): State<AppState>,
    auth: VaultAuth,
) -> Result<Response> {
    let user_id = auth.user.id.clone();
    let items: Vec<Value> = state
        .with_store(move |s| {
            let rows = s.list_missing_recipients_for_user(&user_id)?;
            Ok(rows.iter().map(missing_recipient_to_json).collect())
        })
        .await?;
    Ok(json_no_store(StatusCode::OK, json!({ "items": items })))
}

pub(in crate::server) async fn handle_upsert_item_keys(
    State(state): State<AppState>,
    auth: VaultAuth,
    AxumPath(item_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: UpsertItemKeysReq = parse_json(&body)?;
    let grants = parse_key_grants(req.keys.unwrap_or_default())?;
    let revoke_user_ids = req.revoke_user_ids.unwrap_or_default();
    let new_encrypted_metadata = req
        .encrypted_metadata
        .as_deref()
        .map(decode_encrypted_metadata)
        .transpose()?;

    let caller_id = auth.user.id.clone();
    let is_admin = auth.scope.is_admin();
    let (updated, final_epoch) = state
        .with_store(move |s| {
            let existing = s
                .get_vault_item_record(&item_id)?
                .ok_or_else(|| NotflixError::NotFound("Vault item not found".to_string()))?;
            let is_owner_or_admin = is_admin || existing.owner_user_id == caller_id;
            let is_rotation = req.key_epoch.is_some_and(|ep| ep > existing.key_epoch);
            let is_revocation = !revoke_user_ids.is_empty() || is_rotation;

            if is_revocation {
                if !is_owner_or_admin {
                    return Err(NotflixError::Forbidden(
                        "Only the owner or an admin can revoke keys or rotate key_epoch"
                            .to_string(),
                    ));
                }
                let updated = s.revoke_vault_item_keys(
                    &item_id,
                    &revoke_user_ids,
                    req.key_epoch,
                    &grants,
                    new_encrypted_metadata.as_deref(),
                )?;
                let epoch = req.key_epoch.unwrap_or(existing.key_epoch);
                Ok((updated, epoch))
            } else {
                let target_epoch = req.key_epoch.unwrap_or(existing.key_epoch);
                let updated = s.insert_vault_item_keys(
                    &caller_id,
                    is_admin,
                    &item_id,
                    target_epoch,
                    &grants,
                )?;
                Ok((updated, existing.key_epoch))
            }
        })
        .await?;

    Ok(json_no_store(
        StatusCode::OK,
        json!({ "updated": updated, "key_epoch": final_epoch }),
    ))
}
