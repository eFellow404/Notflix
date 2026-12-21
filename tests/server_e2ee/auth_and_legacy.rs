use axum::http::StatusCode;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::json;
use tempfile::TempDir;

use notflix::storage::{NotflixStore, UserRole};

use crate::harness::{b64, E2eeHarness};

#[tokio::test]
async fn e2ee_auth_hardening_and_anti_enumeration() {
    let h = E2eeHarness::new();

    // Health and status advertise E2EE mode.
    let (st, _, health) = h.json_req("GET", "/api/health", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(health["auth_enabled"], true);
    assert_eq!(health["e2ee_enabled"], true);

    let (st, _, status) = h.json_req("GET", "/api/auth/status", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(status["e2ee_enabled"], true);
    assert_eq!(status["needs_setup"], true);
    assert!(status["crypto_bundle"].is_null());

    // Plaintext password is rejected on setup.
    let (st, _, _) = h
        .json_req(
            "POST",
            "/api/auth/setup",
            None,
            Some(json!({
                "username": "alice",
                "password": "plaintext-password",
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Pre-seed a startup passcode and verify omitting signup_passcode on setup burns it.
    h.state.store.set_signup_passcode("startup-secret").unwrap();
    assert!(h.state.store.is_signup_enabled().unwrap());

    let (alice_cookie, alice_id, setup_body) = h.setup_admin("alice", None).await;
    assert_eq!(setup_body["signup_enabled"], false);
    assert!(!h.state.store.is_signup_enabled().unwrap());
    assert!(!h.state.store.has_signup_passcode().unwrap());
    assert!(setup_body["crypto_bundle"]["pq_public_key"].is_string());

    // Plaintext password rejected on login and password change.
    let (st, _, _) = h
        .json_req(
            "POST",
            "/api/auth/login",
            None,
            Some(json!({ "username": "alice", "password": "secret" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = h
        .json_req(
            "POST",
            "/api/auth/password",
            Some(&alice_cookie),
            Some(json!({ "current_password": "a", "new_password": "b" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Admin create user and admin password reset are forbidden in E2EE mode.
    let (st, _, _) = h
        .json_req(
            "POST",
            "/api/admin/users",
            Some(&alice_cookie),
            Some(json!({ "username": "bob", "password": "password123" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = h
        .json_req(
            "PATCH",
            &format!("/api/admin/users/{alice_id}"),
            Some(&alice_cookie),
            Some(json!({ "password": "new-password123" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Anti-enumeration kdf-params: unknown user returns deterministic 16-byte fake salt.
    let (st, _, kdf_unknown_1) = h
        .json_req(
            "GET",
            "/api/auth/kdf-params?username=ghost_user",
            None,
            None,
        )
        .await;
    let (st2, _, kdf_unknown_2) = h
        .json_req(
            "GET",
            "/api/auth/kdf-params?username=ghost_user",
            None,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(kdf_unknown_1["kdf_salt"], kdf_unknown_2["kdf_salt"]);
    let decoded_dummy = URL_SAFE_NO_PAD
        .decode(kdf_unknown_1["kdf_salt"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded_dummy.len(), 16);

    let (st, _, kdf_alice) = h
        .json_req("GET", "/api/auth/kdf-params?username=alice", None, None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(kdf_alice["kdf_salt"], b64(b"admin-salt-01234"));

    // Split-KDF password re-wrap works and updates stored salt + encrypted private key.
    let new_salt = b64(b"new-salt-9876543");
    let new_secret = b64(b"new-auth-secret-32-bytes-0000002");
    let new_sk = b64(b"rewrapped-private-key-bytes-v2");
    let (st, _, pw_resp) = h
        .json_req(
            "POST",
            "/api/auth/password",
            Some(&alice_cookie),
            Some(json!({
                "current_auth_secret": b64(b"admin-auth-secret-32-bytes-00001"),
                "new_auth_secret": new_secret,
                "new_kdf_salt": new_salt,
                "new_kdf_params": r#"{"m":65536,"t":4,"p":1}"#,
                "new_encrypted_private_key": new_sk,
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "password rewrap failed: {pw_resp}");
    assert_eq!(pw_resp["crypto_bundle"]["kdf_salt"], new_salt);
    assert_eq!(pw_resp["crypto_bundle"]["encrypted_private_key"], new_sk);

    // Login succeeds with new auth_secret and fails with old.
    let (st, _, _) = h
        .json_req(
            "POST",
            "/api/auth/login",
            None,
            Some(json!({
                "username": "alice",
                "auth_secret": b64(b"admin-auth-secret-32-bytes-00001"),
            })),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st, _, login_ok) = h
        .json_req(
            "POST",
            "/api/auth/login",
            None,
            Some(json!({
                "username": "alice",
                "auth_secret": new_secret,
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(login_ok["crypto_bundle"]["kdf_salt"], new_salt);

    // Plaintext routes are completely unmounted in E2EE mode.
    for (method, path) in [
        ("GET", "/api/fs/browse"),
        ("GET", "/api/shows"),
        ("POST", "/api/shows"),
        ("GET", "/api/library/export"),
        ("POST", "/api/uploads/init"),
    ] {
        let (st, _, _) = h.json_req(method, path, Some(&alice_cookie), None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "Expected 404 on {method} {path}");
    }
}

#[tokio::test]
async fn vault_legacy_db_detection() {
    let tmp = TempDir::new().unwrap();
    let store = NotflixStore::new(Some(tmp.path().join("legacy.db"))).unwrap();
    assert!(!store.has_legacy_plaintext_data().unwrap());

    // A non-E2EE user triggers legacy detection.
    store
        .create_user("legacy", "password123", UserRole::Admin, None)
        .unwrap();
    assert!(store.has_legacy_plaintext_data().unwrap());

    // A fresh DB with only an E2EE user does NOT trigger legacy detection.
    let fresh = NotflixStore::new(Some(tmp.path().join("fresh.db"))).unwrap();
    fresh
        .create_e2ee_user(
            "modern",
            &b64(b"modern-auth-secret-32-bytes-0001"),
            &b64(b"modern-salt-1234"),
            r#"{"m":65536,"t":3,"p":1}"#,
            b"modern-pq-pubkey",
            b"modern-enc-privkey",
            UserRole::Admin,
            None,
        )
        .unwrap();
    assert!(!fresh.has_legacy_plaintext_data().unwrap());
}

#[tokio::test]
async fn sw_media_virtual_paths_return_404_instead_of_spa_html() {
    let h = E2eeHarness::new();

    for path in ["/e2ee-media/test-blob", "/offline-media/test-blob"] {
        let (st, _, _) = h.send("GET", path, &[], Vec::new()).await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "Expected 404 (not SPA fallback HTML) on GET {path}"
        );
    }
}
