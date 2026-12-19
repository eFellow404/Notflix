use std::fs;
use std::path::PathBuf;

use axum::http::StatusCode;
use serde_json::json;

use notflix::server::cleanup_stale_vault_uploads;

use crate::harness::{
    b64, collect_files_recursive, contains_subslice, make_opaque_nfv1, xor_opaque, E2eeHarness,
};

struct VaultAuditSentinels {
    secret_title: &'static [u8],
    secret_filename: &'static [u8],
    secret_video_content: &'static [u8],
    plaintext_video: Vec<u8>,
    chunk_size: u64,
    hdr: Vec<u8>,
    cipher_video: Vec<u8>,
    enc_meta: Vec<u8>,
}

fn build_sentinels() -> VaultAuditSentinels {
    let secret_title = b"TOP_SECRET_SHOW_TITLE";
    let secret_filename = b"S01E01_SECRET.mkv";
    let secret_video_content = b"PLAINTEXT_VIDEO_SENTINEL__";
    let mut plaintext_video = Vec::with_capacity(3000);
    while plaintext_video.len() < 3000 {
        plaintext_video.extend_from_slice(secret_video_content);
    }
    plaintext_video.truncate(3000);

    let chunk_size = 1024u64;
    let (hdr, cipher_video) = make_opaque_nfv1(&plaintext_video, chunk_size, 0x5A);
    let plain_meta = format!(
        r#"{{"title":"{}","file":"{}"}}"#,
        std::str::from_utf8(secret_title).unwrap(),
        std::str::from_utf8(secret_filename).unwrap()
    );
    let enc_meta = xor_opaque(plain_meta.as_bytes(), 0xA7);
    VaultAuditSentinels {
        secret_title,
        secret_filename,
        secret_video_content,
        plaintext_video,
        chunk_size,
        hdr,
        cipher_video,
        enc_meta,
    }
}

