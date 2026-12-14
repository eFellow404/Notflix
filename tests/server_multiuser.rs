//! Integration tests for `notflix-server`: multi-user auth, roles, media-root jailing,
//! resumable chunked uploads, quotas, per-user watch state isolation, and disk cleanup.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

use notflix::server::{
    build_router, cleanup_stale_uploads, AppState, ServerConfig, SESSION_COOKIE_NAME,
};
use notflix::storage::NotflixStore;

struct MultiUserHarness {
    app: axum::Router,
    state: AppState,
    _tmp: TempDir,
    media_root: PathBuf,
    outside_dir: PathBuf,
}

impl MultiUserHarness {
    fn new(auth_enabled: bool, trust_proxy: bool) -> Self {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().to_path_buf();
        let media_root = base.join("media");
        let outside_dir = base.join("outside_secret");
        fs::create_dir_all(media_root.join(".uploads")).unwrap();
        fs::create_dir_all(media_root.join("tv")).unwrap();
        fs::create_dir_all(media_root.join("movies")).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("secret.mp4"), b"SECRET-OUTSIDE-VIDEO").unwrap();

        let store = NotflixStore::new(Some(base.join("server.db"))).unwrap();
        let cfg = ServerConfig {
            auth_enabled,
            media_root: if auth_enabled {
                Some(media_root.clone())
            } else {
                None
            },
            min_free_bytes: 0,
            default_quota_bytes: None,
            trust_proxy,
        };
        let state = AppState::new(store, None, None, None, true).with_server_config(cfg);
        let app = build_router(state.clone());

        Self {
            app,
            state,
            _tmp: tmp,
            media_root,
            outside_dir,
        }
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (StatusCode, HashMap<String, Vec<String>>, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let req = builder.body(Body::from(body)).unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let mut resp_headers: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in resp.headers() {
            if let Ok(val) = v.to_str() {
                resp_headers
                    .entry(k.as_str().to_ascii_lowercase())
                    .or_default()
                    .push(val.to_string());
            }
        }
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, resp_headers, bytes)
    }

    async fn json_req(
        &self,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        payload: Option<Value>,
    ) -> (StatusCode, HashMap<String, Vec<String>>, Value) {
        let mut headers = Vec::new();
        let cookie_hdr;
        if let Some(c) = cookie {
            cookie_hdr = c.to_string();
            headers.push(("Cookie", cookie_hdr.as_str()));
        }
        let body = match payload {
            Some(v) => {
                headers.push(("Content-Type", "application/json"));
                serde_json::to_vec(&v).unwrap()
            }
            None => Vec::new(),
        };
        let (status, resp_headers, bytes) = self.send(method, uri, &headers, body).await;
        let json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "Expected JSON response for {method} {uri} (status {status}): {e} — body: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, resp_headers, json)
    }
}

