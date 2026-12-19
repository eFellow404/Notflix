//! Session token management and server-level signup/quota settings.

use chrono::{Duration, Utc};
use rand::rngs::OsRng;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::error::{NotflixError, Result};
use crate::storage::schema::{delete_stale_timestamped_rows, is_rfc3339_expired};
use crate::storage::NotflixStore;

use super::{
    encode_hex, fetch_user_by_id, get_setting, hash_secret, hydrate_user, set_setting,
    verify_secret, UserRecord,
};

const SESSION_TTL_DAYS: i64 = 30;
const SETTING_SIGNUP_PASSCODE_HASH: &str = "signup_passcode_hash";
const SETTING_SIGNUP_ENABLED: &str = "signup_enabled";
const SETTING_DEFAULT_QUOTA_BYTES: &str = "default_quota_bytes";

fn generate_session_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    encode_hex(&bytes)
}

fn hash_session_token(raw_token: &str) -> String {
    encode_hex(&Sha256::digest(raw_token.as_bytes()))
}

fn is_signup_flag_on(conn: &Connection) -> Result<bool> {
    Ok(get_setting(conn, SETTING_SIGNUP_ENABLED)?.as_deref() == Some("1"))
}

fn signup_passcode_hash(conn: &Connection) -> Result<Option<String>> {
    Ok(get_setting(conn, SETTING_SIGNUP_PASSCODE_HASH)?.filter(|s| !s.is_empty()))
}

impl NotflixStore {
    /// Create a 30-day session for `user_id` and return the raw 64-character hex bearer/cookie token.
    pub fn create_session(&self, user_id: &str) -> Result<String> {
        let raw_token = generate_session_token();
        let token_hash = hash_session_token(&raw_token);
        let now = Utc::now();
        let created_at = now.to_rfc3339();
        let expires_at = (now + Duration::days(SESSION_TTL_DAYS)).to_rfc3339();

        let conn = self.lock_conn()?;
        conn.prepare_cached(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![&token_hash, user_id, &created_at, &expires_at])?;
        Ok(raw_token)
    }

    /// Resolve a raw session token to its owning [`UserRecord`], deleting the session if expired.
    pub fn lookup_session(&self, raw_token: &str) -> Result<Option<UserRecord>> {
        if raw_token.trim().is_empty() {
            return Ok(None);
        }
        let token_hash = hash_session_token(raw_token);
        let now = Utc::now();

        let conn = self.lock_conn()?;
        let Some((user_id, expires_at)): Option<(String, String)> = conn
            .prepare_cached("SELECT user_id, expires_at FROM sessions WHERE token_hash = ?1")?
            .query_row(params![&token_hash], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
        else {
            return Ok(None);
        };

        if is_rfc3339_expired(&expires_at, now) {
            conn.prepare_cached("DELETE FROM sessions WHERE token_hash = ?1")?
                .execute(params![&token_hash])?;
            return Ok(None);
        }

        fetch_user_by_id(&conn, &user_id)?
            .map(|(u, _)| hydrate_user(&conn, u))
            .transpose()
    }

    /// Revoke a single session by its raw token.
    pub fn delete_session(&self, raw_token: &str) -> Result<()> {
        if raw_token.trim().is_empty() {
            return Ok(());
        }
        let token_hash = hash_session_token(raw_token);
        let conn = self.lock_conn()?;
        conn.prepare_cached("DELETE FROM sessions WHERE token_hash = ?1")?
            .execute(params![&token_hash])?;
        Ok(())
    }

    /// Remove all expired session rows from SQLite and return the number deleted.
    pub fn prune_expired_sessions(&self) -> Result<usize> {
        let now = Utc::now();
        let mut conn = self.lock_conn()?;
        let (deleted, _) = delete_stale_timestamped_rows(
            &mut conn,
            "SELECT token_hash, expires_at, NULL FROM sessions",
            "DELETE FROM sessions WHERE token_hash = ?1",
            now,
        )?;
        Ok(deleted)
    }

    // -----------------------------------------------------------------------
    // Server Settings Helpers
    // -----------------------------------------------------------------------

    /// Hash and store the shared signup passcode and enable self-registration.
    pub fn set_signup_passcode(&self, passcode: &str) -> Result<()> {
        let trimmed = passcode.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 128 {
            return Err(NotflixError::BadRequest(
                "Signup passcode must be between 1 and 128 characters".to_string(),
            ));
        }

        let hash = hash_secret(passcode)?;
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        set_setting(&tx, SETTING_SIGNUP_PASSCODE_HASH, &hash)?;
        set_setting(&tx, SETTING_SIGNUP_ENABLED, "1")?;
        tx.commit()?;
        Ok(())
    }

    /// Verify a candidate signup passcode (returns `false` if signup is disabled or no passcode is set).
    pub fn verify_signup_passcode(&self, passcode: &str) -> Result<bool> {
        if passcode.is_empty() {
            return Ok(false);
        }
        let hash = {
            let conn = self.lock_conn()?;
            if !is_signup_flag_on(&conn)? {
                return Ok(false);
            }
            signup_passcode_hash(&conn)?
        };
        Ok(hash.is_some_and(|h| verify_secret(passcode, &h)))
    }

    /// Enable or disable self-registration via the shared signup passcode.
    pub fn set_signup_enabled(&self, enabled: bool) -> Result<()> {
        let conn = self.lock_conn()?;
        set_setting(
            &conn,
            SETTING_SIGNUP_ENABLED,
            if enabled { "1" } else { "0" },
        )
    }

    /// Disable self-registration and clear any stored signup passcode hash.
    pub fn burn_signup_passcode(&self) -> Result<()> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        set_setting(&tx, SETTING_SIGNUP_ENABLED, "0")?;
        tx.prepare_cached("DELETE FROM server_settings WHERE key = ?1")?
            .execute(params![SETTING_SIGNUP_PASSCODE_HASH])?;
        tx.commit()?;
        Ok(())
    }

    /// Return `true` only if `signup_enabled == "1"` AND a `signup_passcode_hash` is configured.
    pub fn is_signup_enabled(&self) -> Result<bool> {
        let conn = self.lock_conn()?;
        Ok(is_signup_flag_on(&conn)? && signup_passcode_hash(&conn)?.is_some())
    }

    /// Return `true` if a signup passcode hash has been configured.
    pub fn has_signup_passcode(&self) -> Result<bool> {
        let conn = self.lock_conn()?;
        Ok(signup_passcode_hash(&conn)?.is_some())
    }

    /// Return the default per-user storage quota in bytes, if configured.
    pub fn get_default_quota_bytes(&self) -> Result<Option<u64>> {
        let conn = self.lock_conn()?;
        Ok(get_setting(&conn, SETTING_DEFAULT_QUOTA_BYTES)?
            .and_then(|s| s.trim().parse::<u64>().ok()))
    }

    /// Set or clear (`None`) the default per-user storage quota in bytes.
    pub fn set_default_quota_bytes(&self, bytes: Option<u64>) -> Result<()> {
        let conn = self.lock_conn()?;
        match bytes {
            Some(b) => set_setting(&conn, SETTING_DEFAULT_QUOTA_BYTES, &b.to_string()),
            None => {
                conn.prepare_cached("DELETE FROM server_settings WHERE key = ?1")?
                    .execute(params![SETTING_DEFAULT_QUOTA_BYTES])?;
                Ok(())
            }
        }
    }
}
