//! Managed-upload storage accounting and resumable chunked upload session persistence.

use std::collections::HashMap;

use chrono::{Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::util::utc_now;

use super::schema::delete_stale_timestamped_rows;
use super::NotflixStore;

/// Persisted chunked/resumable upload session metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadSessionRecord {
    pub id: String,
    pub user_id: String,
    pub batch_id: String,
    pub target_show_id: Option<String>,
    pub show_name: String,
    pub media_type: String,
    pub visibility: String,
    pub relative_path: String,
    pub total_bytes: i64,
    pub received_bytes: i64,
    pub part_path: String,
    pub dest_dir: String,
    pub created_at: String,
    pub updated_at: String,
}

fn row_to_upload_session(row: &Row<'_>) -> rusqlite::Result<UploadSessionRecord> {
    Ok(UploadSessionRecord {
        id: row.get("id")?,
        user_id: row.get("user_id")?,
        batch_id: row.get("batch_id")?,
        target_show_id: row.get("target_show_id")?,
        show_name: row.get("show_name")?,
        media_type: row.get("media_type")?,
        visibility: row.get("visibility")?,
        relative_path: row.get("relative_path")?,
        total_bytes: row.get("total_bytes")?,
        received_bytes: row.get("received_bytes")?,
        part_path: row.get("part_path")?,
        dest_dir: row.get("dest_dir")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn add_grouped_bytes(
    conn: &Connection,
    sql: &str,
    totals: &mut HashMap<String, u64>,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for item in rows {
        let (uid, bytes) = item?;
        let entry = totals.entry(uid).or_insert(0);
        *entry = entry.saturating_add(bytes.max(0) as u64);
    }
    Ok(())
}

pub(super) fn compute_user_storage_bytes(conn: &Connection, user_id: &str) -> Result<u64> {
    let ep_bytes: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(e.file_size), 0)
             FROM episodes e
             INNER JOIN shows s ON s.id = e.show_id
             WHERE s.owner_user_id = ?1 AND s.is_managed_upload = 1",
        )?
        .query_row(params![user_id], |row| row.get(0))?;

    let upload_bytes: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(total_bytes), 0)
             FROM upload_sessions
             WHERE user_id = ?1",
        )?
        .query_row(params![user_id], |row| row.get(0))?;

    let vault_blob_bytes: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(cipher_size), 0)
             FROM vault_blobs
             WHERE owner_user_id = ?1",
        )?
        .query_row(params![user_id], |row| row.get(0))?;

    let vault_upload_bytes: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(total_cipher_bytes), 0)
             FROM vault_upload_sessions
             WHERE user_id = ?1",
        )?
        .query_row(params![user_id], |row| row.get(0))?;

    Ok((ep_bytes.max(0) as u64)
        .saturating_add(upload_bytes.max(0) as u64)
        .saturating_add(vault_blob_bytes.max(0) as u64)
        .saturating_add(vault_upload_bytes.max(0) as u64))
}

pub(super) fn compute_all_users_storage_bytes(conn: &Connection) -> Result<HashMap<String, u64>> {
    let mut totals = HashMap::new();
    add_grouped_bytes(
        conn,
        "SELECT s.owner_user_id, COALESCE(SUM(e.file_size), 0)
         FROM episodes e
         INNER JOIN shows s ON s.id = e.show_id
         WHERE s.owner_user_id IS NOT NULL AND s.is_managed_upload = 1
         GROUP BY s.owner_user_id",
        &mut totals,
    )?;
    add_grouped_bytes(
        conn,
        "SELECT user_id, COALESCE(SUM(total_bytes), 0)
         FROM upload_sessions
         GROUP BY user_id",
        &mut totals,
    )?;
    add_grouped_bytes(
        conn,
        "SELECT owner_user_id, COALESCE(SUM(cipher_size), 0)
         FROM vault_blobs
         GROUP BY owner_user_id",
        &mut totals,
    )?;
    add_grouped_bytes(
        conn,
        "SELECT user_id, COALESCE(SUM(total_cipher_bytes), 0)
         FROM vault_upload_sessions
         GROUP BY user_id",
        &mut totals,
    )?;
    Ok(totals)
}

