//! Multi-user accounts, Argon2 password hashing, session tokens, and server settings.

use std::fmt;
use std::str::FromStr;

use argon2::password_hash::rand_core::OsRng as ArgonOsRng;
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use chrono::{Duration, Utc};
use rand::rngs::OsRng;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::util::utc_now;

use super::schema::is_rfc3339_expired;
use super::shows::ShowRecord;
use super::uploads::{compute_all_users_storage_bytes, compute_user_storage_bytes};
use super::NotflixStore;

const SESSION_TTL_DAYS: i64 = 30;
const SETTING_SIGNUP_PASSCODE_HASH: &str = "signup_passcode_hash";
const SETTING_SIGNUP_ENABLED: &str = "signup_enabled";
const SETTING_DEFAULT_QUOTA_BYTES: &str = "default_quota_bytes";

/// Account privilege level for `notflix-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    Admin,
    User,
}

impl UserRole {
    /// Return the canonical database/API string representation (`"admin"` or `"user"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
        }
    }

    /// Parse a role string (`"admin"` or `"user"`, case-insensitive).
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "admin" => Ok(Self::Admin),
            "user" => Ok(Self::User),
            other => Err(NotflixError::BadRequest(format!(
                "Invalid role '{other}': expected 'admin' or 'user'"
            ))),
        }
    }

    /// Return `true` if this role grants administrative privileges.
    pub fn is_admin(&self) -> bool {
        matches!(self, Self::Admin)
    }
}

impl fmt::Display for UserRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UserRole {
    type Err = NotflixError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Public user account record with computed managed-upload storage usage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub role: UserRole,
    pub quota_bytes: Option<i64>,
    pub storage_used_bytes: u64,
    pub created_at: String,
}

/// Authorization and watch-state scope for storage queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserScope {
    Local,
    User { id: String, is_admin: bool },
}

impl UserScope {
    /// Construct a [`UserScope::User`] from an authenticated [`UserRecord`].
    pub fn from_user(user: &UserRecord) -> Self {
        Self::User {
            id: user.id.clone(),
            is_admin: user.role.is_admin(),
        }
    }

    /// Return `true` if running in single-user local mode.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Return `true` for local mode or an authenticated admin user.
    pub fn is_admin(&self) -> bool {
        match self {
            Self::Local => true,
            Self::User { is_admin, .. } => *is_admin,
        }
    }

    /// Return the authenticated user's ID, or `None` in local mode.
    pub fn user_id(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::User { id, .. } => Some(id.as_str()),
        }
    }

    /// Return `true` if this scope is allowed to modify, rescan, reorder, or delete `show`.
    pub fn can_manage_show(&self, show: &ShowRecord) -> bool {
        match self {
            Self::Local => true,
            Self::User { id, is_admin } => {
                *is_admin || show.owner_user_id.as_deref() == Some(id.as_str())
            }
        }
    }

    /// Return `Err(NotflixError::Forbidden)` if this scope cannot manage `show`.
    pub(super) fn ensure_can_manage(&self, show: &ShowRecord, action: &str) -> Result<()> {
        if self.can_manage_show(show) {
            Ok(())
        } else {
            Err(NotflixError::Forbidden(format!(
                "You do not have permission to {action} this show"
            )))
        }
    }

    /// Return `true` if `show` is visible to this scope (`shared` or owned by this user).
    pub fn can_view_show(&self, show: &ShowRecord) -> bool {
        match self {
            Self::Local => true,
            Self::User { id, .. } => {
                show.visibility == "shared" || show.owner_user_id.as_deref() == Some(id.as_str())
            }
        }
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn generate_session_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    encode_hex(&bytes)
}

fn hash_session_token(raw_token: &str) -> String {
    encode_hex(&Sha256::digest(raw_token.as_bytes()))
}

/// Normalize and validate a username (trimmed, lowercased, 2..=32 ASCII `[a-z0-9_.-]`).
pub fn validate_username(raw: &str) -> Result<String> {
    let clean = raw.trim().to_ascii_lowercase();
    if !(2..=32).contains(&clean.len()) {
        return Err(NotflixError::BadRequest(
            "Username must be between 2 and 32 characters".to_string(),
        ));
    }
    if !clean
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(NotflixError::BadRequest(
            "Username may only contain letters, numbers, '_', '-', and '.'".to_string(),
        ));
    }
    Ok(clean)
}

