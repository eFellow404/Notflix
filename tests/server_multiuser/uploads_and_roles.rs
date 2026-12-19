use std::fs;
use std::path::PathBuf;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::http::{
    encode_query_component as encode_query, extract_session_cookie as extract_cookie_pair,
};
use crate::harness::{MultiUserHarness, UploadTestContext};
use crate::private_quota_cleanup::verify_private_uploads_quota_settings_and_cleanup;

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

    let ctx = UploadTestContext {
        admin_cookie,
        bob_cookie,
        bob_id,
        carol_cookie,
        admin_show_id,
        admin_show_dir,
        movie_show_id,
        movie_folder,
    };
    verify_private_uploads_quota_settings_and_cleanup(&h, ctx).await;
}
