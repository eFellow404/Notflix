use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use serde_json::json;

use notflix::server::cleanup_stale_uploads;

use crate::harness::{MultiUserHarness, UploadTestContext};

pub async fn verify_private_uploads_quota_settings_and_cleanup(
    h: &MultiUserHarness,
    ctx: UploadTestContext,
) {
    let UploadTestContext {
        admin_cookie,
        bob_cookie,
        bob_id,
        carol_cookie,
        admin_show_id,
        admin_show_dir,
        movie_show_id,
        movie_folder,
    } = ctx;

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