/// Validate a plaintext password (6..=128 characters).
pub fn validate_password(password: &str) -> Result<()> {
    if !(6..=128).contains(&password.chars().count()) {
        return Err(NotflixError::BadRequest(
            "Password must be between 6 and 128 characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_quota(quota_bytes: Option<i64>) -> Result<()> {
    if quota_bytes.is_some_and(|q| q < 0) {
        return Err(NotflixError::BadRequest(
            "quota_bytes cannot be negative".to_string(),
        ));
    }
    Ok(())
}

fn hash_secret(secret: &str) -> Result<String> {
    let salt = SaltString::generate(&mut ArgonOsRng);
    Argon2::default()
        .hash_password(secret.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| NotflixError::Internal(format!("Password hashing failed: {e}")))
}

fn verify_secret(secret: &str, stored_hash: &str) -> bool {
    PasswordHash::new(stored_hash).ok().is_some_and(|parsed| {
        Argon2::default()
            .verify_password(secret.as_bytes(), &parsed)
            .is_ok()
    })
}

fn row_to_user_base(row: &Row<'_>) -> rusqlite::Result<(UserRecord, String)> {
    let role_str: String = row.get("role")?;
    let role = if role_str.eq_ignore_ascii_case("admin") {
        UserRole::Admin
    } else {
        UserRole::User
    };
    let password_hash: String = row.get("password_hash")?;
    let record = UserRecord {
        id: row.get("id")?,
        username: row.get("username")?,
        role,
        quota_bytes: row.get("quota_bytes")?,
        storage_used_bytes: 0,
        created_at: row.get("created_at")?,
    };
    Ok((record, password_hash))
}

fn fetch_user_by_id(conn: &Connection, user_id: &str) -> Result<Option<(UserRecord, String)>> {
    Ok(conn
        .prepare_cached("SELECT * FROM users WHERE id = ?1")?
        .query_row(params![user_id], row_to_user_base)
        .optional()?)
}

fn fetch_user_by_username(
    conn: &Connection,
    clean_username: &str,
) -> Result<Option<(UserRecord, String)>> {
    Ok(conn
        .prepare_cached("SELECT * FROM users WHERE username = ?1")?
        .query_row(params![clean_username], row_to_user_base)
        .optional()?)
}

fn hydrate_user(conn: &Connection, mut user: UserRecord) -> Result<UserRecord> {
    user.storage_used_bytes = compute_user_storage_bytes(conn, &user.id)?;
    Ok(user)
}

fn ensure_not_last_admin(conn: &Connection, action: &str) -> Result<()> {
    let admin_count: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM users WHERE role = 'admin'")?
        .query_row([], |row| row.get(0))?;
    if admin_count <= 1 {
        return Err(NotflixError::BadRequest(format!(
            "Cannot {action} the last remaining admin"
        )));
    }
    Ok(())
}

fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT value FROM server_settings WHERE key = ?1")?
        .query_row(params![key], |row| row.get::<_, String>(0))
        .optional()?)
}

fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO server_settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?
    .execute(params![key, value])?;
    Ok(())
}

fn is_signup_flag_on(conn: &Connection) -> Result<bool> {
    Ok(get_setting(conn, SETTING_SIGNUP_ENABLED)?.as_deref() == Some("1"))
}

fn signup_passcode_hash(conn: &Connection) -> Result<Option<String>> {
    Ok(get_setting(conn, SETTING_SIGNUP_PASSCODE_HASH)?.filter(|s| !s.is_empty()))
}

impl NotflixStore {
    /// Return the total number of registered user accounts.
    pub fn user_count(&self) -> Result<usize> {
        let conn = self.lock_conn()?;
        let count: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM users")?
            .query_row([], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }

    /// Create a new user account with an Argon2id-hashed password.
    pub fn create_user(
        &self,
        username: &str,
        password: &str,
        role: UserRole,
        quota_bytes: Option<i64>,
    ) -> Result<UserRecord> {
        let clean_username = validate_username(username)?;
        validate_password(password)?;
        validate_quota(quota_bytes)?;

        // Hash outside the SQLite lock so Argon2 CPU work never blocks DB readers/writers.
        let password_hash = hash_secret(password)?;
        let id = Uuid::new_v4().to_string();
        let created_at = utc_now();

        let conn = self.lock_conn()?;
        let res = conn.execute(
            "INSERT INTO users (id, username, password_hash, role, quota_bytes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &id,
                &clean_username,
                &password_hash,
                role.as_str(),
                quota_bytes,
                &created_at,
            ],
        );
        if let Err(err) = res {
            if matches!(
                err,
                rusqlite::Error::SqliteFailure(ref f, _)
                    if f.code == rusqlite::ErrorCode::ConstraintViolation
            ) {
                return Err(NotflixError::Conflict(format!(
                    "Username '{clean_username}' is already taken"
                )));
            }
            return Err(NotflixError::Database(err));
        }

        Ok(UserRecord {
            id,
            username: clean_username,
            role,
            quota_bytes,
            storage_used_bytes: 0,
            created_at,
        })
    }

    /// Verify a username and password against stored Argon2 hashes.
    pub fn authenticate_user(&self, username: &str, password: &str) -> Result<Option<UserRecord>> {
        let clean = username.trim().to_ascii_lowercase();
        if clean.is_empty() || password.is_empty() {
            return Ok(None);
        }

        let found = {
            let conn = self.lock_conn()?;
            fetch_user_by_username(&conn, &clean)?
        };
        let Some((mut user, password_hash)) = found else {
            return Ok(None);
        };
        if !verify_secret(password, &password_hash) {
            return Ok(None);
        }

        user.storage_used_bytes = self.user_storage_bytes(&user.id)?;
        Ok(Some(user))
    }

