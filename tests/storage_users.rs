//! Integration tests for multi-user accounts, sessions, server settings,
//! per-user watch-state isolation, visibility filtering, and upload storage tracking.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Duration, Utc};
use rusqlite::{params, Connection};
use tempfile::TempDir;

use notflix::error::NotflixError;
use notflix::storage::{
    ExportEpisode, ExportShow, NotflixStore, UploadSessionRecord, UserRole, UserScope,
    WatchHistoryExport,
};
use notflix::util::utc_now;

fn create_video_folder(root: &Path, name: &str, files: &[(&str, usize)]) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    for (rel, size) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, vec![0u8; *size]).unwrap();
    }
    dir
}

fn open_temp_store() -> (TempDir, NotflixStore) {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("test.db");
    let store = NotflixStore::new(Some(db)).unwrap();
    (tmp, store)
}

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

#[test]
fn multi_user_watch_state_isolation_and_rescan_preservation() {
    let (tmp, store) = open_temp_store();
    let show_dir = create_video_folder(
        tmp.path(),
        "SharedShow",
        &[("S01E01.mp4", 1000), ("S01E02.mp4", 2000)],
    );

    let admin = store
        .create_user("admin", "password123", UserRole::Admin, None)
        .unwrap();
    let alice = store
        .create_user("alice", "password123", UserRole::User, None)
        .unwrap();
    let bob = store
        .create_user("bob", "password123", UserRole::User, None)
        .unwrap();

    let scope_admin = UserScope::from_user(&admin);
    let scope_alice = UserScope::from_user(&alice);
    let scope_bob = UserScope::from_user(&bob);

    let (show, ll) = store
        .add_show_with_meta(
            show_dir.to_str().unwrap(),
            Some("Shared Show"),
            "tv",
            Some(&admin.id),
            "shared",
            false,
        )
        .unwrap();
    let eps = ll.to_vec();
    let ep1_id = &eps[0].id;
    let ep2_id = &eps[1].id;

    // Alice watches ep1 (sets duration_sec = 1000.0) and advances to ep2.
    let updated_a = store
        .update_progress_for(
            ep1_id,
            Some(950.0),
            Some(1000.0),
            None,
            Some(true),
            false,
            &scope_alice,
        )
        .unwrap()
        .unwrap();
    assert!(updated_a.watched);
    assert_eq!(updated_a.position_sec, 950.0);
    assert_eq!(updated_a.duration_sec, 1000.0);

    let (next_ep_a, _) = store
        .advance_next_for(&show.id, &scope_alice)
        .unwrap()
        .unwrap();
    assert_eq!(next_ep_a.id, *ep2_id);

    // Bob must still start at head (ep1) with 0s watched and last_watched_at == None.
    let (bob_show, bob_ll) = store.get_show_for(&show.id, &scope_bob).unwrap().unwrap();
    assert_eq!(
        bob_show.current_episode_id.as_deref(),
        Some(ep1_id.as_str())
    );
    assert!(bob_show.last_watched_at.is_none());
    assert_eq!(bob_ll.get(ep1_id).unwrap().position_sec, 0.0);
    assert!(!bob_ll.get(ep1_id).unwrap().watched);
    // Shared duration_sec is visible to Bob, and Bob's update with a different duration must NOT overwrite it.
    assert_eq!(bob_ll.get(ep1_id).unwrap().duration_sec, 1000.0);
    let updated_b = store
        .update_progress_for(
            ep1_id,
            Some(120.0),
            Some(500.0),
            None,
            Some(true),
            false,
            &scope_bob,
        )
        .unwrap()
        .unwrap();
    assert_eq!(updated_b.duration_sec, 1000.0);
    assert_eq!(updated_b.position_sec, 120.0);
    assert!(!updated_b.watched);

    // Local mode remains completely untouched (0.0, unwatched).
    let (_, local_ll) = store.get_show(&show.id).unwrap().unwrap();
    assert_eq!(local_ll.get(ep1_id).unwrap().position_sec, 0.0);
    assert!(!local_ll.get(ep1_id).unwrap().watched);

    // Rescanning (adding S01E03) and reordering must preserve Alice's & Bob's user_episode_state!
    fs::write(show_dir.join("S01E03.mp4"), vec![0u8; 3000]).unwrap();
    let (_, _, diff) = store
        .rescan_show_for(&show.id, false, &scope_admin)
        .unwrap()
        .unwrap();
    assert_eq!(diff.added, 1);
    assert_eq!(diff.unchanged, 2);

    store
        .reorder_episode_for(&show.id, ep2_id, 0, &scope_admin)
        .unwrap()
        .unwrap();

    let (alice_ep1, _) = store
        .get_episode_for(ep1_id, &scope_alice)
        .unwrap()
        .unwrap();
    assert_eq!(alice_ep1.position_sec, 950.0);
    assert!(alice_ep1.watched);

    let (bob_ep1, _) = store.get_episode_for(ep1_id, &scope_bob).unwrap().unwrap();
    assert_eq!(bob_ep1.position_sec, 120.0);
    assert!(!bob_ep1.watched);

    // Bulk mark watched for Bob doesn't affect Alice.
    store
        .set_episodes_watched_for(
            &show.id,
            std::slice::from_ref(ep2_id),
            true,
            false,
            &scope_bob,
        )
        .unwrap()
        .unwrap();
    let (bob_ep2, _) = store.get_episode_for(ep2_id, &scope_bob).unwrap().unwrap();
    let (alice_ep2, _) = store
        .get_episode_for(ep2_id, &scope_alice)
        .unwrap()
        .unwrap();
    assert!(bob_ep2.watched);
    assert!(!alice_ep2.watched);

    // Export/import for Bob does not overwrite shared intro markers (Bob is not owner/admin).
    store
        .set_episode_intro_for(ep1_id, Some(10.0), Some(45.0), 1.0, "manual", &scope_admin)
        .unwrap()
        .unwrap();

    let bob_export = WatchHistoryExport {
        version: 1,
        exported_at: utc_now(),
        shows: vec![ExportShow {
            name: "Shared Show".to_string(),
            folder_path: show.folder_path.clone(),
            current_episode_relative_path: Some("S01E02.mp4".to_string()),
            last_watched_at: Some("2026-01-01T00:00:00Z".to_string()),
            episodes: vec![ExportEpisode {
                relative_path: "S01E01.mp4".to_string(),
                filename: "S01E01.mp4".to_string(),
                position_sec: 333.0,
                duration_sec: 1000.0,
                watched: false,
                intro_start_sec: Some(99.0),
                intro_end_sec: Some(150.0),
                intro_source: "manual".to_string(),
                outro_start_sec: Some(900.0),
                outro_source: "manual".to_string(),
            }],
        }],
    };
    let summary = store
        .import_watch_history_for(&bob_export, &scope_bob)
        .unwrap();
    assert_eq!(summary.matched_shows, 1);
    assert_eq!(summary.updated_episodes, 1);

    let (bob_ep1_after, _) = store.get_episode_for(ep1_id, &scope_bob).unwrap().unwrap();
    assert_eq!(bob_ep1_after.position_sec, 333.0);
    // Shared intro/outro markers must NOT have been overwritten by non-manager Bob.
    assert_eq!(bob_ep1_after.intro_start_sec, Some(10.0));
    assert_eq!(bob_ep1_after.intro_end_sec, Some(45.0));
    assert_eq!(bob_ep1_after.outro_start_sec, None);

    // Alice's progress is still untouched.
    let (alice_ep1_after, _) = store
        .get_episode_for(ep1_id, &scope_alice)
        .unwrap()
        .unwrap();
    assert_eq!(alice_ep1_after.position_sec, 950.0);
    assert!(alice_ep1_after.watched);
}