fn extract_cookie_pair(headers: &HashMap<String, Vec<String>>) -> Option<String> {
    let cookies = headers.get(header::SET_COOKIE.as_str())?;
    for raw in cookies {
        if let Some(pair) = raw.split(';').next() {
            let trimmed = pair.trim();
            if trimmed.starts_with(&format!("{SESSION_COOKIE_NAME}=")) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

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

#[tokio::test]
async fn test_chunked_uploads_visibility_watch_isolation_roles_and_cleanup() {
    let h = MultiUserHarness::new(true, false);

    // 1. Setup admin + register User B (bob) + admin creates User C (carol)
    let (status, hdrs, _) = h
        .json_req(
            "POST",
            "/api/auth/setup",
            None,
            Some(json!({
                "username": "admin",
                "password": "admin-password",
                "signup_passcode": "secret-pass"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let admin_cookie = extract_cookie_pair(&hdrs).unwrap();

    let (status, hdrs, bob_reg) = h
        .json_req(
            "POST",
            "/api/auth/register",
            None,
            Some(json!({
                "username": "bob",
                "password": "bob-password",
                "passcode": "secret-pass"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_cookie = extract_cookie_pair(&hdrs).unwrap();
    let bob_id = bob_reg["user"]["id"].as_str().unwrap().to_string();

    let (status, _, _) = h
        .json_req(
            "POST",
            "/api/admin/users",
            Some(&admin_cookie),
            Some(json!({
                "username": "carol",
                "password": "carol-password",
                "role": "user"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, hdrs, _) = h
        .json_req(
            "POST",
            "/api/auth/login",
            None,
            Some(json!({ "username": "carol", "password": "carol-password" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let carol_cookie = extract_cookie_pair(&hdrs).unwrap();

    // 2. Admin adds a shared show inside media_root; verify outside media_root is jailed (403)
    let admin_show_dir = h.media_root.join("AdminFolder");
    fs::create_dir_all(&admin_show_dir).unwrap();
    fs::write(admin_show_dir.join("S01E01.mp4"), b"ADMIN-EP1-DATA").unwrap();

    let (status, _, _) = h
        .json_req(
            "POST",
            "/api/shows",
            Some(&admin_cookie),
            Some(json!({
                "folder_path": h.outside_dir.to_string_lossy(),
                "name": "Escaped"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, admin_show_resp) = h
        .json_req(
            "POST",
            "/api/shows",
            Some(&admin_cookie),
            Some(json!({
                "folder_path": admin_show_dir.to_string_lossy(),
                "name": "Admin Show",
                "media_type": "tv",
                "visibility": "shared"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let admin_show_id = admin_show_resp["show"]["id"].as_str().unwrap().to_string();

    // 3. Role & media-root jail checks
    // User B (non-admin) gets 403 on /api/fs/browse, /api/admin/users, /api/admin/settings, /api/update/status
    for (method, path) in [
        ("GET", "/api/fs/browse"),
        ("GET", "/api/admin/users"),
        ("GET", "/api/admin/settings"),
        ("GET", "/api/update/status"),
    ] {
        let (status, _, _) = h.json_req(method, path, Some(&bob_cookie), None).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "expected 403 for {method} {path}"
        );
    }

    // User B cannot rename or delete Admin's show (403)
    let (status, _, _) = h
        .json_req(
            "PATCH",
            &format!("/api/shows/{admin_show_id}"),
            Some(&bob_cookie),
            Some(json!({ "name": "Hijacked" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = h
        .json_req(
            "DELETE",
            &format!("/api/shows/{admin_show_id}"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin's /api/fs/browse defaults to media_root with parent: null, and blocks escaping outside media_root
    let (status, _, browse_root) = h
        .json_req("GET", "/api/fs/browse", Some(&admin_cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(browse_root["parent"].is_null());

    let escape_url = format!(
        "/api/fs/browse?path={}",
        encode_query(&h.outside_dir.to_string_lossy())
    );
    let (status, _, _) = h
        .json_req("GET", &escape_url, Some(&admin_cookie), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 4. Chunked upload #1: Bob uploads a shared Movie in 2 chunks -> auto-indexed -> visible to both Admin & Bob
    let movie_part1 = b"MOVIE-CHUNK-ONE-";
    let movie_part2 = b"MOVIE-CHUNK-TWO!";
    let movie_total = (movie_part1.len() + movie_part2.len()) as u64;

    let (status, _, init_movie) = h
        .json_req(
            "POST",
            "/api/uploads/init",
            Some(&bob_cookie),
            Some(json!({
                "show_name": "Star Voyage",
                "media_type": "movie",
                "visibility": "shared",
                "relative_path": "Star.Voyage.mp4",
                "total_bytes": movie_total
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let movie_upload_id = init_movie["upload_id"].as_str().unwrap().to_string();

    // Chunk 1 at offset 0
    let (status, _, c1_bytes) = h
        .send(
            "PUT",
            &format!("/api/uploads/{movie_upload_id}/chunk?offset=0"),
            &[("Cookie", bob_cookie.as_str())],
            movie_part1.to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let c1: Value = serde_json::from_slice(&c1_bytes).unwrap();
    assert_eq!(c1["received_bytes"], movie_part1.len());

    // Chunk 2 at offset movie_part1.len()
    let (status, _, c2_bytes) = h
        .send(
            "PUT",
            &format!(
                "/api/uploads/{movie_upload_id}/chunk?offset={}",
                movie_part1.len()
            ),
            &[("Cookie", bob_cookie.as_str())],
            movie_part2.to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let c2: Value = serde_json::from_slice(&c2_bytes).unwrap();
    assert_eq!(c2["received_bytes"], movie_total);

    // Complete movie (defer_scan: false -> auto-indexed immediately)
    let (status, _, comp_movie) = h
        .json_req(
            "POST",
            &format!("/api/uploads/{movie_upload_id}/complete"),
            Some(&bob_cookie),
            Some(json!({ "defer_scan": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(comp_movie["completed"], true);
    assert_eq!(comp_movie["show"]["name"], "Star Voyage");
    assert_eq!(comp_movie["show"]["media_type"], "movie");
    assert_eq!(comp_movie["show"]["visibility"], "shared");
    assert_eq!(comp_movie["show"]["is_managed_upload"], true);
    let movie_show_id = comp_movie["show"]["id"].as_str().unwrap().to_string();
    let movie_ep_id = comp_movie["linked_list"]["episodes"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let movie_folder = PathBuf::from(comp_movie["show"]["folder_path"].as_str().unwrap());
    assert!(movie_folder.is_dir());

    // Both Admin and Bob can view and stream the shared movie
    let (status, _, admin_movie) = h
        .json_req(
            "GET",
            &format!("/api/shows/{movie_show_id}"),
            Some(&admin_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admin_movie["show"]["id"], movie_show_id);

    let (status, _, streamed_bytes) = h
        .send(
            "GET",
            &format!("/api/episodes/{movie_ep_id}/stream"),
            &[("Cookie", admin_cookie.as_str())],
            Vec::new(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let mut expected_movie = Vec::new();
    expected_movie.extend_from_slice(movie_part1);
    expected_movie.extend_from_slice(movie_part2);
    assert_eq!(streamed_bytes, expected_movie);

    // 5. Per-user watch state isolation on the shared movie
    let (status, _, _) = h
        .json_req(
            "PATCH",
            &format!("/api/episodes/{movie_ep_id}/progress"),
            Some(&admin_cookie),
            Some(json!({ "position_sec": 950.0, "duration_sec": 1000.0 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = h
        .json_req(
            "PATCH",
            &format!("/api/episodes/{movie_ep_id}/progress"),
            Some(&bob_cookie),
            Some(json!({ "position_sec": 125.0, "duration_sec": 1000.0 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, admin_view) = h
        .json_req(
            "GET",
            &format!("/api/shows/{movie_show_id}"),
            Some(&admin_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        admin_view["linked_list"]["episodes"][0]["position_sec"],
        950.0
    );
    assert_eq!(admin_view["linked_list"]["episodes"][0]["watched"], true);

    let (status, _, bob_view) = h
        .json_req(
            "GET",
            &format!("/api/shows/{movie_show_id}"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        bob_view["linked_list"]["episodes"][0]["position_sec"],
        125.0
    );
    assert_eq!(bob_view["linked_list"]["episodes"][0]["watched"], false);

    // 6. Chunked upload #2: Bob uploads a private TV show (2 episodes via defer_scan + finalize)
    let ep1_bytes = b"PRIVATE-TV-EPISODE-ONE";
    let ep2_bytes = b"PRIVATE-TV-EPISODE-TWO";

    let (status, _, init_ep1) = h
        .json_req(
            "POST",
            "/api/uploads/init",
            Some(&bob_cookie),
            Some(json!({
                "show_name": "Bob Secret Show",
                "media_type": "tv",
                "visibility": "private",
                "relative_path": "Season 1/S01E01.mkv",
                "total_bytes": ep1_bytes.len()
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let batch_id = init_ep1["batch_id"].as_str().unwrap().to_string();
    let up1_id = init_ep1["upload_id"].as_str().unwrap().to_string();

    let (status, _, _) = h
        .send(
            "PUT",
            &format!("/api/uploads/{up1_id}/chunk?offset=0"),
            &[("Cookie", bob_cookie.as_str())],
            ep1_bytes.to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = h
        .json_req(
            "POST",
            &format!("/api/uploads/{up1_id}/complete"),
            Some(&bob_cookie),
            Some(json!({ "defer_scan": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Second episode in the same batch_id
    let (status, _, init_ep2) = h
        .json_req(
            "POST",
            "/api/uploads/init",
            Some(&bob_cookie),
            Some(json!({
                "batch_id": batch_id,
                "relative_path": "Season 1/S01E02.mkv",
                "total_bytes": ep2_bytes.len()
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let up2_id = init_ep2["upload_id"].as_str().unwrap().to_string();

    let (status, _, _) = h
        .send(
            "PUT",
            &format!("/api/uploads/{up2_id}/chunk?offset=0"),
            &[("Cookie", bob_cookie.as_str())],
            ep2_bytes.to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = h
        .json_req(
            "POST",
            &format!("/api/uploads/{up2_id}/complete"),
            Some(&bob_cookie),
            Some(json!({ "defer_scan": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Finalize batch -> indexes both episodes into one show
    let (status, _, finalized) = h
        .json_req(
            "POST",
            "/api/uploads/finalize",
            Some(&bob_cookie),
            Some(json!({ "batch_id": batch_id })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(finalized["show"]["name"], "Bob Secret Show");
    assert_eq!(finalized["show"]["visibility"], "private");
    assert_eq!(finalized["show"]["episode_count"], 2);
    let priv_show_id = finalized["show"]["id"].as_str().unwrap().to_string();
    let priv_ep_id = finalized["linked_list"]["episodes"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let priv_folder = PathBuf::from(finalized["show"]["folder_path"].as_str().unwrap());
    assert!(priv_folder.is_dir());

    // Bob sees his private show; Admin and Carol get 404 on show & episode stream
    let (status, _, _) = h
        .json_req(
            "GET",
            &format!("/api/shows/{priv_show_id}"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Unauthenticated preview & storyboard on private episode -> 401
    let (status, _, _) = h
        .send(
            "GET",
            &format!("/api/episodes/{priv_ep_id}/preview?t=5"),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = h
        .send(
            "GET",
            &format!("/api/episodes/{priv_ep_id}/storyboard"),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = h
        .send(
            "GET",
            &format!("/api/episodes/{priv_ep_id}/download"),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for other_cookie in [&admin_cookie, &carol_cookie] {
        let (status, _, _) = h
            .json_req(
                "GET",
                &format!("/api/shows/{priv_show_id}"),
                Some(other_cookie),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _, _) = h
            .send(
                "GET",
                &format!("/api/episodes/{priv_ep_id}/stream"),
                &[("Cookie", other_cookie.as_str())],
                Vec::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _, _) = h
            .send(
                "GET",
                &format!("/api/episodes/{priv_ep_id}/download"),
                &[("Cookie", other_cookie.as_str())],
                Vec::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _, _) = h
            .send(
                "GET",
                &format!("/api/episodes/{priv_ep_id}/preview?t=5"),
                &[("Cookie", other_cookie.as_str())],
                Vec::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _, _) = h
            .send(
                "GET",
                &format!("/api/episodes/{priv_ep_id}/storyboard"),
                &[("Cookie", other_cookie.as_str())],
                Vec::new(),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // Bob (the owner) can download his own private episode
    let (status, hdrs, dl_bytes) = h
        .send(
            "GET",
            &format!("/api/episodes/{priv_ep_id}/download"),
            &[("Cookie", bob_cookie.as_str())],
            Vec::new(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let disp = hdrs
        .get("content-disposition")
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("");
    assert!(disp.starts_with("attachment;"));
    assert_eq!(dl_bytes, ep1_bytes);

    // Owner Bob can access storyboard (200) and gets 400 on invalid preview timestamp
    let (status, _, bob_sb) = h
        .json_req(
            "GET",
            &format!("/api/episodes/{priv_ep_id}/storyboard"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(bob_sb["ready"].is_boolean());
    assert!(bob_sb["generating"].is_boolean());

    let (status, _, _) = h
        .json_req(
            "GET",
            &format!("/api/episodes/{priv_ep_id}/preview?t=-1"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 7. Path traversal & invalid extension rejection (400)
    for bad_path in [
        "../evil.mkv",
        "Season 1/../../evil.mp4",
        ".hidden.mp4",
        "hack.sh",
    ] {
        let (status, _, _) = h
            .json_req(
                "POST",
                "/api/uploads/init",
                Some(&bob_cookie),
                Some(json!({
                    "show_name": "Bad Upload",
                    "relative_path": bad_path,
                    "total_bytes": 100
                })),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for bad relative_path '{bad_path}'"
        );
    }

    // 8. Quota enforcement (413) and clearing quota via explicit `null`
    let (status, _, updated_bob) = h
        .json_req(
            "PATCH",
            &format!("/api/admin/users/{bob_id}"),
            Some(&admin_cookie),
            Some(json!({ "quota_bytes": 100 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated_bob["user"]["quota_bytes"], 100);

    let (status, _, _) = h
        .json_req(
            "POST",
            "/api/uploads/init",
            Some(&bob_cookie),
            Some(json!({
                "show_name": "Too Big",
                "relative_path": "big.mp4",
                "total_bytes": 500
            })),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Clear quota explicitly with null -> upload init succeeds, then cancel cleans up .part file
    let (status, _, cleared_bob) = h
        .json_req(
            "PATCH",
            &format!("/api/admin/users/{bob_id}"),
            Some(&admin_cookie),
            Some(json!({ "quota_bytes": null })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cleared_bob["user"]["quota_bytes"].is_null());

    let (status, _, cancel_init) = h
        .json_req(
            "POST",
            "/api/uploads/init",
            Some(&bob_cookie),
            Some(json!({
                "show_name": "Cancel Me",
                "relative_path": "cancel.mp4",
                "total_bytes": 500
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let cancel_id = cancel_init["upload_id"].as_str().unwrap().to_string();
    let part_file = h
        .media_root
        .join(".uploads")
        .join(format!("{cancel_id}.part"));
    assert!(part_file.is_file());

    let (status, _, cancel_resp) = h
        .json_req(
            "DELETE",
            &format!("/api/uploads/{cancel_id}"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancel_resp["cancelled"], true);
    assert!(!part_file.exists());

    // 9. Admin settings GET / PUT
    let (status, _, settings) = h
        .json_req("GET", "/api/admin/settings", Some(&admin_cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["signup_enabled"], true);
    assert_eq!(settings["has_signup_passcode"], true);
    assert!(settings["available_disk_bytes"].as_u64().unwrap() > 0);

    let (status, _, updated_settings) = h
        .json_req(
            "PUT",
            "/api/admin/settings",
            Some(&admin_cookie),
            Some(json!({
                "signup_enabled": false,
                "default_quota_bytes": 4096
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated_settings["signup_enabled"], false);
    assert_eq!(updated_settings["default_quota_bytes"], 4096);

    // 10. Deleting Bob's managed uploads removes both DB rows and disk directories under media_root
    let (status, _, del_priv) = h
        .json_req(
            "DELETE",
            &format!("/api/shows/{priv_show_id}"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(del_priv["deleted"], true);
    assert!(
        !priv_folder.exists(),
        "managed tv upload folder must be deleted from disk"
    );
    assert!(
        h.media_root.join("tv").is_dir(),
        "media_root/tv must stay intact"
    );

    let (status, _, del_movie) = h
        .json_req(
            "DELETE",
            &format!("/api/shows/{movie_show_id}"),
            Some(&bob_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(del_movie["deleted"], true);
    assert!(
        !movie_folder.exists(),
        "managed movie upload folder must be deleted from disk"
    );
    assert!(
        h.media_root.join("movies").is_dir(),
        "media_root/movies must stay intact"
    );

    // Deleting a non-managed show must NOT delete its directory from disk
    let (status, _, _) = h
        .json_req(
            "DELETE",
            &format!("/api/shows/{admin_show_id}"),
            Some(&admin_cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        Path::new(&admin_show_dir).is_dir(),
        "unmanaged admin show directory must remain on disk"
    );

    // cleanup_stale_uploads runs cleanly without errors
    assert_eq!(cleanup_stale_uploads(&h.state.store, &h.media_root), 0);
}
