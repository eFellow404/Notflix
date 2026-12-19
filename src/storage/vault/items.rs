//! Vault item CRUD, blob lookup, and deletion.

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{NotflixError, Result};
use crate::storage::schema::map_constraint_err;
use crate::storage::shows::validate_visibility;
use crate::storage::NotflixStore;
use crate::util::utc_now;

use super::keys_state::upsert_key_grants;
use super::uploads::commit_completed_uploads;
use super::{
    fetch_user_key_for_item, fetch_vault_blobs, fetch_vault_item, row_to_vault_blob,
    row_to_vault_item, VaultBlobRecord, VaultItemKeyGrant, VaultItemPatch, VaultItemRecord,
    VaultItemWithKey,
};

fn hydrate_item_for_user(
    conn: &Connection,
    item: VaultItemRecord,
    user_id: &str,
) -> Result<Option<VaultItemWithKey>> {
    let Some(key) = fetch_user_key_for_item(conn, user_id, &item.id, item.key_epoch)? else {
        return Ok(None);
    };
    let blobs = fetch_vault_blobs(conn, &item.id)?;
    let encrypted_state: Option<Vec<u8>> = conn
        .prepare_cached(
            "SELECT encrypted_state FROM vault_user_state WHERE user_id = ?1 AND item_id = ?2",
        )?
        .query_row(params![user_id, &item.id], |row| row.get(0))
        .optional()?;
    Ok(Some(VaultItemWithKey {
        item,
        kem_ciphertext: key.kem_ciphertext,
        wrapped_item_key: key.wrapped_item_key,
        blobs,
        encrypted_state,
    }))
}

impl NotflixStore {
    /// Atomically create a vault item, commit its completed upload sessions into `vault_blobs`,
    /// and insert initial PQ key grants.
    #[allow(clippy::too_many_arguments)]
    pub fn create_vault_item(
        &self,
        owner_id: &str,
        item_id: &str,
        visibility: &str,
        encrypted_metadata: &[u8],
        poster_blob_id: Option<&str>,
        upload_ids: &[String],
        key_grants: &[VaultItemKeyGrant],
    ) -> Result<VaultItemWithKey> {
        let clean_vis = validate_visibility(visibility)?;
        if !key_grants.iter().any(|g| g.user_id == owner_id) {
            return Err(NotflixError::BadRequest(
                "keys must include a wrapped key grant for the item owner".to_string(),
            ));
        }

        let now = utc_now();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        tx.execute(
            "INSERT INTO vault_items (
                id, owner_user_id, visibility, key_epoch, encrypted_metadata,
                poster_blob_id, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7)",
            params![
                item_id,
                owner_id,
                clean_vis,
                encrypted_metadata,
                poster_blob_id,
                &now,
                &now,
            ],
        )
        .map_err(|err| {
            map_constraint_err(err, || format!("Vault item '{item_id}' already exists"))
        })?;

        commit_completed_uploads(&tx, owner_id, item_id, upload_ids, &now)?;
        upsert_key_grants(&tx, item_id, 1, key_grants, true)?;

