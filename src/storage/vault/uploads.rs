//! Staged ciphertext vault upload session persistence.

use std::collections::HashSet;

use chrono::{Duration, Utc};
use rusqlite::{params, OptionalExtension, Transaction};

use crate::error::{NotflixError, Result};
use crate::storage::schema::delete_stale_timestamped_rows;
use crate::storage::NotflixStore;
use crate::util::utc_now;

use super::{row_to_vault_upload, VaultUploadSessionRecord};

pub(super) fn commit_completed_uploads(
    tx: &Transaction<'_>,
    owner_user_id: &str,
    item_id: &str,
    upload_ids: &[String],
    now: &str,
) -> Result<()> {
    let mut seen = HashSet::new();
    for upload_id in upload_ids {
        if !seen.insert(upload_id.as_str()) {
            continue;
        }
        let session = tx
            .prepare_cached("SELECT * FROM vault_upload_sessions WHERE id = ?1")?
            .query_row(params![upload_id], row_to_vault_upload)
            .optional()?
            .ok_or_else(|| {
                NotflixError::NotFound(format!("Vault upload session '{upload_id}' not found"))
            })?;
        if session.user_id != owner_user_id {
            return Err(NotflixError::Forbidden(
                "You do not own this vault upload session".to_string(),
            ));
        }
        if session.status != "completed" || session.received_bytes != session.total_cipher_bytes {
            return Err(NotflixError::BadRequest(format!(
                "Vault upload session '{upload_id}' is not completed"
            )));
        }
        if let Some(ref target_item) = session.item_id {
            if target_item != item_id {
                return Err(NotflixError::BadRequest(format!(
                    "Vault upload session '{upload_id}' belongs to a different item"
                )));
            }
        }
        tx.prepare_cached(
            "INSERT INTO vault_blobs (
                id, item_id, owner_user_id, blob_kind, cipher_size, plain_size,
                chunk_size, header_bytes, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?
        .execute(params![
            &session.blob_id,
            item_id,
            owner_user_id,
            &session.blob_kind,
            session.total_cipher_bytes,
            session.plain_size,
            session.chunk_size,
            &session.header_bytes,
            now,
        ])?;
        tx.prepare_cached("DELETE FROM vault_upload_sessions WHERE id = ?1")?
            .execute(params![upload_id])?;
    }
    Ok(())
}

impl NotflixStore {
    /// Persist a new staged ciphertext upload session.
    pub fn create_vault_upload_session(&self, rec: &VaultUploadSessionRecord) -> Result<()> {
        let conn = self.lock_conn()?;
        conn.prepare_cached(
            "INSERT INTO vault_upload_sessions (
                id, user_id, blob_id, item_id, blob_kind, total_cipher_bytes,
                received_bytes, plain_size, chunk_size, header_bytes, part_path,
                status, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?
        .execute(params![
            &rec.id,
            &rec.user_id,
            &rec.blob_id,
            &rec.item_id,
            &rec.blob_kind,
            rec.total_cipher_bytes,
            rec.received_bytes,
            rec.plain_size,
            rec.chunk_size,
            &rec.header_bytes,
            &rec.part_path,
            &rec.status,
            &rec.created_at,
            &rec.updated_at,
        ])?;
        Ok(())
    }

    /// Fetch a vault upload session by ID.
    pub fn get_vault_upload_session(&self, id: &str) -> Result<Option<VaultUploadSessionRecord>> {
        let conn = self.lock_conn()?;
        let rec = conn
            .prepare_cached("SELECT * FROM vault_upload_sessions WHERE id = ?1")?
            .query_row(params![id], row_to_vault_upload)
            .optional()?;
        Ok(rec)
    }

    /// Update `received_bytes` and `updated_at` for an active vault upload session.
    pub fn update_vault_upload_received(&self, id: &str, received_bytes: i64) -> Result<bool> {
        let conn = self.lock_conn()?;
        let affected = conn
            .prepare_cached(
                "UPDATE vault_upload_sessions
                 SET received_bytes = ?1, updated_at = ?2
                 WHERE id = ?3 AND status = 'uploading'",
            )?
            .execute(params![received_bytes.max(0), utc_now(), id])?;
        Ok(affected > 0)
    }

    /// Mark a vault upload session as completed after its ciphertext file has been moved into
    /// `<media-root>/vault/<blob_id>.enc`.
    pub fn finalize_vault_upload_blob(&self, id: &str, final_enc_path: &str) -> Result<bool> {
        let conn = self.lock_conn()?;
        let affected = conn
            .prepare_cached(
                "UPDATE vault_upload_sessions
                 SET status = 'completed', part_path = ?1, updated_at = ?2
                 WHERE id = ?3 AND status = 'uploading' AND received_bytes = total_cipher_bytes",
            )?
            .execute(params![final_enc_path, utc_now(), id])?;
        Ok(affected > 0)
    }

    /// Delete and return a vault upload session by ID.
    pub fn delete_vault_upload_session(
        &self,
        id: &str,
    ) -> Result<Option<VaultUploadSessionRecord>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        let rec = tx
            .prepare_cached("SELECT * FROM vault_upload_sessions WHERE id = ?1")?
            .query_row(params![id], row_to_vault_upload)
            .optional()?;
        if rec.is_some() {
            tx.prepare_cached("DELETE FROM vault_upload_sessions WHERE id = ?1")?
                .execute(params![id])?;
        }
        tx.commit()?;
        Ok(rec)
    }

    /// Delete stale uncommitted vault upload sessions older than `max_age_secs` and return their
    /// on-disk file paths (`.part` or uncommitted `.enc`).
    pub fn list_stale_vault_upload_sessions(&self, max_age_secs: i64) -> Result<Vec<String>> {
        let cutoff = Utc::now() - Duration::seconds(max_age_secs.max(0));
        let mut conn = self.lock_conn()?;
        let (_, paths) = delete_stale_timestamped_rows(
            &mut conn,
            "SELECT id, updated_at, part_path FROM vault_upload_sessions",
            "DELETE FROM vault_upload_sessions WHERE id = ?1",
            cutoff,
        )?;
        Ok(paths)
    }
}