impl NotflixStore {
    /// Compute total bytes used by `user_id` across managed-upload episodes and active upload sessions.
    pub fn user_storage_bytes(&self, user_id: &str) -> Result<u64> {
        let conn = self.lock_conn()?;
        compute_user_storage_bytes(&conn, user_id)
    }

    /// Persist a new resumable upload session.
    pub fn create_upload_session(&self, rec: &UploadSessionRecord) -> Result<()> {
        let conn = self.lock_conn()?;
        conn.prepare_cached(
            "INSERT INTO upload_sessions (
                id, user_id, batch_id, target_show_id, show_name, media_type, visibility,
                relative_path, total_bytes, received_bytes, part_path, dest_dir,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?
        .execute(params![
            &rec.id,
            &rec.user_id,
            &rec.batch_id,
            &rec.target_show_id,
            &rec.show_name,
            &rec.media_type,
            &rec.visibility,
            &rec.relative_path,
            rec.total_bytes,
            rec.received_bytes,
            &rec.part_path,
            &rec.dest_dir,
            &rec.created_at,
            &rec.updated_at,
        ])?;
        Ok(())
    }

    /// Fetch an upload session by ID.
    pub fn get_upload_session(&self, id: &str) -> Result<Option<UploadSessionRecord>> {
        let conn = self.lock_conn()?;
        let rec = conn
            .prepare_cached("SELECT * FROM upload_sessions WHERE id = ?1")?
            .query_row(params![id], row_to_upload_session)
            .optional()?;
        Ok(rec)
    }

    /// Update `received_bytes` and `updated_at` for an active upload session.
    pub fn update_upload_received(&self, id: &str, received_bytes: i64) -> Result<bool> {
        let conn = self.lock_conn()?;
        let affected = conn
            .prepare_cached(
                "UPDATE upload_sessions SET received_bytes = ?1, updated_at = ?2 WHERE id = ?3",
            )?
            .execute(params![received_bytes.max(0), utc_now(), id])?;
        Ok(affected > 0)
    }

    /// Delete and return an upload session record by ID.
    pub fn delete_upload_session(&self, id: &str) -> Result<Option<UploadSessionRecord>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        let rec = tx
            .prepare_cached("SELECT * FROM upload_sessions WHERE id = ?1")?
            .query_row(params![id], row_to_upload_session)
            .optional()?;
        if rec.is_some() {
            tx.prepare_cached("DELETE FROM upload_sessions WHERE id = ?1")?
                .execute(params![id])?;
        }
        tx.commit()?;
        Ok(rec)
    }

    /// Find an existing upload session for `(user_id, batch_id)` to reuse batch target metadata.
    pub fn find_upload_batch_meta(
        &self,
        user_id: &str,
        batch_id: &str,
    ) -> Result<Option<UploadSessionRecord>> {
        let conn = self.lock_conn()?;
        let rec = conn
            .prepare_cached(
                "SELECT * FROM upload_sessions
                 WHERE user_id = ?1 AND batch_id = ?2
                 ORDER BY created_at DESC
                 LIMIT 1",
            )?
            .query_row(params![user_id, batch_id], row_to_upload_session)
            .optional()?;
        Ok(rec)
    }

    /// Delete upload sessions untouched for more than `max_age_secs` and return their `part_path`s.
    pub fn cleanup_stale_upload_sessions(&self, max_age_secs: i64) -> Result<Vec<String>> {
        let cutoff = Utc::now() - Duration::seconds(max_age_secs.max(0));
        let mut conn = self.lock_conn()?;
        let (_, paths) = delete_stale_timestamped_rows(
            &mut conn,
            "SELECT id, updated_at, part_path FROM upload_sessions",
            "DELETE FROM upload_sessions WHERE id = ?1",
            cutoff,
        )?;
        Ok(paths)
    }
}
