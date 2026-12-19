use std::collections::HashMap;
use std::fs;

use notflix::intro_detector::IntroSpan;
use serde_json::{json, Value};

use crate::harness::TestServer;

#[tokio::test]
async fn test_static_js_serving_missing_and_path_traversal() {
    let srv = TestServer::start().await;

    let (status, headers, body) = srv
        .raw_request("GET", "/static/js/utils.js", &[], None)
        .await;
    assert_eq!(status, 200);
    assert!(headers
        .get("content-type")
        .unwrap()
        .contains("application/javascript"));
    assert!(!body.is_empty());

    let (status, _, _) = srv
        .raw_request("GET", "/static/js/does-not-exist.js", &[], None)
        .await;
    assert_eq!(status, 404);

    let (status, _, _) = srv
        .raw_request("GET", "/static/js/../../Cargo.toml", &[], None)
        .await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn test_update_endpoints_never_crash_when_non_repo_or_offline() {
    let srv = TestServer::start().await;
    srv.state.set_repo_dir(srv.base_dir.clone());

    let (status, info) = srv.req_json("GET", "/api/update/status", None).await;
    assert_eq!(status, 200);
    assert_eq!(info["status"], "not_a_repo");

    let (status, checked) = srv
        .req_json(
            "POST",
            "/api/update/check",
            Some(json!({ "timeout_sec": 2 })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(checked["status"], "not_a_repo");

    let (status, applied) = srv
        .req_json(
            "POST",
            "/api/update/apply",
            Some(json!({ "timeout_sec": 2 })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(applied["updated"], false);
}

#[tokio::test]
async fn test_library_export_and_import_roundtrip() {
    let srv = TestServer::start().await;
    let (show_id, ep_ids) = srv.create_show("Export Show").await;
    let (ep1_id, ep2_id) = (&ep_ids[0], &ep_ids[1]);

    // Populate progress, watched state, intro, and outro markers
    let (status, _) = srv
        .req_json(
            "PATCH",
            &format!("/api/episodes/{ep1_id}/progress"),
            Some(json!({ "position_sec": 145.5, "duration_sec": 1320.0 })),
        )
        .await;
    assert_eq!(status, 200);

    let (status, _) = srv
        .req_json(
            "PATCH",
            &format!("/api/episodes/{ep2_id}/progress"),
            Some(json!({ "watched": true, "set_current": false })),
        )
        .await;
    assert_eq!(status, 200);

    let (status, _) = srv
        .req_json(
            "PATCH",
            &format!("/api/episodes/{ep1_id}/intro"),
            Some(json!({ "intro_start_sec": 18.0, "intro_end_sec": 78.0 })),
        )
        .await;
    assert_eq!(status, 200);

    let expected_outro = 1235.0;
    let mut outros = HashMap::new();
    outros.insert(
        ep1_id.clone(),
        IntroSpan {
            start_sec: expected_outro,
            end_sec: 1320.0,
            confidence: 0.96,
            source: "chapter".to_string(),
        },
    );
    outros.insert(
        ep2_id.clone(),
        IntroSpan {
            start_sec: expected_outro,
            end_sec: 1320.0,
            confidence: 0.96,
            source: "chapter".to_string(),
        },
    );
    srv.state
        .store
        .save_show_outros(&show_id, &outros, false)
        .unwrap();

    // Export watch history
    let (status, headers, export_bytes) = srv
        .raw_request("GET", "/api/library/export", &[], None)
        .await;
    assert_eq!(status, 200);
    assert!(headers
        .get("content-disposition")
        .unwrap_or(&String::new())
        .contains("notflix-watch-history.json"));
    let exported: Value = serde_json::from_slice(&export_bytes).unwrap();

    // Delete & re-add show so all progress/markers start fresh with new IDs
    let (status, _) = srv
        .req_json("DELETE", &format!("/api/shows/{show_id}"), None)
        .await;
    assert_eq!(status, 200);

    let (new_show_id, _) = srv.create_show("Export Show").await;

    // Invalid import body returns 400
    let (status, _) = srv
        .req_json("POST", "/api/library/import", Some(json!({ "bad": true })))
        .await;
    assert_eq!(status, 400);

    // Import exported watch history
    let (status, imported) = srv
        .req_json("POST", "/api/library/import", Some(exported))
        .await;
    assert_eq!(status, 200);
    assert_eq!(imported["ok"], true);
    assert!(imported["summary"].is_object());

    // Verify progress, watched flag, intro, and outro markers were restored
    let (status, restored) = srv
        .req_json("GET", &format!("/api/shows/{new_show_id}"), None)
        .await;
    assert_eq!(status, 200);
    let restored_eps = restored["linked_list"]["episodes"].as_array().unwrap();
    let r1 = &restored_eps[0];
    let r2 = &restored_eps[1];
    assert!((r1["position_sec"].as_f64().unwrap() - 145.5).abs() < 1e-6);
    assert_eq!(r2["watched"], true);
    assert!((r1["intro_start_sec"].as_f64().unwrap() - 18.0).abs() < 1e-6);
    assert!((r1["intro_end_sec"].as_f64().unwrap() - 78.0).abs() < 1e-6);
    assert!((r1["outro_start_sec"].as_f64().unwrap() - expected_outro).abs() < 1e-3);
}

#[tokio::test]
async fn test_download_endpoints_and_pwa_assets() {
    let srv = TestServer::start().await;
    fs::write(
        srv.show_dir.join("S01E01.srt"),
        "1\n00:00:01,000 --> 00:00:03,000\nHello offline world\n",
    )
    .unwrap();
    let (_, ep_ids) = srv.create_show("Download Test").await;
    let ep1_id = &ep_ids[0];

    // Full download GET with Content-Disposition attachment
    let (status, headers, body) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/download"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    let disp = headers.get("content-disposition").unwrap();
    assert!(disp.starts_with("attachment; filename=\""));
    assert!(disp.contains("Download Test - S01E01"));
    assert!(disp.contains(".mp4"));
    assert_eq!(body, b"FIRST-EPISODE-BYTES-ABCDEFGHIJ");

    // Partial 206 resume range on download
    let (status, headers, body) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/download"),
            &[("Range", "bytes=0-12")],
            None,
        )
        .await;
    assert_eq!(status, 206);
    assert_eq!(
        headers.get("content-range").map(String::as_str),
        Some("bytes 0-12/30")
    );
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .starts_with("attachment;"));
    assert_eq!(body, b"FIRST-EPISODE");

    // HEAD download returns length + Content-Disposition with empty body
    let (status, headers, body) = srv
        .raw_request(
            "HEAD",
            &format!("/api/episodes/{ep1_id}/download"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-length").map(String::as_str),
        Some("30")
    );
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .starts_with("attachment;"));
    assert!(body.is_empty());

    // Subtitle ?download=1 returns attachment header + WebVTT
    let (status, headers, body) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/subtitles/0?download=1"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert!(headers.get("content-disposition").unwrap().contains(".vtt"));
    let vtt = String::from_utf8(body).unwrap();
    assert!(vtt.contains("WEBVTT"));
    assert!(vtt.contains("Hello offline world"));

    // PWA Service Worker, Web Manifest, icon.svg, and offline.js
    let (status, headers, sw_body) = srv.raw_request("GET", "/sw.js", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/javascript; charset=utf-8")
    );
    assert_eq!(
        headers.get("service-worker-allowed").map(String::as_str),
        Some("/")
    );
    assert!(String::from_utf8(sw_body)
        .unwrap()
        .contains("notflix-offline-media-v1"));

    let (status, headers, manifest_body) =
        srv.raw_request("GET", "/manifest.json", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/manifest+json; charset=utf-8")
    );
    let manifest: Value = serde_json::from_slice(&manifest_body).unwrap();
    assert_eq!(manifest["name"], "Notflix");
    assert_eq!(manifest["display"], "standalone");

    let (status, headers, _) = srv.raw_request("GET", "/static/icon.svg", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/svg+xml")
    );

    let (status, headers, _) = srv
        .raw_request("GET", "/static/js/offline.js", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/javascript; charset=utf-8")
    );
}
