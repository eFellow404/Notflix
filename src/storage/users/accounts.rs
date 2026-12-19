//! Standard user account CRUD, username/password validation, and legacy detection.

use rusqlite::{params, Connection};
use uuid::Uuid;

use crate::error::{NotflixError, Result};
use crate::storage::schema::map_constraint_err;
use crate::storage::uploads::compute_all_users_storage_bytes;
use crate::storage::NotflixStore;
use crate::util::utc_now;

use super::{
    fetch_user_by_id, fetch_user_by_username, hash_secret, hydrate_user, row_to_user_base,
    validate_quota, verify_secret, UserRecord, UserRole,
};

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
        conn.execute(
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

    /// Return `true` if the database contains any legacy plaintext shows or non-E2EE (`e2ee_version = 0`) users.
    pub fn has_legacy_plaintext_data(&self) -> Result<bool> {
        let conn = self.lock_conn()?;
        let has_shows: i64 = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM shows LIMIT 1)")?
            .query_row([], |row| row.get(0))?;
        if has_shows != 0 {
            return Ok(true);
        }
        let has_legacy_users: i64 = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM users WHERE e2ee_version = 0 LIMIT 1)")?
            .query_row([], |row| row.get(0))?;
        Ok(has_legacy_users != 0)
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
}
