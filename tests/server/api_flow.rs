use serde_json::json;

use crate::common::http::encode_query_component;
use crate::harness::TestServer;

#[tokio::test]
async fn test_full_api_flow_and_range_streaming() {
    let srv = TestServer::start().await;

    // 1. Health check & UI shell
    let (status, health) = srv.req_json("GET", "/api/health", None).await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "ok");
    assert!(health["build_sha"].is_string());
    assert!(!health["build_sha"].as_str().unwrap().is_empty());

    let (status, _, html_bytes) = srv.raw_request("GET", "/", &[], None).await;
    assert_eq!(status, 200);
    let html = String::from_utf8(html_bytes).unwrap();
    assert!(html.contains("NOTFLIX"));

    // 2. Browse filesystem endpoint
    let browse_url = format!(
        "/api/fs/browse?path={}",
        encode_query_component(&srv.show_dir.to_string_lossy())
    );
    let (status, browse) = srv.req_json("GET", &browse_url, None).await;
    assert_eq!(status, 200);
    assert_eq!(browse["direct_video_count"], 2);

    // 3. Add TV folder -> intelligently ordered linked list
    let (status, created) = srv
        .req_json(
            "POST",
            "/api/shows",
            Some(json!({
                "folder_path": srv.show_dir.to_string_lossy(),
                "name": "Sample Show"
            })),
        )
        .await;
    assert_eq!(status, 201);
    let show_id = created["show"]["id"].as_str().unwrap().to_string();
    let eps = created["linked_list"]["episodes"].as_array().unwrap();
    let filenames: Vec<&str> = eps
        .iter()
        .map(|e| e["filename"].as_str().unwrap())
        .collect();
    assert_eq!(filenames, vec!["S01E01.mp4", "S01E02.mp4"]);
    assert_eq!(eps[0]["next_id"], eps[1]["id"]);
    assert_eq!(eps[1]["prev_id"], eps[0]["id"]);

    let ep1_id = eps[0]["id"].as_str().unwrap().to_string();
    let ep2_id = eps[1]["id"].as_str().unwrap().to_string();

    // 4. Save playback timeplace via PATCH and POST (sendBeacon compatibility)
    let (status, prog) = srv
        .req_json(
            "PATCH",
            &format!("/api/episodes/{ep1_id}/progress"),
            Some(json!({ "position_sec": 42.75, "duration_sec": 1200.0 })),
        )
        .await;
    assert_eq!(status, 200);
    assert!((prog["episode"]["position_sec"].as_f64().unwrap() - 42.75).abs() < 1e-6);

    let (status, prog2) = srv
        .req_json(
            "POST",
            &format!("/api/episodes/{ep1_id}/progress"),
            Some(json!({ "position_sec": 88.5, "duration_sec": 1200.0 })),
        )
        .await;
    assert_eq!(status, 200);
    assert!((prog2["episode"]["position_sec"].as_f64().unwrap() - 88.5).abs() < 1e-6);

    // 5. Click Next Episode -> advances linked list current pointer
    let (status, nxt) = srv
        .req_json(
            "POST",
            &format!("/api/shows/{show_id}/next"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(nxt["episode"]["id"], ep2_id);
    assert_eq!(nxt["linked_list"]["current_id"], ep2_id);

    // 6. Click Prev Episode -> returns to ep1 with saved timestamp intact
    let (status, prv) = srv
        .req_json(
            "POST",
            &format!("/api/shows/{show_id}/prev"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(prv["episode"]["id"], ep1_id);
    assert!((prv["episode"]["position_sec"].as_f64().unwrap() - 88.5).abs() < 1e-6);

    // 7. HTTP 206 Partial Content byte-range streaming
    let (status, headers, body) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/stream"),
            &[("Range", "bytes=0-12")],
            None,
        )
        .await;
    assert_eq!(status, 206);
    assert_eq!(
        headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(
        headers.get("content-range").map(String::as_str),
        Some("bytes 0-12/30")
    );
    assert_eq!(body, b"FIRST-EPISODE");

    // 7b. HEAD stream request returns headers with empty body
    let (status, headers, body) = srv
        .raw_request("HEAD", &format!("/api/episodes/{ep1_id}/stream"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-length").map(String::as_str),
        Some("30")
    );
    assert!(body.is_empty());

    // 8. Invalid byte range returns 416
    let (status, headers, _) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/stream"),
            &[("Range", "bytes=999-1000")],
            None,
        )
        .await;
    assert_eq!(status, 416);
    assert_eq!(
        headers.get("content-range").map(String::as_str),
        Some("bytes */30")
    );

    // 9. Server-only intro detection endpoint & live intro-status endpoint
    let (status, det) = srv
        .req_json(
            "POST",
            &format!("/api/shows/{show_id}/detect-intros"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    assert!(det.get("needs_client_visual_scan").is_none());
    assert!(det["scanning"].is_boolean());
    assert!(det["phase"].is_string());

    let (status, intro_st) = srv
        .req_json("GET", &format!("/api/shows/{show_id}/intro-status"), None)
        .await;
    assert_eq!(status, 200);
    assert!(intro_st["scanning"].is_boolean());
    assert!(intro_st["phase"].is_string());
    assert!(intro_st.get("needs_client_visual_scan").is_none());

    // 11. Manual intro override & clear
    let (status, manual) = srv
        .req_json(
            "PATCH",
            &format!("/api/episodes/{ep1_id}/intro"),
            Some(json!({ "intro_start_sec": 20.0, "intro_end_sec": 80.0 })),
        )
        .await;
    assert_eq!(status, 200);
    assert!((manual["episode"]["intro_start_sec"].as_f64().unwrap() - 20.0).abs() < 1e-6);
    assert_eq!(manual["episode"]["intro_source"], "manual");
    assert_eq!(manual["episode"]["next_id"], ep2_id);

    let (status, cleared) = srv
        .req_json(
            "PATCH",
            &format!("/api/episodes/{ep1_id}/intro"),
            Some(json!({ "clear": true })),
        )
        .await;
    assert_eq!(status, 200);
    assert!(cleared["episode"]["intro_start_sec"].is_null());

    // 12. Progress PATCH preserves next_id and watched toggle does not hijack current_episode_id
    let (status, watched_ep2) = srv
        .req_json(
            "PATCH",
            &format!("/api/episodes/{ep2_id}/progress"),
            Some(json!({ "watched": true, "set_current": false })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(watched_ep2["episode"]["watched"], true);
    assert_eq!(watched_ep2["episode"]["prev_id"], ep1_id);

    let (status, show_after) = srv
        .req_json("GET", &format!("/api/shows/{show_id}"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(show_after["linked_list"]["current_id"], ep1_id);

    // 13. Bulk season watched endpoint + show rename + season summary stats
    let (status, bulk) = srv
        .req_json(
            "POST",
            &format!("/api/shows/{show_id}/watched"),
            Some(json!({
                "episode_ids": [ep1_id, ep2_id],
                "watched": false,
                "reset_position": true
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert!(bulk["linked_list"]["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["watched"] == false));

    let (status, renamed) = srv
        .req_json(
            "PATCH",
            &format!("/api/shows/{show_id}"),
            Some(json!({ "name": "Renamed Sample Show" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(renamed["show"]["name"], "Renamed Sample Show");

    let (status, shows_list) = srv.req_json("GET", "/api/shows", None).await;
    assert_eq!(status, 200);
    assert_eq!(shows_list["shows"][0]["season_count"], 1);
    assert_eq!(shows_list["shows"][0]["main_episode_count"], 2);
}
