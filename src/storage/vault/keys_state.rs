//! Vault item key-grant sharing/revocation and per-user encrypted playback state.

use std::collections::HashSet;

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::error::{NotflixError, Result};
use crate::storage::users::{fetch_user_public_keys, UserPublicKeyEntry};
use crate::storage::NotflixStore;
use crate::util::utc_now;

use super::{
    fetch_user_key_for_item, fetch_vault_item, VaultItemKeyGrant, VaultMissingRecipient,
    VaultUserStateRecord,
};

pub(super) fn upsert_key_grants(
    tx: &Transaction<'_>,
    item_id: &str,
    key_epoch: i64,
    grants: &[VaultItemKeyGrant],
    allow_overwrite: bool,
) -> Result<usize> {
    let sql = if allow_overwrite {
        "INSERT INTO vault_item_keys (item_id, user_id, key_epoch, kem_ciphertext, wrapped_item_key)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(item_id, user_id, key_epoch) DO UPDATE SET
             kem_ciphertext = excluded.kem_ciphertext,
             wrapped_item_key = excluded.wrapped_item_key"
    } else {
        "INSERT OR IGNORE INTO vault_item_keys (
             item_id, user_id, key_epoch, kem_ciphertext, wrapped_item_key
         ) VALUES (?1, ?2, ?3, ?4, ?5)"
    };
    let mut stmt = tx.prepare_cached(sql)?;
    let mut affected = 0usize;
    for grant in grants {
        affected += stmt.execute(params![
            item_id,
            &grant.user_id,
            key_epoch,
            &grant.kem_ciphertext,
            &grant.wrapped_item_key,
        ])?;
    }
    Ok(affected)
}

fn require_item_key_membership(conn: &Connection, user_id: &str, item_id: &str) -> Result<()> {
    let Some(item) = fetch_vault_item(conn, item_id)? else {
        return Err(NotflixError::NotFound("Vault item not found".to_string()));
    };
    if fetch_user_key_for_item(conn, user_id, item_id, item.key_epoch)?.is_none() {
        return Err(NotflixError::NotFound("Vault item not found".to_string()));
    }
    Ok(())
}

impl NotflixStore {
    /// Upsert per-user encrypted playback state after verifying key-grant membership.
    pub fn upsert_vault_user_state(
        &self,
        user_id: &str,
        item_id: &str,
        encrypted_state: &[u8],
    ) -> Result<String> {
        let conn = self.lock_conn()?;
        require_item_key_membership(&conn, user_id, item_id)?;
        let now = utc_now();
        conn.prepare_cached(
            "INSERT INTO vault_user_state (user_id, item_id, encrypted_state, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
                 encrypted_state = excluded.encrypted_state,
                 updated_at = excluded.updated_at",
        )?
        .execute(params![user_id, item_id, encrypted_state, &now])?;
        Ok(now)
    }

