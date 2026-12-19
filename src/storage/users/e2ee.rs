//! Zero-knowledge E2EE user accounts, split-KDF metadata, and PQ public key directory.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::storage::schema::map_constraint_err;
use crate::storage::NotflixStore;
use crate::util::utc_now;

use super::accounts::validate_username;
use super::{
    encode_hex, get_setting, hash_secret, row_to_user_base, set_setting, validate_quota,
    verify_secret, UserRecord, UserRole,
};

const SETTING_SERVER_PEPPER: &str = "server_pepper";

/// Default KDF parameters returned for unknown usernames to prevent account enumeration.
pub const DEFAULT_KDF_PARAMS: &str = r#"{"m":65536,"t":3,"p":1}"#;

const MAX_PQ_PUBLIC_KEY_BYTES: usize = 64 * 1024;
const MAX_ENCRYPTED_PRIVATE_KEY_BYTES: usize = 128 * 1024;

/// Per-user zero-knowledge E2EE cryptographic bundle (binary fields base64url no-pad encoded).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserCryptoBundle {
    pub kdf_salt: String,
    pub kdf_params: String,
    pub pq_public_key: String,
    pub encrypted_private_key: String,
    pub e2ee_version: i64,
}

/// Directory entry exposing a user's post-quantum public key for client-side vault sharing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserPublicKeyEntry {
    pub user_id: String,
    pub username: String,
    pub pq_public_key: String,
}