        let item = fetch_vault_item(&tx, item_id)?
            .ok_or_else(|| NotflixError::Internal("Failed to reload vault item".to_string()))?;
        let hydrated = hydrate_item_for_user(&tx, item, owner_id)?
            .ok_or_else(|| NotflixError::Internal("Missing owner key grant".to_string()))?;
        tx.commit()?;
        Ok(hydrated)
    }

    /// Fetch raw `vault_items` metadata by ID (without checking key grants).
    pub fn get_vault_item_record(&self, item_id: &str) -> Result<Option<VaultItemRecord>> {
        let conn = self.lock_conn()?;
        fetch_vault_item(&conn, item_id)
    }

    /// List all vault items for which `user_id` holds a key grant at the item's current `key_epoch`.
    pub fn list_vault_items_for_user(&self, user_id: &str) -> Result<Vec<VaultItemWithKey>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT i.*,
                    k.kem_ciphertext AS caller_kem_ct,
                    k.wrapped_item_key AS caller_wrapped_key,
                    s.encrypted_state AS caller_state
             FROM vault_items i
             INNER JOIN vault_item_keys k
                     ON k.item_id = i.id AND k.user_id = ?1 AND k.key_epoch = i.key_epoch
             LEFT JOIN vault_user_state s
                    ON s.item_id = i.id AND s.user_id = ?1
             ORDER BY i.updated_at DESC, i.created_at DESC",
        )?;
        let mut items: Vec<VaultItemWithKey> = stmt
            .query_map(params![user_id], |row| {
                Ok(VaultItemWithKey {
                    item: row_to_vault_item(row)?,
                    kem_ciphertext: row.get("caller_kem_ct")?,
                    wrapped_item_key: row.get("caller_wrapped_key")?,
                    blobs: Vec::new(),
                    encrypted_state: row.get("caller_state")?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        if !items.is_empty() {
            let mut blobs_by_item: HashMap<String, Vec<VaultBlobRecord>> = HashMap::new();
            let mut blob_stmt = conn.prepare_cached(
                "SELECT b.*
                 FROM vault_blobs b
                 INNER JOIN vault_items i ON i.id = b.item_id
                 INNER JOIN vault_item_keys k
                         ON k.item_id = i.id AND k.user_id = ?1 AND k.key_epoch = i.key_epoch
                 ORDER BY b.created_at ASC, b.id ASC",
            )?;
            let blob_rows = blob_stmt.query_map(params![user_id], row_to_vault_blob)?;
            for row in blob_rows {
                let blob = row?;
                blobs_by_item
                    .entry(blob.item_id.clone())
                    .or_default()
                    .push(blob);
            }
            for entry in &mut items {
                entry.blobs = blobs_by_item.remove(&entry.item.id).unwrap_or_default();
            }
        }
        Ok(items)
    }

    /// Fetch a single vault item if `user_id` holds a key grant at the item's current `key_epoch`.
    pub fn get_vault_item_for_user(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<VaultItemWithKey>> {
        let conn = self.lock_conn()?;
        let Some(item) = fetch_vault_item(&conn, item_id)? else {
            return Ok(None);
        };
        hydrate_item_for_user(&conn, item, user_id)
    }

    /// Atomically update a vault item's opaque metadata, visibility, poster blob pointer,
    /// optional newly uploaded blobs, and optional epoch/key-grant replacement.
    pub fn update_vault_item_meta(
        &self,
        item_id: &str,
        owner_user_id: &str,
        patch: VaultItemPatch,
    ) -> Result<Option<VaultItemRecord>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some(mut item) = fetch_vault_item(&tx, item_id)? else {
            return Ok(None);
        };
        if let Some(meta) = patch.encrypted_metadata {
            item.encrypted_metadata = meta;
        }
        if let Some(poster) = patch.poster_blob_id {
            item.poster_blob_id = poster;
        }
        if let Some(vis) = patch.visibility {
            item.visibility = validate_visibility(&vis)?.to_string();
        }
        if let Some(epoch) = patch.new_key_epoch {
            if epoch < item.key_epoch {
                return Err(NotflixError::Conflict(
                    "new key_epoch cannot be lower than current key_epoch".to_string(),
                ));
            }
            item.key_epoch = epoch;
        }

        let now = utc_now();
        tx.prepare_cached(
            "UPDATE vault_items
             SET encrypted_metadata = ?1,
                 poster_blob_id = ?2,
                 visibility = ?3,
                 key_epoch = ?4,
                 updated_at = ?5
             WHERE id = ?6",
        )?
        .execute(params![
            &item.encrypted_metadata,
            &item.poster_blob_id,
            &item.visibility,
            item.key_epoch,
            &now,
            item_id,
        ])?;

        if !patch.add_upload_ids.is_empty() {
            commit_completed_uploads(&tx, owner_user_id, item_id, &patch.add_upload_ids, &now)?;
        }
        if let Some(grants) = patch.new_key_grants {
            upsert_key_grants(&tx, item_id, item.key_epoch, &grants, true)?;
        }

        item.updated_at = now;
        tx.commit()?;
        Ok(Some(item))
    }

    /// Delete a vault item (cascading blobs, key grants, and user states) and return all
    /// associated blob IDs so the HTTP layer can unlink `<media-root>/vault/<blob_id>.enc`.
    pub fn delete_vault_item(&self, item_id: &str) -> Result<Vec<String>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let mut blob_ids: Vec<String> = tx
            .prepare_cached("SELECT id FROM vault_blobs WHERE item_id = ?1")?
            .query_map(params![item_id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let staged_blob_ids: Vec<String> = tx
            .prepare_cached(
                "SELECT blob_id FROM vault_upload_sessions WHERE item_id = ?1 AND status = 'completed'",
            )?
            .query_map(params![item_id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        blob_ids.extend(staged_blob_ids);

        tx.prepare_cached("DELETE FROM vault_upload_sessions WHERE item_id = ?1")?
            .execute(params![item_id])?;
        tx.prepare_cached("DELETE FROM vault_items WHERE id = ?1")?
            .execute(params![item_id])?;

        tx.commit()?;
        Ok(blob_ids)
    }

    /// Return blob metadata only if `user_id` holds a key grant for the owning item at its
    /// current `key_epoch`.
    pub fn get_vault_blob_for_user(
        &self,
        user_id: &str,
        blob_id: &str,
    ) -> Result<Option<VaultBlobRecord>> {
        let conn = self.lock_conn()?;
        let rec = conn
            .prepare_cached(
                "SELECT b.*
                 FROM vault_blobs b
                 INNER JOIN vault_items i ON i.id = b.item_id
                 INNER JOIN vault_item_keys k
                         ON k.item_id = i.id AND k.user_id = ?1 AND k.key_epoch = i.key_epoch
                 WHERE b.id = ?2",
            )?
            .query_row(params![user_id, blob_id], row_to_vault_blob)
            .optional()?;
        Ok(rec)
    }
}
