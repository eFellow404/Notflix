use chrono::{Duration, Utc};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use notflix::error::NotflixError;
use notflix::storage::{NotflixStore, UserRole};

use crate::common::open_temp_store;

#[test]
fn non_destructive_migration_from_legacy_db() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("legacy.db");

    // Create a pre-multi-user legacy schema with one show and one episode.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE shows (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                folder_path TEXT NOT NULL UNIQUE,
                head_episode_id TEXT,
                tail_episode_id TEXT,
                current_episode_id TEXT,
                manual_order INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                last_scanned_at TEXT NOT NULL,
                last_watched_at TEXT
            );
            CREATE TABLE episodes (
                id TEXT PRIMARY KEY,
                show_id TEXT NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
                file_path TEXT NOT NULL,
                relative_path TEXT NOT NULL,
                filename TEXT NOT NULL,
                title TEXT NOT NULL,
                season INTEGER,
                episode_number INTEGER,
                disc INTEGER,
                is_extra INTEGER NOT NULL DEFAULT 0,
                confidence REAL NOT NULL DEFAULT 0.0,
                sort_reason TEXT NOT NULL DEFAULT '',
                prev_episode_id TEXT,
                next_episode_id TEXT,
                position_sec REAL NOT NULL DEFAULT 0.0,
                duration_sec REAL NOT NULL DEFAULT 0.0,
                watched INTEGER NOT NULL DEFAULT 0,
                file_size INTEGER NOT NULL DEFAULT 0,
                UNIQUE(show_id, relative_path)
            );
            INSERT INTO shows (
                id, name, folder_path, head_episode_id, tail_episode_id, current_episode_id,
                manual_order, created_at, last_scanned_at, last_watched_at
            ) VALUES (
                'show-legacy', 'Legacy Show', '/tmp/legacy', 'ep-legacy', 'ep-legacy', 'ep-legacy',
                0, '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z', NULL
            );
            INSERT INTO episodes (
                id, show_id, file_path, relative_path, filename, title,
                position_sec, duration_sec, watched, file_size
            ) VALUES (
                'ep-legacy', 'show-legacy', '/tmp/legacy/S01E01.mp4', 'S01E01.mp4', 'S01E01.mp4',
                'Pilot', 120.0, 1200.0, 0, 4096
            );
            "#,
        )
        .unwrap();
    }

    // Opening with NotflixStore must migrate non-destructively.
    let store = NotflixStore::new(Some(db_path)).unwrap();
    let (show, ll) = store.get_show("show-legacy").unwrap().unwrap();
    assert_eq!(show.name, "Legacy Show");
    assert_eq!(show.media_type, "tv");
    assert_eq!(show.visibility, "shared");
    assert!(show.owner_user_id.is_none());
    assert!(!show.is_managed_upload);
    assert!(show.can_manage);
    assert_eq!(ll.len(), 1);
    assert_eq!(ll.current().unwrap().position_sec, 120.0);

    // New multi-user tables are ready to use immediately.
    assert_eq!(store.user_count().unwrap(), 0);
    let admin = store
        .create_user("AdminUser", "secret123", UserRole::Admin, None)
        .unwrap();
    assert_eq!(admin.username, "adminuser");
    assert_eq!(store.user_count().unwrap(), 1);
}

