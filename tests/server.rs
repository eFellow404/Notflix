//! Integration tests for the Notflix HTTP server, REST API, static assets, and byte-range streaming.

mod common;

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::Request;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};

use notflix::intro_detector::IntroSpan;
use notflix::media::{poster_cache_dir, StoryboardMeta};
use notflix::server::{build_router, AppState};
use notflix::storage::NotflixStore;

struct TestServer {
    addr: SocketAddr,
    state: AppState,
    _tmp: TempDir,
    show_dir: std::path::PathBuf,
    base_dir: std::path::PathBuf,
}

impl TestServer {
    async fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let base_dir = tmp.path().to_path_buf();
        let show_dir = base_dir.join("SampleTV");
        fs::create_dir_all(&show_dir).unwrap();
        fs::write(
            show_dir.join("S01E02.mp4"),
            b"SECOND-EPISODE-BYTES-0123456789",
        )
        .unwrap();
        fs::write(
            show_dir.join("S01E01.mp4"),
            b"FIRST-EPISODE-BYTES-ABCDEFGHIJ",
        )
        .unwrap();

        let store = NotflixStore::new(Some(base_dir.join("test.db"))).unwrap();
        let state = AppState::new(store, None, None, None, true);
        let app = build_router(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            addr,
            state,
            _tmp: tmp,
            show_dir,
            base_dir,
        }
    }

    async fn raw_request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> (u16, HashMap<String, String>, Vec<u8>) {
        let stream = TcpStream::connect(self.addr).await.unwrap();
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("Host", format!("127.0.0.1:{}", self.addr.port()));

        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }

        let payload = body.unwrap_or_default();
        let req = builder.body(Full::new(Bytes::from(payload))).unwrap();
        let resp = sender.send_request(req).await.unwrap();

        let status = resp.status().as_u16();
        let mut resp_headers = HashMap::new();
        for (k, v) in resp.headers() {
            if let Ok(val) = v.to_str() {
                resp_headers.insert(k.as_str().to_ascii_lowercase(), val.to_string());
            }
        }
        let body_bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, resp_headers, body_bytes)
    }

    async fn req_json(&self, method: &str, path: &str, payload: Option<Value>) -> (u16, Value) {
        let (headers, body) = match payload {
            Some(v) => (
                vec![("Content-Type", "application/json")],
                Some(serde_json::to_vec(&v).unwrap()),
            ),
            None => (vec![], None),
        };
        let (status, _, bytes) = self.raw_request(method, path, &headers, body).await;
        let json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "Invalid JSON response (status {status}): {e} — body: {}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, json)
    }

    async fn create_show(&self, name: &str) -> (String, Vec<String>) {
        let (status, created) = self
            .req_json(
                "POST",
                "/api/shows",
                Some(json!({
                    "folder_path": self.show_dir.to_string_lossy(),
                    "name": name
                })),
            )
            .await;
        assert_eq!(status, 201);
        let show_id = created["show"]["id"].as_str().unwrap().to_string();
        let ep_ids = created["linked_list"]["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_string())
            .collect();
        (show_id, ep_ids)
    }
}

