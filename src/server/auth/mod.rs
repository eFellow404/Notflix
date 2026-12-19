//! Multi-user authentication, session cookies, IP rate limiting, and admin management endpoints.

mod admin;
mod handlers;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Extension, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Serialize;

use crate::error::{NotflixError, Result};
use crate::storage::{UserRecord, UserScope};

use super::http::{json_no_store, lock_unpoisoned};
use super::AppState;

pub(in crate::server) use admin::{
    handle_admin_create_user, handle_admin_delete_user, handle_admin_get_settings,
    handle_admin_list_users, handle_admin_update_settings, handle_admin_update_user,
};
pub(in crate::server) use handlers::{
    handle_auth_kdf_params, handle_auth_login, handle_auth_logout, handle_auth_password,
    handle_auth_register, handle_auth_setup, handle_auth_status,
};

/// Name of the HTTP-only session cookie used by `notflix-server`.
pub const SESSION_COOKIE_NAME: &str = "notflix_session";

const SESSION_COOKIE_MAX_AGE_SECS: i64 = 2_592_000; // 30 days
const RATE_LIMIT_MAX_ATTEMPTS: usize = 8;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(5 * 60);
const RATE_LIMIT_MAX_TRACKED_IPS: usize = 4096;

/// In-memory sliding-window rate limiter for login and invite-code registration failures.
pub(in crate::server) struct LoginRateLimiter {
    attempts: StdMutex<HashMap<String, VecDeque<Instant>>>,
}

impl LoginRateLimiter {
    pub(in crate::server) fn new() -> Self {
        Self {
            attempts: StdMutex::new(HashMap::new()),
        }
    }

    pub(super) fn check(&self, ip: &str) -> Result<()> {
        let now = Instant::now();
        let mut guard = lock_unpoisoned(&self.attempts);
        if let Some(queue) = guard.get_mut(ip) {
            prune_old(queue, now);
            if queue.len() >= RATE_LIMIT_MAX_ATTEMPTS {
                return Err(NotflixError::TooManyRequests(
                    "Too many failed attempts. Please try again in a few minutes.".to_string(),
                ));
            }
            if queue.is_empty() {
                guard.remove(ip);
            }
        }
        Ok(())
    }

    pub(super) fn record_failure(&self, ip: &str) {
        let now = Instant::now();
        let mut guard = lock_unpoisoned(&self.attempts);

        if guard.len() >= RATE_LIMIT_MAX_TRACKED_IPS && !guard.contains_key(ip) {
            guard.retain(|_, q| {
                prune_old(q, now);
                !q.is_empty()
            });
        }

        let queue = guard.entry(ip.to_string()).or_default();
        prune_old(queue, now);
        queue.push_back(now);
    }

    pub(super) fn clear(&self, ip: &str) {
        lock_unpoisoned(&self.attempts).remove(ip);
    }
}

fn prune_old(queue: &mut VecDeque<Instant>, now: Instant) {
    while let Some(&front) = queue.front() {
        if now.saturating_duration_since(front) >= RATE_LIMIT_WINDOW {
            queue.pop_front();
        } else {
            break;
        }
    }
}

/// Extract client IP for rate limiting, honoring `X-Forwarded-For` when `trust_proxy` is enabled.
fn extract_client_ip(
    headers: &HeaderMap,
    connect_info: Option<&ConnectInfo<SocketAddr>>,
    trust_proxy: bool,
) -> String {
    if trust_proxy {
        if let Some(xff) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| raw.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return xff.to_string();
        }
    }
    match connect_info {
        Some(ConnectInfo(addr)) => addr.ip().to_string(),
        None => "unknown".to_string(),
    }
}

pub(super) fn check_rate_limit(
    state: &AppState,
    headers: &HeaderMap,
    connect_info: Option<&Extension<ConnectInfo<SocketAddr>>>,
) -> Result<String> {
    let ip = extract_client_ip(
        headers,
        connect_info.map(|Extension(ci)| ci),
        state.server_config.trust_proxy,
    );
    state.rate_limiter.check(&ip)?;
    Ok(ip)
}

pub(super) fn require_auth_enabled(state: &AppState, msg: &str) -> Result<()> {
    if !state.server_config.auth_enabled {
        return Err(NotflixError::Forbidden(msg.to_string()));
    }
    Ok(())
}

