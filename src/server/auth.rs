//! Multi-user authentication, session cookies, IP rate limiting, and admin management endpoints.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, FromRequestParts, Path as AxumPath, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::storage::{UserRecord, UserRole, UserScope};

use super::{
    deserialize_double_option, effective_default_quota, json_no_store, lock_unpoisoned, parse_json,
    AppState,
};

/// Name of the HTTP-only session cookie used by `notflix-server`.
pub const SESSION_COOKIE_NAME: &str = "notflix_session";

const SESSION_COOKIE_MAX_AGE_SECS: i64 = 2_592_000; // 30 days
const RATE_LIMIT_MAX_ATTEMPTS: usize = 8;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(5 * 60);
const RATE_LIMIT_MAX_TRACKED_IPS: usize = 4096;

/// In-memory sliding-window rate limiter for login and invite-code registration failures.
pub(super) struct LoginRateLimiter {
    attempts: StdMutex<HashMap<String, VecDeque<Instant>>>,
}

impl LoginRateLimiter {
    pub(super) fn new() -> Self {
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

fn check_rate_limit(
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

fn require_auth_enabled(state: &AppState, msg: &str) -> Result<()> {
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

/// Resolve the caller's authorization scope.
///
/// In local mode (`!auth_enabled`), immediately returns `UserScope::Local` without inspecting headers.
/// In server mode (`auth_enabled`), requires a valid non-expired session cookie or bearer token.
pub(super) fn resolve_scope(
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
pub(super) struct AuthScope(pub UserScope);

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

/// Admin caller scope (bypasses to `UserScope::Local` when `!auth_enabled`).
#[allow(dead_code)]
pub(super) struct AdminScope(pub UserScope, pub Option<UserRecord>);

impl FromRequestParts<AppState> for AdminScope {
    type Rejection = NotflixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let (scope, user) = require_admin(state, &parts.headers)?;
        Ok(Self(scope, user))
    }
}

/// Server-only admin extractor (returns `404` when `!auth_enabled`, `401`/`403` otherwise).
#[allow(dead_code)]
pub(super) struct ServerAdmin(pub UserScope, pub UserRecord);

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
        let (scope, maybe_user) = require_admin(state, &parts.headers)?;
        let user = maybe_user
            .ok_or_else(|| NotflixError::Unauthorized("Authentication required".to_string()))?;
        Ok(Self(scope, user))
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

// ---------------------------------------------------------------------------
// Request DTOs & Validation Helpers
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthSetupReq {
    username: Option<String>,
    password: Option<String>,
    signup_passcode: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthRegisterReq {
    username: Option<String>,
    password: Option<String>,
    passcode: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthLoginReq {
    username: Option<String>,
    password: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthPasswordReq {
    current_password: Option<String>,
    new_password: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AdminCreateUserReq {
    username: Option<String>,
    password: Option<String>,
    role: Option<String>,
    quota_bytes: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AdminUpdateUserReq {
    password: Option<String>,
    role: Option<String>,
    #[serde(deserialize_with = "deserialize_double_option")]
    quota_bytes: Option<Option<Value>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AdminUpdateSettingsReq {
    signup_passcode: Option<String>,
    signup_enabled: Option<bool>,
    #[serde(deserialize_with = "deserialize_double_option")]
    default_quota_bytes: Option<Option<Value>>,
}

fn require_non_empty(val: Option<String>, key: &str) -> Result<String> {
    val.filter(|s| !s.is_empty())
        .ok_or_else(|| NotflixError::BadRequest(format!("{key} is required")))
}

/// Parse an optional quota value where `null` or `0` means unlimited (`None`),
/// positive integers mean `Some(bytes)`, and negatives/non-integers return `400`.
fn parse_quota_value(val: Option<Value>, field: &str) -> Result<Option<u64>> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            if let Some(v) = n.as_u64() {
                Ok((v > 0).then_some(v))
            } else if n.as_i64().is_some_and(|v| v < 0) {
                Err(NotflixError::BadRequest(format!(
                    "{field} cannot be negative"
                )))
            } else {
                Err(NotflixError::BadRequest(format!(
                    "{field} must be a non-negative integer"
                )))
            }
        }
        Some(_) => Err(NotflixError::BadRequest(format!(
            "{field} must be a non-negative integer or null"
        ))),
    }
}

fn parse_quota_i64(val: Option<Value>, field: &str) -> Result<Option<i64>> {
    parse_quota_value(val, field)?
        .map(|v| {
            i64::try_from(v).map_err(|_| {
                NotflixError::BadRequest(format!("{field} must be a non-negative integer"))
            })
        })
        .transpose()
}

fn build_admin_settings_json(state: &AppState) -> Result<Value> {
    let signup_enabled = state.store.is_signup_enabled()?;
    let has_signup_passcode = state.store.has_signup_passcode()?;
    let default_quota_bytes =
        effective_default_quota(&state.store, state.server_config.default_quota_bytes)?;
    let available_disk_bytes = state
        .server_config
        .media_root
        .as_deref()
        .and_then(|p| fs4::available_space(p).ok());

    Ok(json!({
        "signup_enabled": signup_enabled,
        "has_signup_passcode": has_signup_passcode,
        "default_quota_bytes": default_quota_bytes,
        "min_free_bytes": state.server_config.min_free_bytes,
        "available_disk_bytes": available_disk_bytes,
    }))
}

// ---------------------------------------------------------------------------
// Public Auth Endpoints
// ---------------------------------------------------------------------------

pub(super) async fn handle_auth_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response> {
    if !state.server_config.auth_enabled {
        return Ok(json_no_store(
            StatusCode::OK,
            json!({
                "auth_enabled": false,
                "needs_setup": false,
                "signup_enabled": false,
                "user": Value::Null,
            }),
        ));
    }

    let token = extract_session_token(&headers);
    let payload = state
        .with_store(move |store| {
            let user_count = store.user_count()?;
            let signup_enabled = store.is_signup_enabled()?;
            let user = match token.as_deref() {
                Some(tok) => store.lookup_session(tok)?,
                None => None,
            };
            Ok(json!({
                "auth_enabled": true,
                "needs_setup": user_count == 0,
                "signup_enabled": signup_enabled,
                "user": user,
            }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_auth_setup(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    require_auth_enabled(&state, "Authentication is not enabled on this server")?;
    let req: AuthSetupReq = parse_json(&body)?;
    let username = require_non_empty(req.username, "username")?;
    let password = require_non_empty(req.password, "password")?;
    let signup_passcode = req.signup_passcode.filter(|s| !s.trim().is_empty());

    let (user, signup_enabled, token) = state
        .with_store(move |store| {
            if store.user_count()? > 0 {
                return Err(NotflixError::Forbidden(
                    "Server is already set up".to_string(),
                ));
            }
            let user = store.create_user(&username, &password, UserRole::Admin, None)?;
            if let Some(ref code) = signup_passcode {
                store.set_signup_passcode(code)?;
            }
            let signup_enabled = store.is_signup_enabled()?;
            let token = store.create_session(&user.id)?;
            Ok((user, signup_enabled, token))
        })
        .await?;

    let mut resp = json_no_store(
        StatusCode::CREATED,
        json!({ "user": user, "signup_enabled": signup_enabled }),
    );
    attach_session_cookie(
        &mut resp,
        Some(&token),
        &headers,
        state.server_config.trust_proxy,
    );
    Ok(resp)
}

pub(super) async fn handle_auth_register(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    require_auth_enabled(&state, "Registration is disabled")?;
    let ip = check_rate_limit(&state, &headers, connect_info.as_ref())?;

    let req: AuthRegisterReq = parse_json(&body)?;
    let username = require_non_empty(req.username, "username")?;
    let password = require_non_empty(req.password, "password")?;
    let passcode = req.passcode.unwrap_or_default();

    let cfg_default_quota = state.server_config.default_quota_bytes;
    let rate_limiter = state.rate_limiter.clone();
    let (user, token) = state
        .with_store(move |store| {
            if !store.is_signup_enabled()? {
                return Err(NotflixError::Forbidden(
                    "Registration is disabled".to_string(),
                ));
            }
            if !store.verify_signup_passcode(&passcode)? {
                rate_limiter.record_failure(&ip);
                return Err(NotflixError::Forbidden(
                    "Invalid server invite passcode".to_string(),
                ));
            }

            let quota = effective_default_quota(store, cfg_default_quota)?
                .map(|q| q.min(i64::MAX as u64) as i64);
            let user = store.create_user(&username, &password, UserRole::User, quota)?;
            let token = store.create_session(&user.id)?;
            rate_limiter.clear(&ip);
            Ok((user, token))
        })
        .await?;

    let mut resp = json_no_store(StatusCode::CREATED, json!({ "user": user }));
    attach_session_cookie(
        &mut resp,
        Some(&token),
        &headers,
        state.server_config.trust_proxy,
    );
    Ok(resp)
}

pub(super) async fn handle_auth_login(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    require_auth_enabled(&state, "Authentication is not enabled on this server")?;
    let ip = check_rate_limit(&state, &headers, connect_info.as_ref())?;

    let req: AuthLoginReq = parse_json(&body)?;
    let username = req.username.unwrap_or_default();
    let password = req.password.unwrap_or_default();

    let rate_limiter = state.rate_limiter.clone();
    let (user, token) = state
        .with_store(move |store| {
            let Some(user) = store.authenticate_user(&username, &password)? else {
                rate_limiter.record_failure(&ip);
                return Err(NotflixError::Unauthorized(
                    "Invalid username or password".to_string(),
                ));
            };
            let token = store.create_session(&user.id)?;
            rate_limiter.clear(&ip);
            Ok((user, token))
        })
        .await?;

    let mut resp = json_no_store(StatusCode::OK, json!({ "user": user }));
    attach_session_cookie(
        &mut resp,
        Some(&token),
        &headers,
        state.server_config.trust_proxy,
    );
    Ok(resp)
}

pub(super) async fn handle_auth_logout(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response> {
    if let Some(token) = extract_session_token(&headers) {
        state.with_store(move |s| s.delete_session(&token)).await?;
    }

    let mut resp = json_no_store(StatusCode::OK, json!({ "ok": true }));
    attach_session_cookie(&mut resp, None, &headers, state.server_config.trust_proxy);
    Ok(resp)
}

pub(super) async fn handle_auth_password(
    State(state): State<AppState>,
    ServerUser(user): ServerUser,
    body: Bytes,
) -> Result<Response> {
    let req: AuthPasswordReq = parse_json(&body)?;
    let current_password = require_non_empty(req.current_password, "current_password")?;
    let new_password = require_non_empty(req.new_password, "new_password")?;

    let user_id = user.id;
    let changed = state
        .with_store(move |s| s.change_user_password(&user_id, &current_password, &new_password))
        .await?;

    if !changed {
        return Err(NotflixError::Unauthorized(
            "Current password is incorrect".to_string(),
        ));
    }
    Ok(json_no_store(StatusCode::OK, json!({ "ok": true })))
}

// ---------------------------------------------------------------------------
// Admin Endpoints
// ---------------------------------------------------------------------------

pub(super) async fn handle_admin_list_users(
    _admin: ServerAdmin,
    State(state): State<AppState>,
) -> Result<Response> {
    let users = state.with_store(|s| s.list_users()).await?;
    Ok(json_no_store(StatusCode::OK, json!({ "users": users })))
}

pub(super) async fn handle_admin_create_user(
    _admin: ServerAdmin,
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Response> {
    let req: AdminCreateUserReq = parse_json(&body)?;
    let username = require_non_empty(req.username, "username")?;
    let password = require_non_empty(req.password, "password")?;
    let role = match req.role.as_deref() {
        None => UserRole::User,
        Some(r) => UserRole::parse(r)?,
    };
    let quota_bytes = parse_quota_i64(req.quota_bytes, "quota_bytes")?;

    let user = state
        .with_store(move |s| s.create_user(&username, &password, role, quota_bytes))
        .await?;
    Ok(json_no_store(StatusCode::CREATED, json!({ "user": user })))
}

pub(super) async fn handle_admin_update_user(
    _admin: ServerAdmin,
    State(state): State<AppState>,
    AxumPath(target_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: AdminUpdateUserReq = parse_json(&body)?;
    let role = req.role.as_deref().map(UserRole::parse).transpose()?;
    let quota_bytes = req
        .quota_bytes
        .map(|v| parse_quota_i64(v, "quota_bytes"))
        .transpose()?;

    let updated = state
        .with_store(move |s| {
            s.update_user_admin(&target_id, req.password.as_deref(), role, quota_bytes)
        })
        .await?
        .ok_or_else(|| NotflixError::NotFound("User not found".to_string()))?;

    Ok(json_no_store(StatusCode::OK, json!({ "user": updated })))
}

pub(super) async fn handle_admin_delete_user(
    _admin: ServerAdmin,
    State(state): State<AppState>,
    AxumPath(target_id): AxumPath<String>,
) -> Result<Response> {
    let deleted = state.with_store(move |s| s.delete_user(&target_id)).await?;
    if !deleted {
        return Err(NotflixError::NotFound("User not found".to_string()));
    }
    Ok(json_no_store(StatusCode::OK, json!({ "deleted": true })))
}

pub(super) async fn handle_admin_get_settings(
    _admin: ServerAdmin,
    State(state): State<AppState>,
) -> Result<Response> {
    let payload = state.blocking(build_admin_settings_json).await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(super) async fn handle_admin_update_settings(
    _admin: ServerAdmin,
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Response> {
    let req: AdminUpdateSettingsReq = parse_json(&body)?;
    let signup_passcode = match req.signup_passcode {
        None => None,
        Some(s) if !s.trim().is_empty() => Some(s),
        Some(_) => {
            return Err(NotflixError::BadRequest(
                "signup_passcode cannot be empty".to_string(),
            ));
        }
    };
    let default_quota = req
        .default_quota_bytes
        .map(|v| parse_quota_value(v, "default_quota_bytes"))
        .transpose()?;

    let payload = state
        .blocking(move |st| {
            if let Some(ref code) = signup_passcode {
                st.store.set_signup_passcode(code)?;
            }
            if let Some(enabled) = req.signup_enabled {
                st.store.set_signup_enabled(enabled)?;
            }
            if let Some(quota) = default_quota {
                st.store.set_default_quota_bytes(quota)?;
            }
            build_admin_settings_json(st)
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}