fn encode_query_component(s: &str) -> String {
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
async fn test_show_poster_endpoint_and_has_poster_flag() {
    let srv = TestServer::start().await;
    let (show_id, _) = srv.create_show("Poster Show").await;

    // Without a poster file: has_poster is false and /poster returns 404
    let (status, shows_before) = srv.req_json("GET", "/api/shows", None).await;
    assert_eq!(status, 200);
    assert_eq!(shows_before["shows"][0]["has_poster"], false);

    let (status, _, _) = srv
        .raw_request("GET", &format!("/api/shows/{show_id}/poster"), &[], None)
        .await;
    assert_eq!(status, 404);

    // Add poster.jpg -> has_poster becomes true and /poster serves image/jpeg
    let fake_jpeg = b"\xff\xd8\xff\xe0\x00\x10JFIF-POSTER-BYTES".to_vec();
    fs::write(srv.show_dir.join("poster.jpg"), &fake_jpeg).unwrap();

    let (status, shows_after) = srv.req_json("GET", "/api/shows", None).await;
    assert_eq!(status, 200);
    assert_eq!(shows_after["shows"][0]["has_poster"], true);

    let (status, headers, body) = srv
        .raw_request("GET", &format!("/api/shows/{show_id}/poster"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert!(headers
        .get("cache-control")
        .unwrap_or(&String::new())
        .contains("max-age=3600"));
    assert_eq!(body, fake_jpeg);
}

#[tokio::test]
async fn test_episode_tracks_subtitles_and_thumbnail_endpoints() {
    let srv = TestServer::start().await;

    // Add sidecar SRT subtitle and sidecar JPG thumbnail for S01E01.mp4
    fs::write(
        srv.show_dir.join("S01E01.en.srt"),
        "1\n00:00:01,000 --> 00:00:03,500\nHello Notflix!\n",
    )
    .unwrap();
    let fake_thumb = b"\xff\xd8\xff\xe0\x00\x10JFIF-THUMB-BYTES".to_vec();
    fs::write(srv.show_dir.join("S01E01.jpg"), &fake_thumb).unwrap();

    let (_, ep_ids) = srv.create_show("Track Show").await;
    let (ep1_id, ep2_id) = (&ep_ids[0], &ep_ids[1]);

    // GET /api/episodes/{id}/tracks
    let (status, tracks) = srv
        .req_json("GET", &format!("/api/episodes/{ep1_id}/tracks"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(tracks["subtitles"].as_array().unwrap().len(), 1);
    assert!(tracks["audio"].is_array());
    assert!(tracks["needs_remux_hint"].is_boolean());

    // GET /api/episodes/{id}/subtitles/0 -> WebVTT converted from SRT
    let (status, headers, body) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/subtitles/0"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert!(headers.get("content-type").unwrap().contains("text/vtt"));
    let vtt = String::from_utf8(body).unwrap();
    assert!(vtt.starts_with("WEBVTT"));
    assert!(vtt.contains("00:00:01.000 --> 00:00:03.500"));
    assert!(vtt.contains("Hello Notflix!"));

    // Out-of-range subtitle index returns 404
    let (status, _, _) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/subtitles/9"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 404);

    // Sidecar thumbnail returns 200 image/jpeg
    let (status, headers, body) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep1_id}/thumbnail"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert_eq!(body, fake_thumb);

    // Episode without sidecar thumbnail (and non-decodable dummy bytes) returns 404
    let (status, _, _) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep2_id}/thumbnail"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 404);
}

fn ebml_vint_size(n: usize) -> Vec<u8> {
    if n < 0x7f {
        vec![0x80 | (n as u8)]
    } else if n < 0x3fff {
        (0x4000u16 | (n as u16)).to_be_bytes().to_vec()
    } else {
        (0x1000_0000u32 | (n as u32)).to_be_bytes().to_vec()
    }
}

fn ebml_elem(eid_bytes: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(eid_bytes.len() + 4 + payload.len());
    out.extend_from_slice(eid_bytes);
    out.extend_from_slice(&ebml_vint_size(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn build_minimal_mkv_with_chapters(chapters: &[(f64, f64, &str)]) -> Vec<u8> {
    let mut atoms = Vec::new();
    for &(start_s, end_s, title) in chapters {
        let start_ns = (start_s * 1_000_000_000.0) as u64;
        let end_ns = (end_s * 1_000_000_000.0) as u64;
        let disp = ebml_elem(&[0x80], &ebml_elem(&[0x85], title.as_bytes()));
        let mut body = Vec::new();
        body.extend_from_slice(&ebml_elem(&[0x91], &start_ns.to_be_bytes()));
        body.extend_from_slice(&ebml_elem(&[0x92], &end_ns.to_be_bytes()));
        body.extend_from_slice(&disp);
        atoms.extend_from_slice(&ebml_elem(&[0xb6], &body));
    }
    let edition = ebml_elem(&[0x45, 0xb9], &atoms);
    let chapters_el = ebml_elem(&[0x10, 0x43, 0xa7, 0x70], &edition);
    let ebml_header = ebml_elem(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &ebml_elem(&[0x42, 0x82], b"matroska"),
    );
    let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &chapters_el);
    let mut out = ebml_header;
    out.extend_from_slice(&segment);
    out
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
async fn test_episode_preview_and_storyboard_endpoints() {
    let srv = TestServer::start().await;
    let (_show_id, ep_ids) = srv.create_show("Preview Show").await;
    let ep_id = &ep_ids[0];

    // Invalid preview timestamp -> 400
    let (status, _) = srv
        .req_json("GET", &format!("/api/episodes/{ep_id}/preview?t=-5"), None)
        .await;
    assert_eq!(status, 400);

    // Nonexistent episode -> 404
    let (status, _) = srv
        .req_json("GET", "/api/episodes/nonexistent/preview?t=10", None)
        .await;
    assert_eq!(status, 404);

    // Storyboard status before cache exists -> 200 JSON with boolean ready & generating
    let (status, sb) = srv
        .req_json("GET", &format!("/api/episodes/{ep_id}/storyboard"), None)
        .await;
    assert_eq!(status, 200);
    assert!(sb["ready"].is_boolean());
    assert!(sb["generating"].is_boolean());
    assert_eq!(sb["ready"], false);

    // Storyboard image before cache exists -> 404
    let (status, _, _) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep_id}/storyboard/image"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 404);

    // Pre-populate cached sprite JPEG and metadata JSON
    let safe_id: String = ep_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let sprites_dir = srv.state.store.db_dir().join("thumbs").join("sprites");
    fs::create_dir_all(&sprites_dir).unwrap();
    let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
    let meta = StoryboardMeta {
        width: notflix::media::STORYBOARD_TILE_WIDTH,
        height: notflix::media::STORYBOARD_TILE_HEIGHT,
        cols: 12,
        rows: 1,
        interval_sec: 10.0,
        frame_count: 12,
        duration_sec: 120.0,
    };
    fs::write(sprites_dir.join(format!("{safe_id}.jpg")), &fake_jpeg).unwrap();
    fs::write(
        sprites_dir.join(format!("{safe_id}.json")),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();

    // Cached storyboard metadata endpoint
    let (status, sb_ready) = srv
        .req_json("GET", &format!("/api/episodes/{ep_id}/storyboard"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(sb_ready["ready"], true);
    assert_eq!(sb_ready["generating"], false);
    assert_eq!(sb_ready["width"], notflix::media::STORYBOARD_TILE_WIDTH);
    assert_eq!(sb_ready["height"], notflix::media::STORYBOARD_TILE_HEIGHT);
    assert_eq!(
        sb_ready["image_url"],
        format!("/api/episodes/{ep_id}/storyboard/image")
    );

    // Cached storyboard image endpoint
    let (status, headers, img_bytes) = srv
        .raw_request(
            "GET",
            &format!("/api/episodes/{ep_id}/storyboard/image"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert_eq!(img_bytes, fake_jpeg);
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

#[tokio::test]
async fn test_show_poster_serves_cached_poster_and_local_overrides() {
    let srv = TestServer::start().await;
    let (show_id, _) = srv.create_show("Cached Poster Show").await;

    let cache_dir = poster_cache_dir(&srv.state.store.db_dir());
    fs::create_dir_all(&cache_dir).unwrap();
    let cached_path = cache_dir.join(format!("{show_id}.jpg"));
    let cached_jpeg = b"\xff\xd8\xff\xe0\x00\x10JFIF-CACHED-POSTER-BYTES".to_vec();
    fs::write(&cached_path, &cached_jpeg).unwrap();

    // Cached poster sets has_poster=true and is served by /poster
    let (status, shows) = srv.req_json("GET", "/api/shows", None).await;
    assert_eq!(status, 200);
    assert_eq!(shows["shows"][0]["has_poster"], true);

    let (status, headers, body) = srv
        .raw_request("GET", &format!("/api/shows/{show_id}/poster"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert_eq!(body, cached_jpeg);

    // Local poster in the show folder always overrides the cached poster
    let local_png = b"\x89PNG\r\n\x1a\nLOCAL-POSTER-BYTES".to_vec();
    fs::write(srv.show_dir.join("poster.png"), &local_png).unwrap();

    let (status, headers, body) = srv
        .raw_request("GET", &format!("/api/shows/{show_id}/poster"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/png")
    );
    assert_eq!(body, local_png);

    // Deleting the show cleans up the cached poster file
    let (status, _) = srv
        .req_json("DELETE", &format!("/api/shows/{show_id}"), None)
        .await;
    assert_eq!(status, 200);
    assert!(
        !cached_path.exists(),
        "expected cached poster at {} to be removed when show is deleted",
        cached_path.display()
    );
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
