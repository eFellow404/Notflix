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

use notflix::server::{build_router, AppState};
use notflix::storage::NotflixStore;

pub struct TestServer {
    pub addr: SocketAddr,
    pub state: AppState,
    pub _tmp: TempDir,
    pub show_dir: std::path::PathBuf,
    pub base_dir: std::path::PathBuf,
}

impl TestServer {
    pub async fn start() -> Self {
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

    pub async fn raw_request(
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

    pub async fn req_json(&self, method: &str, path: &str, payload: Option<Value>) -> (u16, Value) {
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

    pub async fn create_show(&self, name: &str) -> (String, Vec<String>) {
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
