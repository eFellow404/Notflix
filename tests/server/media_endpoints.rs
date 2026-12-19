use std::fs;

use notflix::media::{poster_cache_dir, StoryboardMeta};

use crate::harness::TestServer;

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
