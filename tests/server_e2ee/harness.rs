use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use tempfile::TempDir;

use notflix::server::{build_router, AppState, ServerConfig};
use notflix::storage::NotflixStore;

use crate::common::http::{oneshot_json, oneshot_send, require_session_cookie};

pub fn b64(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Build a synthetic 64-byte NFV1 header and opaque ciphertext payload that never contains
/// the plaintext sentinel string (simple XOR with repeating key).
pub fn make_opaque_nfv1(plaintext: &[u8], chunk_size: u64, key: u8) -> (Vec<u8>, Vec<u8>) {
    let mut hdr = vec![0u8; 64];
    hdr[..4].copy_from_slice(b"NFV1");
    hdr[4] = 1; // version
    hdr[8..16].copy_from_slice(&chunk_size.to_le_bytes());

    let num_chunks = if plaintext.is_empty() {
        0
    } else {
        plaintext.len().div_ceil(chunk_size as usize)
    };
    let mut cipher = Vec::with_capacity(64 + plaintext.len() + num_chunks * 16);
    cipher.extend_from_slice(&hdr);
    for (i, chunk) in plaintext.chunks(chunk_size as usize).enumerate() {
        let mask = key.wrapping_add(i as u8).wrapping_mul(37).max(1);
        for &b in chunk {
            cipher.push(b ^ mask);
        }
        // 16-byte synthetic AEAD tag
        cipher.extend_from_slice(&[mask; 16]);
    }
    (hdr, cipher)
}

pub fn xor_opaque(data: &[u8], key: u8) -> Vec<u8> {
    data.iter().map(|&b| b ^ key).collect()
}

pub fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files_recursive(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

pub struct E2eeHarness {
    pub app: axum::Router,
    pub state: AppState,
    pub _tmp: TempDir,
    pub db_path: PathBuf,
    pub media_root: PathBuf,
}

impl E2eeHarness {
    pub fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().to_path_buf();
        let media_root = base.join("media");
        let db_path = base.join("vault.db");
        fs::create_dir_all(media_root.join(".uploads")).unwrap();
        fs::create_dir_all(media_root.join("vault")).unwrap();

        let store = NotflixStore::new(Some(db_path.clone())).unwrap();
        let cfg = ServerConfig {
            auth_enabled: true,
            e2ee_enabled: true,
            media_root: Some(media_root.clone()),
            min_free_bytes: 0,
            default_quota_bytes: None,
            trust_proxy: false,
        };
        let state = AppState::new(store, None, None, None, true).with_server_config(cfg);
        let app = build_router(state.clone());

        Self {
            app,
            state,
            _tmp: tmp,
            db_path,
            media_root,
        }
    }

    pub async fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (StatusCode, HashMap<String, Vec<String>>, Vec<u8>) {
        oneshot_send(&self.app, method, uri, headers, body).await
    }

    pub async fn json_req(
        &self,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        payload: Option<Value>,
    ) -> (StatusCode, HashMap<String, Vec<String>>, Value) {
        oneshot_json(&self.app, method, uri, cookie, payload).await
    }

    pub fn extract_cookie(headers: &HashMap<String, Vec<String>>) -> String {
        require_session_cookie(headers)
    }

    pub async fn setup_admin(
        &self,
        username: &str,
        passcode: Option<&str>,
    ) -> (String, String, Value) {
        let salt = b64(b"admin-salt-01234");
        let params = r#"{"m":65536,"t":3,"p":1}"#;
        let auth_secret = b64(b"admin-auth-secret-32-bytes-00001");
        let pk = b64(b"admin-mlkem-public-key-bytes");
        let sk = b64(b"admin-wrapped-private-key-bytes");

        let mut payload = json!({
            "username": username,
            "auth_secret": auth_secret,
            "kdf_salt": salt,
            "kdf_params": params,
            "pq_public_key": pk,
            "encrypted_private_key": sk,
        });
        if let Some(code) = passcode {
            payload["signup_passcode"] = json!(code);
        }
        let (status, hdrs, body) = self
            .json_req("POST", "/api/auth/setup", None, Some(payload))
            .await;
        assert_eq!(status, StatusCode::CREATED, "setup failed: {body}");
        let cookie = Self::extract_cookie(&hdrs);
        let user_id = body["user"]["id"].as_str().unwrap().to_string();
        (cookie, user_id, body)
    }

    pub async fn register_user(&self, username: &str, passcode: &str, tag: u8) -> (String, String) {
        let salt = b64(&[tag; 16]);
        let params = r#"{"m":65536,"t":3,"p":1}"#;
        let auth_secret = b64(&[tag.wrapping_add(1); 32]);
        let pk = b64(&[tag.wrapping_add(2); 48]);
        let sk = b64(&[tag.wrapping_add(3); 64]);

        let (status, hdrs, body) = self
            .json_req(
                "POST",
                "/api/auth/register",
                None,
                Some(json!({
                    "username": username,
                    "passcode": passcode,
                    "auth_secret": auth_secret,
                    "kdf_salt": salt,
                    "kdf_params": params,
                    "pq_public_key": pk,
                    "encrypted_private_key": sk,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "register failed: {body}");
        let cookie = Self::extract_cookie(&hdrs);
        let user_id = body["user"]["id"].as_str().unwrap().to_string();
        (cookie, user_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upload_nfv1_blob(
        &self,
        cookie: &str,
        blob_kind: &str,
        item_id: Option<&str>,
        header_bytes: &[u8],
        ciphertext: &[u8],
        chunk_size: u64,
        plain_size: u64,
    ) -> (String, String) {
        let mut init_payload = json!({
            "blob_kind": blob_kind,
            "total_cipher_bytes": ciphertext.len() as u64,
            "plain_size": plain_size,
            "chunk_size": chunk_size,
            "header_bytes": b64(header_bytes),
        });
        if let Some(iid) = item_id {
            init_payload["item_id"] = json!(iid);
        }
        let (st, _, init_body) = self
            .json_req(
                "POST",
                "/api/vault/uploads/init",
                Some(cookie),
                Some(init_payload),
            )
            .await;
        assert_eq!(
            st,
            StatusCode::CREATED,
            "vault upload init failed: {init_body}"
        );
        let upload_id = init_body["upload_id"].as_str().unwrap().to_string();
        let blob_id = init_body["blob_id"].as_str().unwrap().to_string();

        // Send in two chunks to exercise multi-chunk offset tracking.
        let split = ciphertext.len() / 2;
        let (st1, _, _) = self
            .send(
                "PUT",
                &format!("/api/vault/uploads/{upload_id}/chunk?offset=0"),
                &[("Cookie", cookie)],
                ciphertext[..split].to_vec(),
            )
            .await;
        assert_eq!(st1, StatusCode::OK);

        // Wrong offset should return 409 Conflict.
        let (st_conflict, _, _) = self
            .send(
                "PUT",
                &format!("/api/vault/uploads/{upload_id}/chunk?offset=0"),
                &[("Cookie", cookie)],
                vec![0u8; 4],
            )
            .await;
        assert_eq!(st_conflict, StatusCode::CONFLICT);

        let (st2, _, _) = self
            .send(
                "PUT",
                &format!("/api/vault/uploads/{upload_id}/chunk?offset={split}"),
                &[("Cookie", cookie)],
                ciphertext[split..].to_vec(),
            )
            .await;
        assert_eq!(st2, StatusCode::OK);

        let (st_done, _, done_body) = self
            .json_req(
                "POST",
                &format!("/api/vault/uploads/{upload_id}/complete"),
                Some(cookie),
                Some(json!({})),
            )
            .await;
        assert_eq!(st_done, StatusCode::OK, "complete failed: {done_body}");
        assert_eq!(done_body["completed"], true);
        assert_eq!(done_body["blob_id"], blob_id);

        (upload_id, blob_id)
    }
}