async fn verify_invalid_uploads_and_quota(
    h: &E2eeHarness,
    alice_cookie: &str,
    bob_cookie: &str,
    bob_id: &str,
    s: &VaultAuditSentinels,
) {
    // Bad NFV1 header magic and inconsistent sizes are rejected.
    let bad_hdr = vec![0u8; 64];
    let (st, _, _) = h
        .json_req(
            "POST",
            "/api/vault/uploads/init",
            Some(alice_cookie),
            Some(json!({
                "blob_kind": "video",
                "total_cipher_bytes": 1000,
                "plain_size": 900,
                "chunk_size": 1024,
                "header_bytes": b64(&bad_hdr),
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let mut good_hdr = vec![0u8; 64];
    good_hdr[..4].copy_from_slice(b"NFV1");
    let (st, _, _) = h
        .json_req(
            "POST",
            "/api/vault/uploads/init",
            Some(alice_cookie),
            Some(json!({
                "blob_kind": "video",
                "total_cipher_bytes": 10,
                "plain_size": 4096,
                "chunk_size": 1024,
                "header_bytes": b64(&good_hdr),
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Enforce user quota on vault uploads (413 Payload Too Large).
    let (st, _, _) = h
        .json_req(
            "PATCH",
            &format!("/api/admin/users/{bob_id}"),
            Some(alice_cookie),
            Some(json!({ "quota_bytes": 512 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st_quota, _, _) = h
        .json_req(
            "POST",
            "/api/vault/uploads/init",
            Some(bob_cookie),
            Some(json!({
                "blob_kind": "video",
                "total_cipher_bytes": s.cipher_video.len() as u64,
                "plain_size": s.plaintext_video.len() as u64,
                "chunk_size": s.chunk_size,
                "header_bytes": b64(&s.hdr),
            })),
        )
        .await;
    assert_eq!(st_quota, StatusCode::PAYLOAD_TOO_LARGE);
}

async fn verify_private_item_and_streaming(
    h: &E2eeHarness,
    alice_cookie: &str,
    alice_id: &str,
    bob_cookie: &str,
    s: &VaultAuditSentinels,
) -> (String, PathBuf) {
    // Alice uploads ciphertext blob and commits a PRIVATE item.
    let (priv_upload_id, priv_blob_id) = h
        .upload_nfv1_blob(
            alice_cookie,
            "video",
            None,
            &s.hdr,
            &s.cipher_video,
            s.chunk_size,
            s.plaintext_video.len() as u64,
        )
        .await;

    let enc_path = h
        .media_root
        .join("vault")
        .join(format!("{priv_blob_id}.enc"));
    assert!(enc_path.is_file());

    let (st, _, created_priv) = h
        .json_req(
            "POST",
            "/api/vault/items",
            Some(alice_cookie),
            Some(json!({
                "visibility": "private",
                "encrypted_metadata": b64(&s.enc_meta),
                "upload_ids": [priv_upload_id],
                "keys": [{
                    "user_id": alice_id,
                    "kem_ciphertext": b64(b"alice-kem-ct-priv"),
                    "wrapped_item_key": b64(b"alice-wrapped-key-priv"),
                }],
            })),
        )
        .await;
    assert_eq!(
        st,
        StatusCode::CREATED,
        "create item failed: {created_priv}"
    );
    let priv_item_id = created_priv["item"]["id"].as_str().unwrap().to_string();

    // Quota accounting must match committed blob size exactly (no double count).
    assert_eq!(
        h.state.store.user_storage_bytes(alice_id).unwrap(),
        s.cipher_video.len() as u64
    );

    // Bob cannot see Alice's private item or stream its ciphertext.
    let (st, _, bob_list) = h
        .json_req("GET", "/api/vault/items", Some(bob_cookie), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(bob_list["items"].as_array().unwrap().is_empty());

    let (st, _, _) = h
        .json_req(
            "GET",
            &format!("/api/vault/items/{priv_item_id}"),
            Some(bob_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, _, _) = h
        .send(
            "GET",
            &format!("/api/vault/blobs/{priv_blob_id}/stream"),
            &[("Cookie", bob_cookie)],
            Vec::new(),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Alice streams ciphertext via HTTP 206 byte range.
    let (st, hdrs, range_bytes) = h
        .send(
            "GET",
            &format!("/api/vault/blobs/{priv_blob_id}/stream"),
            &[("Cookie", alice_cookie), ("Range", "bytes=64-127")],
            Vec::new(),
        )
        .await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        hdrs.get("content-type").unwrap()[0],
        "application/octet-stream"
    );
    assert_eq!(hdrs.get("cache-control").unwrap()[0], "no-store");
    assert_eq!(range_bytes, s.cipher_video[64..128]);

    let (st_head, head_hdrs, head_body) = h
        .send(
            "HEAD",
            &format!("/api/vault/blobs/{priv_blob_id}/stream"),
            &[("Cookie", alice_cookie)],
            Vec::new(),
        )
        .await;
    assert_eq!(st_head, StatusCode::OK);
    assert!(head_body.is_empty());
    assert_eq!(
        head_hdrs.get("content-length").unwrap()[0],
        s.cipher_video.len().to_string()
    );

    (priv_item_id, enc_path)
}

#[allow(clippy::too_many_arguments)]
async fn verify_shared_item_keys_and_state(
    h: &E2eeHarness,
    alice_cookie: &str,
    alice_id: &str,
    bob_cookie: &str,
    bob_id: &str,
    carol_cookie: &str,
    carol_id: &str,
    s: &VaultAuditSentinels,
) -> (String, String) {
    // Alice creates a SHARED item granted initially only to Alice & Bob.
    let (shared_upload_id, shared_blob_id) = h
        .upload_nfv1_blob(
            alice_cookie,
            "video",
            None,
            &s.hdr,
            &s.cipher_video,
            s.chunk_size,
            s.plaintext_video.len() as u64,
        )
        .await;
    let (st, _, created_shared) = h
        .json_req(
            "POST",
            "/api/vault/items",
            Some(alice_cookie),
            Some(json!({
                "visibility": "shared",
                "encrypted_metadata": b64(&s.enc_meta),
                "upload_ids": [shared_upload_id],
                "keys": [
                    {
                        "user_id": alice_id,
                        "kem_ciphertext": b64(b"alice-kem-ct-shared"),
                        "wrapped_item_key": b64(b"alice-wrapped-key-shared"),
                    },
                    {
                        "user_id": bob_id,
                        "kem_ciphertext": b64(b"bob-kem-ct-shared"),
                        "wrapped_item_key": b64(b"bob-wrapped-key-shared"),
                    }
                ],
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let shared_item_id = created_shared["item"]["id"].as_str().unwrap().to_string();

    // Missing-recipients endpoint identifies Carol for the shared item (and NOT the private item).
    let (st, _, missing) = h
        .json_req(
            "GET",
            "/api/vault/items/missing-recipients",
            Some(alice_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let missing_items = missing["items"].as_array().unwrap();
    assert_eq!(missing_items.len(), 1);
    assert_eq!(missing_items[0]["item_id"], shared_item_id);
    let missing_users = missing_items[0]["missing_users"].as_array().unwrap();
    assert_eq!(missing_users.len(), 1);
    assert_eq!(missing_users[0]["user_id"], carol_id);

    // Bob (collaborator key-holder) can add Carol to the shared item, and cannot revoke.
    let (st, _, _) = h
        .json_req(
            "POST",
            &format!("/api/vault/items/{shared_item_id}/keys"),
            Some(bob_cookie),
            Some(json!({
                "key_epoch": 1,
                "keys": [{
                    "user_id": carol_id,
                    "kem_ciphertext": b64(b"carol-kem-ct-shared"),
                    "wrapped_item_key": b64(b"carol-wrapped-key-shared"),
                }],
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Carol now sees the shared item.
    let (st, _, carol_item) = h
        .json_req(
            "GET",
            &format!("/api/vault/items/{shared_item_id}"),
            Some(carol_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        carol_item["item"]["wrapped_item_key"],
        b64(b"carol-wrapped-key-shared")
    );

    // Bob cannot revoke keys.
    let (st, _, _) = h
        .json_req(
            "POST",
            &format!("/api/vault/items/{shared_item_id}/keys"),
            Some(bob_cookie),
            Some(json!({ "revoke_user_ids": [carol_id] })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Per-user encrypted playback state via PUT and POST (sendBeacon) is isolated.
    let alice_state = xor_opaque(b"position=420&ep=1", 0x33);
    let bob_state = xor_opaque(b"position=999&ep=2", 0x77);
    let (st, _, _) = h
        .json_req(
            "PUT",
            &format!("/api/vault/items/{shared_item_id}/state"),
            Some(alice_cookie),
            Some(json!({ "encrypted_state": b64(&alice_state) })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = h
        .json_req(
            "POST",
            &format!("/api/vault/items/{shared_item_id}/state"),
            Some(bob_cookie),
            Some(json!({ "encrypted_state": b64(&bob_state) })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, alice_st_resp) = h
        .json_req(
            "GET",
            &format!("/api/vault/items/{shared_item_id}/state"),
            Some(alice_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(alice_st_resp["encrypted_state"], b64(&alice_state));

    let (st, _, bob_st_resp) = h
        .json_req(
            "GET",
            &format!("/api/vault/items/{shared_item_id}/state"),
            Some(bob_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bob_st_resp["encrypted_state"], b64(&bob_state));

    // Owner Alice rotates key_epoch to 2 keeping only Alice -> Bob & Carol immediately lose access.
    let (st, _, _) = h
        .json_req(
            "POST",
            &format!("/api/vault/items/{shared_item_id}/keys"),
            Some(alice_cookie),
            Some(json!({
                "key_epoch": 2,
                "keys": [{
                    "user_id": alice_id,
                    "kem_ciphertext": b64(b"alice-kem-ct-e2"),
                    "wrapped_item_key": b64(b"alice-wrapped-key-e2"),
                }],
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = h
        .json_req(
            "GET",
            &format!("/api/vault/items/{shared_item_id}"),
            Some(bob_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    (shared_item_id, shared_blob_id)
}

fn audit_zero_knowledge_storage(h: &E2eeHarness, s: &VaultAuditSentinels) {
    // -----------------------------------------------------------------------
    // Zero-Knowledge Audit: raw SQLite DB (+WAL) and all files in vault/
    // -----------------------------------------------------------------------
    let mut files_to_scan = vec![h.db_path.clone()];
    let wal_path = h.db_path.with_extension("db-wal");
    if wal_path.exists() {
        files_to_scan.push(wal_path);
    }
    collect_files_recursive(&h.media_root.join("vault"), &mut files_to_scan);
    assert!(files_to_scan.len() >= 3, "expected DB + 2 vault blob files");

    for path in &files_to_scan {
        let raw = fs::read(path).unwrap();
        for sentinel in [
            s.secret_title,
            s.secret_filename,
            s.secret_video_content,
            b"position=420&ep=1".as_slice(),
            b"position=999&ep=2".as_slice(),
        ] {
            assert!(
                !contains_subslice(&raw, sentinel),
                "ZERO-KNOWLEDGE VIOLATION: sentinel {:?} found in {}",
                String::from_utf8_lossy(sentinel),
                path.display()
            );
        }
    }
}

#[tokio::test]
async fn vault_upload_stream_share_state_delete_and_zero_knowledge_audit() {
    let h = E2eeHarness::new();
    let (alice_cookie, alice_id, _) = h.setup_admin("alice", Some("invite-code")).await;
    let (bob_cookie, bob_id) = h.register_user("bob", "invite-code", 20).await;
    let (carol_cookie, carol_id) = h.register_user("carol", "invite-code", 40).await;

    let s = build_sentinels();
    verify_invalid_uploads_and_quota(&h, &alice_cookie, &bob_cookie, &bob_id, &s).await;

    let (priv_item_id, enc_path) =
        verify_private_item_and_streaming(&h, &alice_cookie, &alice_id, &bob_cookie, &s).await;
    let (shared_item_id, shared_blob_id) = verify_shared_item_keys_and_state(
        &h,
        &alice_cookie,
        &alice_id,
        &bob_cookie,
        &bob_id,
        &carol_cookie,
        &carol_id,
        &s,
    )
    .await;

    audit_zero_knowledge_storage(&h, &s);

    // Deleting items removes DB rows and unlinks <blob_id>.enc files from disk.
    let (st, _, del_priv) = h
        .json_req(
            "DELETE",
            &format!("/api/vault/items/{priv_item_id}"),
            Some(&alice_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del_priv["deleted_blobs"], 1);
    assert!(!enc_path.exists());

    let shared_enc_path = h
        .media_root
        .join("vault")
        .join(format!("{shared_blob_id}.enc"));
    let (st, _, _) = h
        .json_req(
            "DELETE",
            &format!("/api/vault/items/{shared_item_id}"),
            Some(&alice_cookie),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!shared_enc_path.exists());
    assert_eq!(h.state.store.user_storage_bytes(&alice_id).unwrap(), 0);

    // Cleanup helper removes stale uncommitted uploads.
    let cleaned = cleanup_stale_vault_uploads(&h.state.store, &h.media_root);
    assert_eq!(cleaned, 0);
}