    /// Fetch a user account by ID (including computed `storage_used_bytes`).
    pub fn get_user(&self, user_id: &str) -> Result<Option<UserRecord>> {
        let conn = self.lock_conn()?;
        fetch_user_by_id(&conn, user_id)?
            .map(|(u, _)| hydrate_user(&conn, u))
            .transpose()
    }

    /// Fetch a user account by username (case-insensitive, including computed `storage_used_bytes`).
    pub fn get_user_by_username(&self, username: &str) -> Result<Option<UserRecord>> {
        let clean = username.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return Ok(None);
        }
        let conn = self.lock_conn()?;
        fetch_user_by_username(&conn, &clean)?
            .map(|(u, _)| hydrate_user(&conn, u))
            .transpose()
    }

    /// Return all registered users ordered by creation time, populated with `storage_used_bytes`.
    pub fn list_users(&self) -> Result<Vec<UserRecord>> {
        let conn = self.lock_conn()?;
        let mut stmt =
            conn.prepare_cached("SELECT * FROM users ORDER BY created_at ASC, username ASC")?;
        let mut users: Vec<UserRecord> = stmt
            .query_map([], row_to_user_base)?
            .map(|res| res.map(|(u, _)| u))
            .collect::<std::result::Result<Vec<_>, _>>()?;

        if !users.is_empty() {
            let mut usage = compute_all_users_storage_bytes(&conn)?;
            for user in &mut users {
                user.storage_used_bytes = usage.remove(&user.id).unwrap_or(0);
            }
        }
        Ok(users)
    }

    /// Directly replace a user's password hash (administrative or recovery path).
    pub fn update_user_password(&self, user_id: &str, new_password: &str) -> Result<bool> {
        validate_password(new_password)?;
        let password_hash = hash_secret(new_password)?;
        let conn = self.lock_conn()?;
        let affected = conn
            .prepare_cached("UPDATE users SET password_hash = ?1 WHERE id = ?2")?
            .execute(params![&password_hash, user_id])?;
        Ok(affected > 0)
    }

    /// Change a user's password after verifying their current password.
    ///
    /// Returns `Ok(false)` if the user does not exist or `current_password` does not match.
    pub fn change_user_password(
        &self,
        user_id: &str,
        current_password: &str,
        new_password: &str,
    ) -> Result<bool> {
        let stored_hash = {
            let conn = self.lock_conn()?;
            fetch_user_by_id(&conn, user_id)?.map(|(_, hash)| hash)
        };
        let Some(stored_hash) = stored_hash else {
            return Ok(false);
        };
        if !verify_secret(current_password, &stored_hash) {
            return Ok(false);
        }
        self.update_user_password(user_id, new_password)
    }

    /// Administratively update a user's password, role, and/or storage quota.
    ///
    /// Prevents demoting the last remaining admin.
    pub fn update_user_admin(
        &self,
        user_id: &str,
        password: Option<&str>,
        role: Option<UserRole>,
        quota_bytes: Option<Option<i64>>,
    ) -> Result<Option<UserRecord>> {
        if let Some(q) = quota_bytes {
            validate_quota(q)?;
        }
        let new_hash = password
            .map(|pw| {
                validate_password(pw)?;
                hash_secret(pw)
            })
            .transpose()?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some((mut user, _)) = fetch_user_by_id(&tx, user_id)? else {
            return Ok(None);
        };

        if let Some(new_role) = role {
            if user.role.is_admin() && !new_role.is_admin() {
                ensure_not_last_admin(&tx, "demote")?;
            }
            user.role = new_role;
        }
        if let Some(new_quota) = quota_bytes {
            user.quota_bytes = new_quota;
        }

        tx.prepare_cached(
            "UPDATE users
             SET password_hash = COALESCE(?1, password_hash),
                 role = ?2,
                 quota_bytes = ?3
             WHERE id = ?4",
        )?
        .execute(params![
            new_hash.as_deref(),
            user.role.as_str(),
            user.quota_bytes,
            user_id,
        ])?;

        let updated = hydrate_user(&tx, user)?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Delete a user account (and cascade sessions/watch-state/upload-sessions).
    ///
    /// Returns [`NotflixError::BadRequest`] if deleting the last remaining admin.
    pub fn delete_user(&self, user_id: &str) -> Result<bool> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;

        let Some((user, _)) = fetch_user_by_id(&tx, user_id)? else {
            return Ok(false);
        };
        if user.role.is_admin() {
            ensure_not_last_admin(&tx, "delete")?;
        }

        let affected = tx
            .prepare_cached("DELETE FROM users WHERE id = ?1")?
            .execute(params![user_id])?;
        tx.commit()?;
        Ok(affected > 0)
    }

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
        let tx = conn.transaction()?;

        let expired: Vec<String> = tx
            .prepare_cached("SELECT token_hash, expires_at FROM sessions")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .filter_map(|row| match row {
                Ok((hash, expires_at)) if is_rfc3339_expired(&expires_at, now) => Some(Ok(hash)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut deleted = 0usize;
        if !expired.is_empty() {
            let mut del = tx.prepare_cached("DELETE FROM sessions WHERE token_hash = ?1")?;
            for hash in &expired {
                deleted += del.execute(params![hash])?;
            }
        }
        tx.commit()?;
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
