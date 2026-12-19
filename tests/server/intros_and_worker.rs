use std::collections::HashMap;
use std::fs;

use serde_json::{json, Value};
use tempfile::TempDir;

use notflix::server::AppState;
use notflix::storage::NotflixStore;

use crate::common::build_minimal_mkv_with_chapters;
use crate::harness::TestServer;

#[tokio::test]
async fn test_server_only_chapter_intro_and_outro_detection_and_status() {
    let srv = TestServer::start().await;
    let chapter_dir = srv.base_dir.join("ChapterShow");
    fs::create_dir_all(&chapter_dir).unwrap();

    let ep1_bytes = build_minimal_mkv_with_chapters(&[
        (0.0, 25.0, "Cold Open"),
        (25.0, 88.0, "Opening Credits"),
        (88.0, 1120.0, "Main"),
        (1120.0, 1200.0, "End Credits"),
    ]);
    let ep2_bytes = build_minimal_mkv_with_chapters(&[
        (0.0, 15.0, "Cold Open"),
        (15.0, 78.0, "Opening Credits"),
        (78.0, 1130.0, "Main"),
        (1130.0, 1200.0, "End Credits"),
    ]);
    fs::write(chapter_dir.join("S01E01.mkv"), ep1_bytes).unwrap();
    fs::write(chapter_dir.join("S01E02.mkv"), ep2_bytes).unwrap();

    let (status, created) = srv
        .req_json(
            "POST",
            "/api/shows",
            Some(json!({
                "folder_path": chapter_dir.to_string_lossy(),
                "name": "Chapter Show"
            })),
        )
        .await;
    assert_eq!(status, 201);
    let show_id = created["show"]["id"].as_str().unwrap().to_string();
    let eps = created["linked_list"]["episodes"].as_array().unwrap();
    assert_eq!(eps.len(), 2);
    let ep1_id = eps[0]["id"].as_str().unwrap().to_string();
    let ep2_id = eps[1]["id"].as_str().unwrap().to_string();

    let (status, det) = srv
        .req_json(
            "POST",
            &format!("/api/shows/{show_id}/detect-intros"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(det["scanning"], false);
    assert_eq!(det["method"], "chapters");
    assert_eq!(det["detected_count"], 2);
    assert_eq!(det["outro_detected_count"], 2);
    assert!(det.get("needs_client_visual_scan").is_none());

    let ep_by_id: HashMap<&str, &Value> = det["linked_list"]["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["id"].as_str().unwrap(), e))
        .collect();
    assert!(
        (ep_by_id[ep1_id.as_str()]["intro_start_sec"]
            .as_f64()
            .unwrap()
            - 25.0)
            .abs()
            < 1e-6
    );
    assert!((ep_by_id[ep1_id.as_str()]["intro_end_sec"].as_f64().unwrap() - 88.0).abs() < 1e-6);
    assert!(
        (ep_by_id[ep1_id.as_str()]["outro_start_sec"]
            .as_f64()
            .unwrap()
            - 1120.0)
            .abs()
            < 1e-6
    );
    assert!(
        (ep_by_id[ep2_id.as_str()]["intro_start_sec"]
            .as_f64()
            .unwrap()
            - 15.0)
            .abs()
            < 1e-6
    );
    assert!((ep_by_id[ep2_id.as_str()]["intro_end_sec"].as_f64().unwrap() - 78.0).abs() < 1e-6);
    assert!(
        (ep_by_id[ep2_id.as_str()]["outro_start_sec"]
            .as_f64()
            .unwrap()
            - 1130.0)
            .abs()
            < 1e-6
    );

    let (status, intro_st) = srv
        .req_json("GET", &format!("/api/shows/{show_id}/intro-status"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(intro_st["scanning"], false);
    assert_eq!(intro_st["detected_count"], 2);
    assert_eq!(intro_st["outro_detected_count"], 2);
    assert_eq!(intro_st["method"], "chapters");
}

#[tokio::test]
async fn test_background_processor_scans_unscanned_shows_without_connections() {
    let tmp = TempDir::new().unwrap();
    let show_dir = tmp.path().join("IdleShow");
    fs::create_dir_all(&show_dir).unwrap();

    let ep_bytes = build_minimal_mkv_with_chapters(&[
        (0.0, 20.0, "Cold Open"),
        (20.0, 75.0, "Opening Credits"),
        (75.0, 1140.0, "Main"),
        (1140.0, 1200.0, "End Credits"),
    ]);
    fs::write(show_dir.join("S01E01.mkv"), &ep_bytes).unwrap();
    fs::write(show_dir.join("S01E02.mkv"), &ep_bytes).unwrap();

    let store = NotflixStore::new(Some(tmp.path().join("idle.db"))).unwrap();
    let (show, _) = store
        .add_show(&show_dir.to_string_lossy(), Some("Idle Show"))
        .unwrap();
    assert!(show.intro_scanned_at.is_none());

    let state = AppState::new(store.clone(), None, None, None, true);
    let bg = state.start_background_processor();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut scanned = false;
    while tokio::time::Instant::now() < deadline {
        if let Some((updated_show, _)) = store.get_show(&show.id).unwrap() {
            if updated_show.intro_scanned_at.is_some() {
                scanned = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    bg.abort();
    assert!(scanned, "background processor should scan unscanned shows");

    let (_, ll) = store.get_show(&show.id).unwrap().unwrap();
    assert_eq!(ll.len(), 2);
    for ep in ll.iter() {
        assert!((ep.intro_start_sec.unwrap() - 20.0).abs() < 1e-6);
        assert!((ep.intro_end_sec.unwrap() - 75.0).abs() < 1e-6);
        assert_eq!(ep.intro_source, "chapters");
        assert!((ep.outro_start_sec.unwrap() - 1140.0).abs() < 1e-6);
    }
}
