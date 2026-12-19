//! Multi-user accounts, Argon2 password hashing, session tokens, and server settings.

mod accounts;
mod e2ee;
mod sessions;

use std::fmt;
use std::str::FromStr;

use argon2::password_hash::rand_core::OsRng as ArgonOsRng;
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::error::{NotflixError, Result};
use crate::storage::shows::ShowRecord;
use crate::storage::uploads::compute_user_storage_bytes;

pub use accounts::{validate_password, validate_username};
pub(in crate::storage) use e2ee::fetch_user_public_keys;
pub use e2ee::{validate_auth_secret, UserCryptoBundle, UserPublicKeyEntry, DEFAULT_KDF_PARAMS};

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
    pub(in crate::storage) fn ensure_can_manage(
        &self,
        show: &ShowRecord,
        action: &str,
    ) -> Result<()> {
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

pub(super) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(super) fn validate_quota(quota_bytes: Option<i64>) -> Result<()> {
    if quota_bytes.is_some_and(|q| q < 0) {
        return Err(NotflixError::BadRequest(
            "quota_bytes cannot be negative".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn hash_secret(secret: &str) -> Result<String> {
    let salt = SaltString::generate(&mut ArgonOsRng);
    Argon2::default()
        .hash_password(secret.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| NotflixError::Internal(format!("Password hashing failed: {e}")))
}

pub(super) fn verify_secret(secret: &str, stored_hash: &str) -> bool {
    PasswordHash::new(stored_hash).ok().is_some_and(|parsed| {
        Argon2::default()
            .verify_password(secret.as_bytes(), &parsed)
            .is_ok()
    })
}

pub(super) fn row_to_user_base(row: &Row<'_>) -> rusqlite::Result<(UserRecord, String)> {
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

pub(super) fn fetch_user_by_id(
    conn: &Connection,
    user_id: &str,
) -> Result<Option<(UserRecord, String)>> {
    Ok(conn
        .prepare_cached("SELECT * FROM users WHERE id = ?1")?
        .query_row(params![user_id], row_to_user_base)
        .optional()?)
}

pub(super) fn fetch_user_by_username(
    conn: &Connection,
    clean_username: &str,
) -> Result<Option<(UserRecord, String)>> {
    Ok(conn
        .prepare_cached("SELECT * FROM users WHERE username = ?1")?
        .query_row(params![clean_username], row_to_user_base)
        .optional()?)
}

pub(super) fn hydrate_user(conn: &Connection, mut user: UserRecord) -> Result<UserRecord> {
    user.storage_used_bytes = compute_user_storage_bytes(conn, &user.id)?;
    Ok(user)
}

pub(super) fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT value FROM server_settings WHERE key = ?1")?
        .query_row(params![key], |row| row.get::<_, String>(0))
        .optional()?)
}

pub(super) fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO server_settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?
    .execute(params![key, value])?;
    Ok(())
}
