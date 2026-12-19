//! HTTP oneshot, query-encoding, and session-cookie helpers for integration tests.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use notflix::server::SESSION_COOKIE_NAME;

pub fn encode_query_component(s: &str) -> String {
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

pub async fn oneshot_send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, HashMap<String, Vec<String>>, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = builder.body(Body::from(body)).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let mut resp_headers: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(val) = v.to_str() {
            resp_headers
                .entry(k.as_str().to_ascii_lowercase())
                .or_default()
                .push(val.to_string());
        }
    }
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, resp_headers, bytes)
}

pub async fn oneshot_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<Value>,
) -> (StatusCode, HashMap<String, Vec<String>>, Value) {
    let mut headers = Vec::new();
    let cookie_hdr;
    if let Some(c) = cookie {
        cookie_hdr = c.to_string();
        headers.push(("Cookie", cookie_hdr.as_str()));
    }
    let body = match payload {
        Some(v) => {
            headers.push(("Content-Type", "application/json"));
            serde_json::to_vec(&v).unwrap()
        }
        None => Vec::new(),
    };
    let (status, resp_headers, bytes) = oneshot_send(app, method, uri, &headers, body).await;
    let json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "Expected JSON response for {method} {uri} (status {status}): {e} — body: {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, resp_headers, json)
}

pub fn extract_session_cookie(headers: &HashMap<String, Vec<String>>) -> Option<String> {
    let cookies = headers.get(header::SET_COOKIE.as_str())?;
    for raw in cookies {
        if let Some(pair) = raw.split(';').next() {
            let trimmed = pair.trim();
            if trimmed.starts_with(&format!("{SESSION_COOKIE_NAME}=")) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn require_session_cookie(headers: &HashMap<String, Vec<String>>) -> String {
    extract_session_cookie(headers)
        .unwrap_or_else(|| panic!("Missing Set-Cookie {SESSION_COOKIE_NAME}"))
}