/// Validate a client-derived split-KDF authentication secret (16..=512 characters).
pub fn validate_auth_secret(auth_secret: &str) -> Result<()> {
    let len = auth_secret.len();
    if !(16..=512).contains(&len) || auth_secret.chars().any(char::is_control) {
        return Err(NotflixError::BadRequest(
            "auth_secret must be between 16 and 512 printable characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_kdf_fields(kdf_salt: &str, kdf_params: &str) -> Result<()> {
    if kdf_salt.trim().is_empty() || kdf_salt.len() > 256 {
        return Err(NotflixError::BadRequest(
            "kdf_salt must be a non-empty string up to 256 characters".to_string(),
        ));
    }
    let trimmed_params = kdf_params.trim();
    if trimmed_params.is_empty() || trimmed_params.len() > 512 {
        return Err(NotflixError::BadRequest(
            "kdf_params must be a valid JSON object up to 512 characters".to_string(),
        ));
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed_params)
        .map_err(|_| NotflixError::BadRequest("kdf_params must be valid JSON".to_string()))?;
    if !parsed.is_object() {
        return Err(NotflixError::BadRequest(
            "kdf_params must be a JSON object".to_string(),
        ));
    }
    Ok(())
}

fn validate_pq_public_key_bytes(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_PQ_PUBLIC_KEY_BYTES {
        return Err(NotflixError::BadRequest(
            "pq_public_key must be non-empty and at most 64 KiB".to_string(),
        ));
    }
    Ok(())
}

fn validate_encrypted_private_key_bytes(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_ENCRYPTED_PRIVATE_KEY_BYTES {
        return Err(NotflixError::BadRequest(
            "encrypted_private_key must be non-empty and at most 128 KiB".to_string(),
        ));
    }
    Ok(())
}

fn row_to_crypto_bundle(row: &Row<'_>) -> rusqlite::Result<Option<UserCryptoBundle>> {
    let e2ee_version: i64 = row.get::<_, Option<i64>>("e2ee_version")?.unwrap_or(0);
    if e2ee_version < 1 {
        return Ok(None);
    }
    let kdf_salt: Option<String> = row.get("kdf_salt")?;
    let kdf_params: Option<String> = row.get("kdf_params")?;
    let pq_public_key: Option<Vec<u8>> = row.get("pq_public_key")?;
    let encrypted_private_key: Option<Vec<u8>> = row.get("encrypted_private_key")?;
    match (kdf_salt, kdf_params, pq_public_key, encrypted_private_key) {
        (Some(salt), Some(params), Some(pk), Some(sk))
            if !salt.is_empty() && !params.is_empty() && !pk.is_empty() && !sk.is_empty() =>
        {
            Ok(Some(UserCryptoBundle {
                kdf_salt: salt,
                kdf_params: params,
                pq_public_key: URL_SAFE_NO_PAD.encode(pk),
                encrypted_private_key: URL_SAFE_NO_PAD.encode(sk),
                e2ee_version,
            }))
        }
        _ => Ok(None),
    }
}

fn get_or_create_server_pepper(conn: &Connection) -> Result<String> {
    if let Some(existing) = get_setting(conn, SETTING_SERVER_PEPPER)? {
        if existing.len() >= 32 {
            return Ok(existing);
        }
    }
    let mut raw = [0u8; 32];
    OsRng.fill_bytes(&mut raw);
    let pepper = encode_hex(&raw);
    set_setting(conn, SETTING_SERVER_PEPPER, &pepper)?;
    Ok(pepper)
}

fn dummy_salt_for_username(pepper: &str, clean_username: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(pepper.as_bytes());
    hasher.update(b":");
    hasher.update(clean_username.as_bytes());
    let digest = hasher.finalize();
    URL_SAFE_NO_PAD.encode(&digest[..16])
}

/// Fetch all E2EE-enabled users' post-quantum public keys ordered by creation time.
pub(in crate::storage) fn fetch_user_public_keys(
    conn: &Connection,
) -> Result<Vec<UserPublicKeyEntry>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, username, pq_public_key
         FROM users
         WHERE e2ee_version >= 1 AND pq_public_key IS NOT NULL
         ORDER BY created_at ASC, username ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            let pk: Vec<u8> = row.get(2)?;
            Ok(UserPublicKeyEntry {
                user_id: row.get(0)?,
                username: row.get(1)?,
                pq_public_key: URL_SAFE_NO_PAD.encode(pk),
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

impl NotflixStore {
    /// Create a zero-knowledge E2EE user account storing an Argon2id hash of the client-derived
    /// `auth_secret` alongside the user's KDF metadata and encrypted PQ key bundle (`e2ee_version = 1`).
    #[allow(clippy::too_many_arguments)]
    pub fn create_e2ee_user(
        &self,
        username: &str,
        auth_secret: &str,
        kdf_salt: &str,
        kdf_params: &str,
        pq_public_key_bytes: &[u8],
        encrypted_private_key_bytes: &[u8],
        role: UserRole,
        quota_bytes: Option<i64>,
    ) -> Result<UserRecord> {
        let clean_username = validate_username(username)?;
        validate_auth_secret(auth_secret)?;
        validate_kdf_fields(kdf_salt, kdf_params)?;
        validate_pq_public_key_bytes(pq_public_key_bytes)?;
        validate_encrypted_private_key_bytes(encrypted_private_key_bytes)?;
        validate_quota(quota_bytes)?;

        // Hash outside the SQLite lock so Argon2 CPU work never blocks DB readers/writers.
        let secret_hash = hash_secret(auth_secret)?;
        let id = Uuid::new_v4().to_string();
        let created_at = utc_now();

        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT INTO users (
                id, username, password_hash, role, quota_bytes, created_at,
                kdf_salt, kdf_params, pq_public_key, encrypted_private_key, e2ee_version
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1)",
            params![
                &id,
                &clean_username,
                &secret_hash,
                role.as_str(),
                quota_bytes,
                &created_at,
                kdf_salt.trim(),
                kdf_params.trim(),
                pq_public_key_bytes,
                encrypted_private_key_bytes,
            ],
        )
        .map_err(|err| {
            map_constraint_err(err, || {
                format!("Username '{clean_username}' is already taken")
            })
        })?;

        Ok(UserRecord {
            id,
            username: clean_username,
            role,
            quota_bytes,
            storage_used_bytes: 0,
            created_at,
        })
    }

    /// Verify a split-KDF `auth_secret` for an E2EE user (`e2ee_version >= 1`).
    pub fn verify_e2ee_credentials(
        &self,
        username: &str,
        auth_secret: &str,
    ) -> Result<Option<(UserRecord, UserCryptoBundle)>> {
        let clean = username.trim().to_ascii_lowercase();
        if clean.is_empty() || auth_secret.is_empty() {
            return Ok(None);
        }

        let found = {
            let conn = self.lock_conn()?;
            let mut stmt = conn
                .prepare_cached("SELECT * FROM users WHERE username = ?1 AND e2ee_version >= 1")?;
            stmt.query_row(params![&clean], |row| {
                let (user, hash) = row_to_user_base(row)?;
                let bundle = row_to_crypto_bundle(row)?;
                Ok((user, hash, bundle))
            })
            .optional()?
        };
        let Some((mut user, stored_hash, Some(bundle))) = found else {
            return Ok(None);
        };
        if !verify_secret(auth_secret, &stored_hash) {
            return Ok(None);
        }

        user.storage_used_bytes = self.user_storage_bytes(&user.id)?;
        Ok(Some((user, bundle)))
    }

    /// Return a user's stored KDF salt and params, or a deterministic peppered dummy 16-byte salt
    /// with default params when the username does not exist (preventing account enumeration).
    pub fn get_user_kdf_params_or_dummy(&self, username: &str) -> Result<(String, String)> {
        let clean = username.trim().to_ascii_lowercase();
        let conn = self.lock_conn()?;
        if !clean.is_empty() {
            let row: Option<(Option<String>, Option<String>, i64)> = conn
                .prepare_cached(
                    "SELECT kdf_salt, kdf_params, e2ee_version FROM users WHERE username = ?1",
                )?
                .query_row(params![&clean], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            if let Some((Some(salt), Some(params), ver)) = row {
                if ver >= 1 && !salt.is_empty() && !params.is_empty() {
                    return Ok((salt, params));
                }
            }
        }
        let pepper = get_or_create_server_pepper(&conn)?;
        Ok((
            dummy_salt_for_username(&pepper, &clean),
            DEFAULT_KDF_PARAMS.to_string(),
        ))
    }

    /// Fetch an E2EE user's stored cryptographic bundle by user ID.
    pub fn get_user_crypto_bundle(&self, user_id: &str) -> Result<Option<UserCryptoBundle>> {
        let conn = self.lock_conn()?;
        let found = conn
            .prepare_cached(
                "SELECT kdf_salt, kdf_params, pq_public_key, encrypted_private_key, e2ee_version
                 FROM users
                 WHERE id = ?1",
            )?
            .query_row(params![user_id], row_to_crypto_bundle)
            .optional()?;
        Ok(found.flatten())
    }

    /// Atomically replace an E2EE user's `auth_secret` hash, KDF salt/params, and re-wrapped private key.
    pub fn update_e2ee_user_password(
        &self,
        user_id: &str,
        new_auth_secret: &str,
        new_kdf_salt: &str,
        new_kdf_params: &str,
        new_encrypted_private_key_bytes: &[u8],
    ) -> Result<bool> {
        validate_auth_secret(new_auth_secret)?;
        validate_kdf_fields(new_kdf_salt, new_kdf_params)?;
        validate_encrypted_private_key_bytes(new_encrypted_private_key_bytes)?;

        let new_hash = hash_secret(new_auth_secret)?;
        let conn = self.lock_conn()?;
        let affected = conn
            .prepare_cached(
                "UPDATE users
                 SET password_hash = ?1,
                     kdf_salt = ?2,
                     kdf_params = ?3,
                     encrypted_private_key = ?4
                 WHERE id = ?5 AND e2ee_version >= 1",
            )?
            .execute(params![
                &new_hash,
                new_kdf_salt.trim(),
                new_kdf_params.trim(),
                new_encrypted_private_key_bytes,
                user_id,
            ])?;
        Ok(affected > 0)
    }

    /// Verify `current_auth_secret` and atomically rotate an E2EE user's credentials and wrapped key.
    pub fn change_e2ee_user_password(
        &self,
        user_id: &str,
        current_auth_secret: &str,
        new_auth_secret: &str,
        new_kdf_salt: &str,
        new_kdf_params: &str,
        new_encrypted_private_key_bytes: &[u8],
    ) -> Result<bool> {
        let stored_hash = {
            let conn = self.lock_conn()?;
            let mut stmt = conn.prepare_cached(
                "SELECT password_hash FROM users WHERE id = ?1 AND e2ee_version >= 1",
            )?;
            stmt.query_row(params![user_id], |r| r.get::<_, String>(0))
                .optional()?
        };
        let Some(stored_hash) = stored_hash else {
            return Ok(false);
        };
        if !verify_secret(current_auth_secret, &stored_hash) {
            return Ok(false);
        }
        self.update_e2ee_user_password(
            user_id,
            new_auth_secret,
            new_kdf_salt,
            new_kdf_params,
            new_encrypted_private_key_bytes,
        )
    }

    /// List public post-quantum keys for all E2EE-enabled users (for client-side key wrapping).
    pub fn list_user_public_keys(&self) -> Result<Vec<UserPublicKeyEntry>> {
        let conn = self.lock_conn()?;
        fetch_user_public_keys(&conn)
    }
}