#[test]
fn user_crud_auth_sessions_and_last_admin_protection() {
    let (_tmp, store) = open_temp_store();

    // Validation checks
    assert!(matches!(
        store.create_user("a", "password", UserRole::User, None),
        Err(NotflixError::BadRequest(_))
    ));
    assert!(matches!(
        store.create_user("bad name!", "password", UserRole::User, None),
        Err(NotflixError::BadRequest(_))
    ));
    assert!(matches!(
        store.create_user("valid_user", "short", UserRole::User, None),
        Err(NotflixError::BadRequest(_))
    ));

    let admin = store
        .create_user("Alice.Admin", "admin-pass-1", UserRole::Admin, None)
        .unwrap();
    assert_eq!(admin.username, "alice.admin");
    assert_eq!(admin.role, UserRole::Admin);

    // Duplicate username conflict (case-insensitive)
    assert!(matches!(
        store.create_user("ALICE.ADMIN", "other-pass-1", UserRole::User, None),
        Err(NotflixError::Conflict(_))
    ));

    // Login verify & wrong password rejection
    assert!(store
        .authenticate_user("alice.admin", "admin-pass-1")
        .unwrap()
        .is_some());
    assert!(store
        .authenticate_user("alice.admin", "wrong-pass")
        .unwrap()
        .is_none());
    assert!(store
        .authenticate_user("nonexistent", "admin-pass-1")
        .unwrap()
        .is_none());

    // Password change requires valid current password
    assert!(!store
        .change_user_password(&admin.id, "wrong-current", "new-pass-2")
        .unwrap());
    assert!(store
        .change_user_password(&admin.id, "admin-pass-1", "new-pass-2")
        .unwrap());
    assert!(store
        .authenticate_user("alice.admin", "admin-pass-1")
        .unwrap()
        .is_none());
    assert!(store
        .authenticate_user("alice.admin", "new-pass-2")
        .unwrap()
        .is_some());

    // Cannot delete or demote the last remaining admin
    assert!(matches!(
        store.delete_user(&admin.id),
        Err(NotflixError::BadRequest(_))
    ));
    assert!(matches!(
        store.update_user_admin(&admin.id, None, Some(UserRole::User), None),
        Err(NotflixError::BadRequest(_))
    ));

    // Session create / lookup / delete
    let token = store.create_session(&admin.id).unwrap();
    assert_eq!(token.len(), 64);
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    let resolved = store.lookup_session(&token).unwrap().unwrap();
    assert_eq!(resolved.id, admin.id);

    store.delete_session(&token).unwrap();
    assert!(store.lookup_session(&token).unwrap().is_none());

    // Expired session lookup deletes row and prune_expired_sessions cleans up
    let exp_token = store.create_session(&admin.id).unwrap();
    let _exp_token2 = store.create_session(&admin.id).unwrap();
    {
        let conn = Connection::open(store.db_path()).unwrap();
        let past = (Utc::now() - Duration::hours(1)).to_rfc3339();
        conn.execute("UPDATE sessions SET expires_at = ?1", params![past])
            .unwrap();
    }
    assert!(store.lookup_session(&exp_token).unwrap().is_none());
    assert_eq!(store.prune_expired_sessions().unwrap(), 1);

    // Second admin allows deleting the first admin
    let admin2 = store
        .create_user("bob", "bob-pass-123", UserRole::Admin, Some(1024))
        .unwrap();
    let updated = store
        .update_user_admin(&admin2.id, None, None, Some(Some(2048)))
        .unwrap()
        .unwrap();
    assert_eq!(updated.quota_bytes, Some(2048));
    assert!(store.delete_user(&admin.id).unwrap());
    assert_eq!(store.list_users().unwrap().len(), 1);
}

#[test]
fn signup_passcode_and_default_quota_settings() {
    let (_tmp, store) = open_temp_store();

    assert!(!store.has_signup_passcode().unwrap());
    assert!(!store.is_signup_enabled().unwrap());
    assert!(!store.verify_signup_passcode("open-sesame").unwrap());

    // Enabling without a passcode still keeps is_signup_enabled false.
    store.set_signup_enabled(true).unwrap();
    assert!(!store.is_signup_enabled().unwrap());

    // Setting passcode enables signup and verifies correctly.
    store.set_signup_passcode("family-code-42").unwrap();
    assert!(store.has_signup_passcode().unwrap());
    assert!(store.is_signup_enabled().unwrap());
    assert!(store.verify_signup_passcode("family-code-42").unwrap());
    assert!(!store.verify_signup_passcode("wrong-code").unwrap());

    // Disabling signup rejects verification while keeping passcode hash stored.
    store.set_signup_enabled(false).unwrap();
    assert!(store.has_signup_passcode().unwrap());
    assert!(!store.is_signup_enabled().unwrap());
    assert!(!store.verify_signup_passcode("family-code-42").unwrap());

    // Re-enabling works without re-setting the passcode.
    store.set_signup_enabled(true).unwrap();
    assert!(store.is_signup_enabled().unwrap());
    assert!(store.verify_signup_passcode("family-code-42").unwrap());

    // Default quota setting
    assert_eq!(store.get_default_quota_bytes().unwrap(), None);
    store.set_default_quota_bytes(Some(10_000_000_000)).unwrap();
    assert_eq!(
        store.get_default_quota_bytes().unwrap(),
        Some(10_000_000_000)
    );
    store.set_default_quota_bytes(None).unwrap();
    assert_eq!(store.get_default_quota_bytes().unwrap(), None);
}
