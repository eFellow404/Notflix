use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use axum::http::StatusCode;
use serde_json::Value;
use tempfile::TempDir;

use notflix::server::{build_router, AppState, ServerConfig};
use notflix::storage::NotflixStore;

use crate::common::http::{oneshot_json, oneshot_send};

pub struct MultiUserHarness {
    pub app: axum::Router,
    pub state: AppState,
    pub _tmp: TempDir,
    pub media_root: PathBuf,
    pub outside_dir: PathBuf,
}

impl MultiUserHarness {
    pub fn new(auth_enabled: bool, trust_proxy: bool) -> Self {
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
            e2ee_enabled: false,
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
}

pub struct UploadTestContext {
    pub admin_cookie: String,
    pub bob_cookie: String,
    pub bob_id: String,
    pub carol_cookie: String,
    pub admin_show_id: String,
    pub admin_show_dir: PathBuf,
    pub movie_show_id: String,
    pub movie_folder: PathBuf,
}