    /// Fetch per-user encrypted playback state bytes (returns `None` if no state saved yet).
    pub fn get_vault_user_state(&self, user_id: &str, item_id: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .get_vault_user_state_record(user_id, item_id)?
            .map(|r| r.encrypted_state))
    }

    /// Fetch per-user encrypted playback state along with `updated_at`, enforcing key membership.
    pub fn get_vault_user_state_record(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<VaultUserStateRecord>> {
        let conn = self.lock_conn()?;
        require_item_key_membership(&conn, user_id, item_id)?;
        let rec = conn
            .prepare_cached(
                "SELECT encrypted_state, updated_at
                 FROM vault_user_state
                 WHERE user_id = ?1 AND item_id = ?2",
            )?
            .query_row(params![user_id, item_id], |row| {
                Ok(VaultUserStateRecord {
                    encrypted_state: row.get(0)?,
                    updated_at: row.get(1)?,
                })
            })
            .optional()?;
        Ok(rec)
    }

    /// For every `shared` vault item where `user_id` holds a key at the current `key_epoch`,
    /// list all E2EE-enabled users who do not yet have a wrapped key grant for that epoch.
    pub fn list_missing_recipients_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<VaultMissingRecipient>> {
        let conn = self.lock_conn()?;
        let all_users = fetch_user_public_keys(&conn)?;

        if all_users.is_empty() {
            return Ok(Vec::new());
        }

        let shared_items: Vec<(String, i64, Vec<u8>, Vec<u8>)> = conn
            .prepare_cached(
                "SELECT i.id, i.key_epoch, k.kem_ciphertext, k.wrapped_item_key
                 FROM vault_items i
                 INNER JOIN vault_item_keys k
                         ON k.item_id = i.id AND k.user_id = ?1 AND k.key_epoch = i.key_epoch
                 WHERE i.visibility = 'shared'
                 ORDER BY i.created_at ASC",
            )?
            .query_map(params![user_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut out = Vec::new();
        let mut holders_stmt = conn.prepare_cached(
            "SELECT user_id FROM vault_item_keys WHERE item_id = ?1 AND key_epoch = ?2",
        )?;
        for (item_id, key_epoch, kem_ciphertext, wrapped_item_key) in shared_items {
            let holders: HashSet<String> = holders_stmt
                .query_map(params![&item_id, key_epoch], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<HashSet<_>, _>>()?;
            let missing_users: Vec<UserPublicKeyEntry> = all_users
                .iter()
                .filter(|u| !holders.contains(&u.user_id))
                .cloned()
                .collect();
            if !missing_users.is_empty() {
                out.push(VaultMissingRecipient {
                    item_id,
                    key_epoch,
                    kem_ciphertext,
                    wrapped_item_key,
                    missing_users,
                });
            }
        }
        Ok(out)
    }

    /// Insert wrapped key grants for an item. Owners and admins may grant/update keys on any
    /// item; other current key-holders may only add missing recipients to `shared` items.
    pub fn insert_vault_item_keys(
        &self,
        caller_id: &str,
        is_admin: bool,
        item_id: &str,
        key_epoch: i64,
        grants: &[VaultItemKeyGrant],
    ) -> Result<usize> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some(item) = fetch_vault_item(&tx, item_id)? else {
            return Err(NotflixError::NotFound("Vault item not found".to_string()));
        };
        if key_epoch != item.key_epoch {
            return Err(NotflixError::Conflict(format!(
                "Key epoch mismatch: item is at epoch {}, got {key_epoch}",
                item.key_epoch
            )));
        }

        let is_owner_or_admin = is_admin || item.owner_user_id == caller_id;
        if !is_owner_or_admin {
            if item.visibility != "shared" {
                return Err(NotflixError::Forbidden(
                    "Only the owner or an admin can share private vault items".to_string(),
                ));
            }
            if fetch_user_key_for_item(&tx, caller_id, item_id, item.key_epoch)?.is_none() {
                return Err(NotflixError::Forbidden(
                    "You do not hold a key grant for this vault item".to_string(),
                ));
            }
        }

        let inserted = upsert_key_grants(&tx, item_id, item.key_epoch, grants, is_owner_or_admin)?;
        tx.commit()?;
        Ok(inserted)
    }

    /// Revoke key grants for an item and optionally advance `key_epoch` and replace key grants
    /// (caller must verify owner/admin authorization).
    pub fn revoke_vault_item_keys(
        &self,
        item_id: &str,
        revoke_user_ids: &[String],
        new_key_epoch: Option<i64>,
        replacement_grants: &[VaultItemKeyGrant],
        new_encrypted_metadata: Option<&[u8]>,
    ) -> Result<usize> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some(item) = fetch_vault_item(&tx, item_id)? else {
            return Err(NotflixError::NotFound("Vault item not found".to_string()));
        };
        let target_epoch = match new_key_epoch {
            Some(ep) if ep < item.key_epoch => {
                return Err(NotflixError::Conflict(
                    "new key_epoch cannot be lower than current key_epoch".to_string(),
                ));
            }
            Some(ep) => ep,
            None => item.key_epoch,
        };

        let mut changed = 0usize;
        if target_epoch > item.key_epoch {
            changed += tx
                .prepare_cached("DELETE FROM vault_item_keys WHERE item_id = ?1")?
                .execute(params![item_id])?;
            let now = utc_now();
            tx.prepare_cached(
                "UPDATE vault_items
                 SET key_epoch = ?1,
                     encrypted_metadata = COALESCE(?2, encrypted_metadata),
                     updated_at = ?3
                 WHERE id = ?4",
            )?
            .execute(params![target_epoch, new_encrypted_metadata, &now, item_id])?;
        } else if !revoke_user_ids.is_empty() {
            let mut del = tx.prepare_cached(
                "DELETE FROM vault_item_keys WHERE item_id = ?1 AND user_id = ?2",
            )?;
            for uid in revoke_user_ids {
                changed += del.execute(params![item_id, uid])?;
            }
        }

        if !replacement_grants.is_empty() {
            changed += upsert_key_grants(&tx, item_id, target_epoch, replacement_grants, true)?;
        }

        tx.commit()?;
        Ok(changed)
    }
}