/// Extract the raw session token from the `notflix_session` cookie or `Authorization: Bearer` header.
pub(super) fn extract_session_token(headers: &HeaderMap) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            if let Some((name, value)) = part.trim().split_once('=') {
                if name.trim() == SESSION_COOKIE_NAME {
                    let token = value.trim();
                    if !token.is_empty() {
                        return Some(token.to_string());
                    }
                }
            }
        }
    }

    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| s.len() > 7 && s[..7].eq_ignore_ascii_case("bearer "))
        .map(|s| s[7..].trim())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn is_forwarded_https(headers: &HeaderMap, trust_proxy: bool) -> bool {
    if !trust_proxy {
        return false;
    }

    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(',').next())
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("https"))
    {
        return true;
    }

    headers
        .get("forwarded")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|forwarded| {
            forwarded
                .split(',')
                .flat_map(|el| el.split(';'))
                .filter_map(|p| p.trim().split_once('='))
                .any(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("proto")
                        && v.trim().trim_matches('"').eq_ignore_ascii_case("https")
                })
        })
}

fn attach_session_cookie(
    resp: &mut Response,
    token: Option<&str>,
    headers: &HeaderMap,
    trust_proxy: bool,
) {
    let secure = if is_forwarded_https(headers, trust_proxy) {
        "; Secure"
    } else {
        ""
    };
    let (value, max_age) = match token {
        Some(tok) => (tok, SESSION_COOKIE_MAX_AGE_SECS),
        None => ("", 0),
    };
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}{secure}"
    );
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
}

pub(super) fn respond_with_session_cookie(
    status: StatusCode,
    payload: impl Serialize,
    token: Option<&str>,
    headers: &HeaderMap,
    trust_proxy: bool,
) -> Response {
    let mut resp = json_no_store(status, payload);
    attach_session_cookie(&mut resp, token, headers, trust_proxy);
    resp
}

pub(super) fn require_non_empty(val: Option<String>, key: &str) -> Result<String> {
    val.filter(|s| !s.is_empty())
        .ok_or_else(|| NotflixError::BadRequest(format!("{key} is required")))
}

/// Resolve the caller's authorization scope.
///
/// In local mode (`!auth_enabled`), immediately returns `UserScope::Local` without inspecting headers.
/// In server mode (`auth_enabled`), requires a valid non-expired session cookie or bearer token.
pub(in crate::server) fn resolve_scope(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(UserScope, Option<UserRecord>)> {
    if !state.server_config.auth_enabled {
        return Ok((UserScope::Local, None));
    }
    let token = extract_session_token(headers)
        .ok_or_else(|| NotflixError::Unauthorized("Authentication required".to_string()))?;
    let user = state
        .store
        .lookup_session(&token)?
        .ok_or_else(|| NotflixError::Unauthorized("Authentication required".to_string()))?;
    Ok((UserScope::from_user(&user), Some(user)))
}

/// Require admin privileges when `auth_enabled` is true; bypasses in local mode.
pub(super) fn require_admin(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(UserScope, Option<UserRecord>)> {
    let (scope, user) = resolve_scope(state, headers)?;
    if !scope.is_admin() {
        return Err(NotflixError::Forbidden(
            "Admin privileges required".to_string(),
        ));
    }
    Ok((scope, user))
}

// ---------------------------------------------------------------------------
// Axum Authorization Extractors
// ---------------------------------------------------------------------------

/// Authenticated caller scope (bypasses to `UserScope::Local` when `!auth_enabled`).
pub(in crate::server) struct AuthScope(pub UserScope);

impl FromRequestParts<AppState> for AuthScope {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let (scope, _) = resolve_scope(state, &parts.headers)?;
        Ok(Self(scope))
    }
}

/// Admin caller extractor (bypasses to `None` user when `!auth_enabled`).
pub(in crate::server) struct AdminScope(pub Option<UserRecord>);

impl FromRequestParts<AppState> for AdminScope {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let (_scope, user) = require_admin(state, &parts.headers)?;
        Ok(Self(user))
    }
}

/// Server-only admin extractor (returns `404` when `!auth_enabled`, `401`/`403` otherwise).
pub(super) struct ServerAdmin;

impl FromRequestParts<AppState> for ServerAdmin {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        if !state.server_config.auth_enabled {
            return Err(NotflixError::NotFound(
                "Authentication is not enabled on this server".to_string(),
            ));
        }
        let (_scope, maybe_user) = require_admin(state, &parts.headers)?;
        if maybe_user.is_none() {
            return Err(NotflixError::Unauthorized(
                "Authentication required".to_string(),
            ));
        }
        Ok(Self)
    }
}

/// Server-only authenticated user extractor (returns `403` when `!auth_enabled`, `401` otherwise).
pub(super) struct ServerUser(pub UserRecord);

impl FromRequestParts<AppState> for ServerUser {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        require_auth_enabled(state, "Authentication is not enabled on this server")?;
        let (_scope, maybe_user) = resolve_scope(state, &parts.headers)?;
        let user = maybe_user
            .ok_or_else(|| NotflixError::Unauthorized("Authentication required".to_string()))?;
        Ok(Self(user))
    }
}
