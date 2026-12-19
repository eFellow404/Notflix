use axum::http::{header, StatusCode};
use serde_json::{json, Value};

use crate::common::http::{
    encode_query_component as encode_query, extract_session_cookie as extract_cookie_pair,
};
use crate::harness::MultiUserHarness;

#[tokio::test]
async fn test_local_mode_bypasses_auth_and_preserves_behavior() {
    let h = MultiUserHarness::new(false, false);

    let (status, _, health) = h.json_req("GET", "/api/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["auth_enabled"], false);

    let (status, _, auth_status) = h.json_req("GET", "/api/auth/status", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(auth_status["auth_enabled"], false);
    assert_eq!(auth_status["needs_setup"], false);
    assert_eq!(auth_status["signup_enabled"], false);
    assert!(auth_status["user"].is_null());

    // Local mode endpoints work without any auth cookie
    let (status, _, shows) = h.json_req("GET", "/api/shows", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shows["shows"].as_array().unwrap().len(), 0);

    let browse_url = format!(
        "/api/fs/browse?path={}",
        encode_query(&h.outside_dir.to_string_lossy())
    );
    let (status, _, browse) = h.json_req("GET", &browse_url, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(browse["direct_video_count"], 1);

    // Setup and admin routes are rejected when auth_enabled == false
    let (status, _, _) = h
        .json_req(
            "POST",
            "/api/auth/setup",
            None,
            Some(json!({ "username": "admin", "password": "password123" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = h.json_req("GET", "/api/admin/users", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_server_auth_setup_register_login_logout_and_rate_limit() {
    let h = MultiUserHarness::new(true, true);

    // Unauthenticated API requests are rejected with 401
    let (status, _, _) = h.json_req("GET", "/api/shows", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = h.json_req("GET", "/api/fs/browse", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = h.json_req("GET", "/api/admin/users", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // /api/health and /api/auth/status remain public
    let (status, _, health) = h.json_req("GET", "/api/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["auth_enabled"], true);

    let (status, _, auth_status) = h.json_req("GET", "/api/auth/status", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(auth_status["auth_enabled"], true);
    assert_eq!(auth_status["needs_setup"], true);
    assert_eq!(auth_status["signup_enabled"], false);
    assert!(auth_status["user"].is_null());

    // First-run setup creates admin + sets invite passcode + returns Secure cookie under proxy HTTPS
    let (status, hdrs, bytes) = h
        .send(
            "POST",
            "/api/auth/setup",
            &[
                ("Content-Type", "application/json"),
                ("X-Forwarded-Proto", "https"),
            ],
            serde_json::to_vec(&json!({
                "username": "AdminOne",
                "password": "admin-password-1",
                "signup_passcode": "family-invite-42"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let setup_json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(setup_json["user"]["username"], "adminone");
    assert_eq!(setup_json["user"]["role"], "admin");
    assert_eq!(setup_json["signup_enabled"], true);

    let raw_set_cookie = &hdrs[header::SET_COOKIE.as_str()][0];
    assert!(raw_set_cookie.contains("HttpOnly"));
    assert!(raw_set_cookie.contains("SameSite=Lax"));
    assert!(raw_set_cookie.contains("Max-Age=2592000"));
    assert!(raw_set_cookie.contains("; Secure"));

    let admin_cookie = extract_cookie_pair(&hdrs).expect("session cookie");

    // Second setup attempt must be rejected with 403
    let (status, _, _) = h
        .json_req(
            "POST",
            "/api/auth/setup",
            None,
            Some(json!({
                "username": "hacker",
                "password": "password123"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // /api/auth/status with cookie reflects logged-in admin
    let (status, _, st) = h
        .json_req("GET", "/api/auth/status", Some(&admin_cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(st["needs_setup"], false);
    assert_eq!(st["signup_enabled"], true);
    assert_eq!(st["user"]["username"], "adminone");

    // Register with wrong passcode -> 403
    let (status, _, _) = h
        .json_req(
            "POST",
            "/api/auth/register",
            None,
            Some(json!({
                "username": "alice",
                "password": "alice-password",
                "passcode": "wrong-code"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Register with valid passcode -> 201 + cookie
    let (status, hdrs, reg) = h
        .json_req(
            "POST",
            "/api/auth/register",
            None,
            Some(json!({
                "username": "alice",
                "password": "alice-password",
                "passcode": "family-invite-42"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(reg["user"]["username"], "alice");
    assert_eq!(reg["user"]["role"], "user");
    let alice_cookie = extract_cookie_pair(&hdrs).expect("alice cookie");

    // Logout invalidates cookie and returns Max-Age=0
    let (status, hdrs, out) = h
        .json_req("POST", "/api/auth/logout", Some(&alice_cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(out["ok"], true);
    assert!(hdrs[header::SET_COOKIE.as_str()][0].contains("Max-Age=0"));

    // Old cookie is now rejected with 401
    let (status, _, _) = h
        .json_req("GET", "/api/shows", Some(&alice_cookie), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Log back in
    let (status, hdrs, login) = h
        .json_req(
            "POST",
            "/api/auth/login",
            None,
            Some(json!({
                "username": "alice",
                "password": "alice-password"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(login["user"]["username"], "alice");
    let alice_cookie_2 = extract_cookie_pair(&hdrs).expect("alice cookie 2");

    // Password change
    let (status, _, _) = h
        .json_req(
            "POST",
            "/api/auth/password",
            Some(&alice_cookie_2),
            Some(json!({
                "current_password": "wrong-password",
                "new_password": "new-alice-password"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, pw_ok) = h
        .json_req(
            "POST",
            "/api/auth/password",
            Some(&alice_cookie_2),
            Some(json!({
                "current_password": "alice-password",
                "new_password": "new-alice-password"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pw_ok["ok"], true);

    // Rate limiting: 8 failed login attempts from same forwarded IP, 9th returns 429
    for _ in 0..8 {
        let (status, _, _) = h
            .send(
                "POST",
                "/api/auth/login",
                &[
                    ("Content-Type", "application/json"),
                    ("X-Forwarded-For", "203.0.113.55"),
                ],
                serde_json::to_vec(&json!({
                    "username": "alice",
                    "password": "bad-password"
                }))
                .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _, _) = h
        .send(
            "POST",
            "/api/auth/login",
            &[
                ("Content-Type", "application/json"),
                ("X-Forwarded-For", "203.0.113.55"),
            ],
            serde_json::to_vec(&json!({
                "username": "alice",
                "password": "new-alice-password"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}
