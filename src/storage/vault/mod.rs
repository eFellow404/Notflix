//! Zero-knowledge E2EE vault persistence for opaque encrypted items, blobs, PQ key grants,
//! per-user encrypted watch state, and staged ciphertext upload sessions.

mod items;
mod keys_state;
mod uploads;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::storage::users::UserPublicKeyEntry;

/// Persisted opaque vault item row (metadata is client-side AEAD ciphertext).
#[derive(Debug, Clone)]
pub struct VaultItemRecord {
    pub id: String,
    pub owner_user_id: String,
    pub visibility: String,
    pub key_epoch: i64,
    pub encrypted_metadata: Vec<u8>,
    pub poster_blob_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Persisted opaque ciphertext blob descriptor stored under `<media-root>/vault/<id>.enc`.
#[derive(Debug, Clone)]
pub struct VaultBlobRecord {
    pub id: String,
    pub item_id: String,
    pub owner_user_id: String,
    pub blob_kind: String,
    pub cipher_size: i64,
    pub plain_size: i64,
    pub chunk_size: i64,
    pub header_bytes: Vec<u8>,
    pub created_at: String,
}

/// Persisted per-user post-quantum KEM ciphertext and wrapped item key.
#[derive(Debug, Clone)]
pub struct VaultItemKeyRecord {
    pub item_id: String,
    pub user_id: String,
    pub key_epoch: i64,
    pub kem_ciphertext: Vec<u8>,
    pub wrapped_item_key: Vec<u8>,
}

/// Input key grant payload for creating or updating `vault_item_keys` rows.
#[derive(Debug, Clone)]
pub struct VaultItemKeyGrant {
    pub user_id: String,
    pub kem_ciphertext: Vec<u8>,
    pub wrapped_item_key: Vec<u8>,
}

/// Persisted chunked ciphertext upload session row.
#[derive(Debug, Clone)]
pub struct VaultUploadSessionRecord {
    pub id: String,
    pub user_id: String,
    pub blob_id: String,
    pub item_id: Option<String>,
    pub blob_kind: String,
    pub total_cipher_bytes: i64,
    pub received_bytes: i64,
    pub plain_size: i64,
    pub chunk_size: i64,
    pub header_bytes: Vec<u8>,
    pub part_path: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Shared vault item missing key grants for one or more E2EE-enabled users.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultMissingRecipient {
    pub item_id: String,
    pub key_epoch: i64,
    pub kem_ciphertext: Vec<u8>,
    pub wrapped_item_key: Vec<u8>,
    pub missing_users: Vec<UserPublicKeyEntry>,
}

/// Hydrated vault item bundled with the caller's wrapped key grant, blob list, and watch state.
#[derive(Debug, Clone)]
pub struct VaultItemWithKey {
    pub item: VaultItemRecord,
    pub kem_ciphertext: Vec<u8>,
    pub wrapped_item_key: Vec<u8>,
    pub blobs: Vec<VaultBlobRecord>,
    pub encrypted_state: Option<Vec<u8>>,
}

/// Per-user encrypted playback state row.
#[derive(Debug, Clone)]
pub struct VaultUserStateRecord {
    pub encrypted_state: Vec<u8>,
    pub updated_at: String,
}

/// Optional mutation fields for [`crate::storage::NotflixStore::update_vault_item_meta`].
#[derive(Debug, Default)]
pub struct VaultItemPatch {
    pub encrypted_metadata: Option<Vec<u8>>,
    pub poster_blob_id: Option<Option<String>>,
    pub visibility: Option<String>,
    pub new_key_epoch: Option<i64>,
    pub add_upload_ids: Vec<String>,
    pub new_key_grants: Option<Vec<VaultItemKeyGrant>>,
}

pub(super) fn row_to_vault_item(row: &Row<'_>) -> rusqlite::Result<VaultItemRecord> {
    Ok(VaultItemRecord {
        id: row.get("id")?,
        owner_user_id: row.get("owner_user_id")?,
        visibility: row.get("visibility")?,
        key_epoch: row.get("key_epoch")?,
        encrypted_metadata: row.get("encrypted_metadata")?,
        poster_blob_id: row.get("poster_blob_id")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub(super) fn row_to_vault_blob(row: &Row<'_>) -> rusqlite::Result<VaultBlobRecord> {
    Ok(VaultBlobRecord {
        id: row.get("id")?,
        item_id: row.get("item_id")?,
        owner_user_id: row.get("owner_user_id")?,
        blob_kind: row.get("blob_kind")?,
        cipher_size: row.get("cipher_size")?,
        plain_size: row.get("plain_size")?,
        chunk_size: row.get("chunk_size")?,
        header_bytes: row.get("header_bytes")?,
        created_at: row.get("created_at")?,
    })
}

pub(super) fn row_to_vault_upload(row: &Row<'_>) -> rusqlite::Result<VaultUploadSessionRecord> {
    Ok(VaultUploadSessionRecord {
        id: row.get("id")?,
        user_id: row.get("user_id")?,
        blob_id: row.get("blob_id")?,
        item_id: row.get("item_id")?,
        blob_kind: row.get("blob_kind")?,
        total_cipher_bytes: row.get("total_cipher_bytes")?,
        received_bytes: row.get("received_bytes")?,
        plain_size: row.get("plain_size")?,
        chunk_size: row.get("chunk_size")?,
        header_bytes: row.get("header_bytes")?,
        part_path: row.get("part_path")?,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

pub(super) fn fetch_vault_item(
    conn: &Connection,
    item_id: &str,
) -> Result<Option<VaultItemRecord>> {
    Ok(conn
        .prepare_cached("SELECT * FROM vault_items WHERE id = ?1")?
        .query_row(params![item_id], row_to_vault_item)
        .optional()?)
}

pub(super) fn fetch_vault_blobs(conn: &Connection, item_id: &str) -> Result<Vec<VaultBlobRecord>> {
    let mut stmt = conn.prepare_cached(
        "SELECT * FROM vault_blobs WHERE item_id = ?1 ORDER BY created_at ASC, id ASC",
    )?;
    let rows = stmt
        .query_map(params![item_id], row_to_vault_blob)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub(super) fn fetch_user_key_for_item(
    conn: &Connection,
    user_id: &str,
    item_id: &str,
    key_epoch: i64,
) -> Result<Option<VaultItemKeyRecord>> {
    Ok(conn
        .prepare_cached(
            "SELECT item_id, user_id, key_epoch, kem_ciphertext, wrapped_item_key
             FROM vault_item_keys
             WHERE item_id = ?1 AND user_id = ?2 AND key_epoch = ?3",
        )?
        .query_row(params![item_id, user_id, key_epoch], |row| {
            Ok(VaultItemKeyRecord {
                item_id: row.get(0)?,
                user_id: row.get(1)?,
                key_epoch: row.get(2)?,
                kem_ciphertext: row.get(3)?,
                wrapped_item_key: row.get(4)?,
            })
        })
        .optional()?)
}