#[test]
fn visibility_filtering_ownership_forbidden_and_upload_storage() {
    let (tmp, store) = open_temp_store();
    let alice_priv_dir =
        create_video_folder(tmp.path(), "AlicePrivateMovie", &[("movie.mkv", 5000)]);
    let shared_dir = create_video_folder(tmp.path(), "AliceSharedShow", &[("S01E01.mkv", 3000)]);

    let admin = store
        .create_user("admin", "password123", UserRole::Admin, None)
        .unwrap();
    let alice = store
        .create_user("alice", "password123", UserRole::User, Some(100_000))
        .unwrap();
    let bob = store
        .create_user("bob", "password123", UserRole::User, None)
        .unwrap();

    let scope_admin = UserScope::from_user(&admin);
    let scope_alice = UserScope::from_user(&alice);
    let scope_bob = UserScope::from_user(&bob);

    let (priv_show, priv_ll) = store
        .add_show_with_meta(
            alice_priv_dir.to_str().unwrap(),
            Some("Alice Private"),
            "movie",
            Some(&alice.id),
            "private",
            true,
        )
        .unwrap();
    assert_eq!(priv_show.media_type, "movie");
    assert_eq!(priv_show.visibility, "private");
    assert!(priv_show.is_managed_upload);
    assert_eq!(priv_show.owner_username.as_deref(), Some("alice"));

    let (shared_show, _) = store
        .add_show_with_meta(
            shared_dir.to_str().unwrap(),
            Some("Alice Shared"),
            "tv",
            Some(&alice.id),
            "shared",
            false,
        )
        .unwrap();

    // Storage usage includes ONLY is_managed_upload = 1 shows + active upload_sessions
    assert_eq!(store.user_storage_bytes(&alice.id).unwrap(), 5000);

    let now = utc_now();
    let up_rec = UploadSessionRecord {
        id: "up-1".to_string(),
        user_id: alice.id.clone(),
        batch_id: "batch-1".to_string(),
        target_show_id: None,
        show_name: "New Upload".to_string(),
        media_type: "tv".to_string(),
        visibility: "private".to_string(),
        relative_path: "S01E01.mp4".to_string(),
        total_bytes: 2500,
        received_bytes: 0,
        part_path: "/tmp/up-1.part".to_string(),
        dest_dir: "/tmp/uploads/alice/new".to_string(),
        created_at: now.clone(),
        updated_at: now,
    };
    store.create_upload_session(&up_rec).unwrap();
    assert_eq!(store.user_storage_bytes(&alice.id).unwrap(), 7500);
    assert!(store.update_upload_received("up-1", 1024).unwrap());
    assert_eq!(
        store
            .get_upload_session("up-1")
            .unwrap()
            .unwrap()
            .received_bytes,
        1024
    );
    assert_eq!(
        store
            .find_upload_batch_meta(&alice.id, "batch-1")
            .unwrap()
            .unwrap()
            .id,
        "up-1"
    );
    assert_eq!(
        store.delete_upload_session("up-1").unwrap().unwrap().id,
        "up-1"
    );
    assert_eq!(store.user_storage_bytes(&alice.id).unwrap(), 5000);

    // Visibility filtering: Alice sees both, Bob sees only shared, Admin sees only shared in list_shows_for
    let alice_list = store.list_shows_for(&scope_alice).unwrap();
    assert_eq!(alice_list.len(), 2);
    assert!(alice_list.iter().all(|s| s.show.can_manage));

    let bob_list = store.list_shows_for(&scope_bob).unwrap();
    assert_eq!(bob_list.len(), 1);
    assert_eq!(bob_list[0].show.id, shared_show.id);
    assert!(!bob_list[0].show.can_manage);

    let admin_list = store.list_shows_for(&scope_admin).unwrap();
    assert_eq!(admin_list.len(), 1);
    assert_eq!(admin_list[0].show.id, shared_show.id);
    assert!(admin_list[0].show.can_manage);

    // Direct lookups of Alice's private show/episode return None for Bob
    assert!(store
        .get_show_for(&priv_show.id, &scope_bob)
        .unwrap()
        .is_none());
    assert!(store
        .get_show_summary_for(&priv_show.id, &scope_bob)
        .unwrap()
        .is_none());
    let priv_ep_id = &priv_ll.head().unwrap().id;
    assert!(store
        .get_episode_for(priv_ep_id, &scope_bob)
        .unwrap()
        .is_none());

    // Ownership Forbidden checks: Bob cannot modify, rescan, reorder, edit intro, or delete Alice's shows
    assert!(matches!(
        store.update_show_meta_for(&shared_show.id, Some("Hacked"), None, None, &scope_bob),
        Err(NotflixError::Forbidden(_))
    ));
    assert!(matches!(
        store.delete_show_for(&shared_show.id, &scope_bob),
        Err(NotflixError::Forbidden(_))
    ));
    assert!(matches!(
        store.rescan_show_for(&shared_show.id, false, &scope_bob),
        Err(NotflixError::Forbidden(_))
    ));
    assert!(matches!(
        store.set_episode_intro_for(priv_ep_id, Some(1.0), Some(5.0), 1.0, "manual", &scope_bob),
        Err(NotflixError::Forbidden(_))
    ));

    // Owner Alice CAN update visibility & metadata on her own show
    let updated = store
        .update_show_meta_for(
            &priv_show.id,
            Some("Alice Public Movie"),
            Some("shared"),
            Some("movie"),
            &scope_alice,
        )
        .unwrap()
        .unwrap();
    assert_eq!(updated.name, "Alice Public Movie");
    assert_eq!(updated.visibility, "shared");
    assert!(store
        .get_show_for(&priv_show.id, &scope_bob)
        .unwrap()
        .is_some());

    // Admin CAN delete Alice's show and receives the deleted ShowRecord (with is_managed_upload)
    let deleted = store
        .delete_show_for(&priv_show.id, &scope_admin)
        .unwrap()
        .unwrap();
    assert_eq!(deleted.id, priv_show.id);
    assert!(deleted.is_managed_upload);
    assert!(store.get_show(&priv_show.id).unwrap().is_none());
}
