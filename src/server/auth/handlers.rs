//! Public and authenticated user auth endpoints (status, setup, register, login, logout, password).

use std::net::SocketAddr;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::server::http::{decode_b64url, effective_default_quota, json_no_store, parse_json};
use crate::server::AppState;
use crate::storage::{NotflixStore, UserRole};

use super::{
    check_rate_limit, extract_session_token, require_auth_enabled, require_non_empty,
    respond_with_session_cookie, LoginRateLimiter, ServerUser,
};

#[derive(Deserialize, Default)]
pub(in crate::server) struct KdfParamsQuery {
    username: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthSetupReq {
    username: Option<String>,
    password: Option<String>,
    signup_passcode: Option<String>,
    auth_secret: Option<String>,
    kdf_salt: Option<String>,
    kdf_params: Option<String>,
    pq_public_key: Option<String>,
    encrypted_private_key: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthRegisterReq {
    username: Option<String>,
    password: Option<String>,
    passcode: Option<String>,
    auth_secret: Option<String>,
    kdf_salt: Option<String>,
    kdf_params: Option<String>,
    pq_public_key: Option<String>,
    encrypted_private_key: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthLoginReq {
    username: Option<String>,
    password: Option<String>,
    auth_secret: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AuthPasswordReq {
    current_password: Option<String>,
    new_password: Option<String>,
    current_auth_secret: Option<String>,
    new_auth_secret: Option<String>,
    new_kdf_salt: Option<String>,
    new_kdf_params: Option<String>,
    new_encrypted_private_key: Option<String>,
}

struct ParsedE2eeBundle {
    auth_secret: String,
    kdf_salt: String,
    kdf_params: String,
    pq_public_key: Vec<u8>,
    encrypted_private_key: Vec<u8>,
}

fn reject_plaintext_password(present: bool) -> Result<()> {
    if present {
        return Err(NotflixError::BadRequest(
            "Plaintext password is not accepted when E2EE is enabled".to_string(),
        ));
    }
    Ok(())
}

fn parse_e2ee_bundle(
    auth_secret: Option<String>,
    kdf_salt: Option<String>,
    kdf_params: Option<String>,
    pq_public_key: Option<String>,
    encrypted_private_key: Option<String>,
) -> Result<ParsedE2eeBundle> {
    let auth_secret = require_non_empty(auth_secret, "auth_secret")?;
    let kdf_salt = require_non_empty(kdf_salt, "kdf_salt")?;
    let kdf_params = require_non_empty(kdf_params, "kdf_params")?;
    let pk_b64 = require_non_empty(pq_public_key, "pq_public_key")?;
    let sk_b64 = require_non_empty(encrypted_private_key, "encrypted_private_key")?;
    Ok(ParsedE2eeBundle {
        auth_secret,
        kdf_salt,
        kdf_params,
        pq_public_key: decode_b64url(&pk_b64, "pq_public_key")?,
        encrypted_private_key: decode_b64url(&sk_b64, "encrypted_private_key")?,
    })
}

fn verify_registration_gate(
    store: &NotflixStore,
    passcode: &str,
    rate_limiter: &LoginRateLimiter,
    ip: &str,
    cfg_default_quota: Option<u64>,
) -> Result<Option<i64>> {
    if !store.is_signup_enabled()? {
        return Err(NotflixError::Forbidden(
            "Registration is disabled".to_string(),
        ));
    }
    if !store.verify_signup_passcode(passcode)? {
        rate_limiter.record_failure(ip);
        return Err(NotflixError::Forbidden(
            "Invalid server invite passcode".to_string(),
        ));
    }
    Ok(effective_default_quota(store, cfg_default_quota)?.map(|q| q.min(i64::MAX as u64) as i64))
}

pub(in crate::server) async fn handle_auth_kdf_params(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Query(query): Query<KdfParamsQuery>,
) -> Result<Response> {
    if !state.server_config.auth_enabled || !state.server_config.e2ee_enabled {
        return Err(NotflixError::NotFound(
            "E2EE authentication is not enabled on this server".to_string(),
        ));
    }
    let _ip = check_rate_limit(&state, &headers, connect_info.as_ref())?;
    let username = query.username.unwrap_or_default();
    let (kdf_salt, kdf_params) = state
        .with_store(move |store| store.get_user_kdf_params_or_dummy(&username))
        .await?;
    Ok(json_no_store(
        StatusCode::OK,
        json!({
            "kdf_salt": kdf_salt,
            "kdf_params": kdf_params,
        }),
    ))
}

pub(in crate::server) async fn handle_auth_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response> {
    if !state.server_config.auth_enabled {
        return Ok(json_no_store(
            StatusCode::OK,
            json!({
                "auth_enabled": false,
                "e2ee_enabled": false,
                "needs_setup": false,
                "signup_enabled": false,
                "user": Value::Null,
            }),
        ));
    }

    let e2ee_enabled = state.server_config.e2ee_enabled;
    let token = extract_session_token(&headers);
    let payload = state
        .with_store(move |store| {
            let user_count = store.user_count()?;
            let signup_enabled = store.is_signup_enabled()?;
            let user = match token.as_deref() {
                Some(tok) => store.lookup_session(tok)?,
                None => None,
            };
            let crypto_bundle = if e2ee_enabled {
                match user.as_ref() {
                    Some(u) => store.get_user_crypto_bundle(&u.id)?,
                    None => None,
                }
            } else {
                None
            };
            let mut body = json!({
                "auth_enabled": true,
                "e2ee_enabled": e2ee_enabled,
                "needs_setup": user_count == 0,
                "signup_enabled": signup_enabled,
                "user": user,
            });
            if e2ee_enabled {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert(
                        "crypto_bundle".to_string(),
                        match crypto_bundle {
                            Some(b) => serde_json::to_value(b).unwrap_or(Value::Null),
                            None => Value::Null,
                        },
                    );
                }
            }
            Ok(body)
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_auth_setup(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    require_auth_enabled(&state, "Authentication is not enabled on this server")?;
    let req: AuthSetupReq = parse_json(&body)?;
    let username = require_non_empty(req.username, "username")?;
    let signup_passcode = req.signup_passcode.filter(|s| !s.trim().is_empty());
    let trust_proxy = state.server_config.trust_proxy;

    if state.server_config.e2ee_enabled {
        reject_plaintext_password(req.password.is_some())?;
        let bundle = parse_e2ee_bundle(
            req.auth_secret,
            req.kdf_salt,
            req.kdf_params,
            req.pq_public_key,
            req.encrypted_private_key,
        )?;
        let (user, crypto_bundle, signup_enabled, token) = state
            .with_store(move |store| {
                if store.user_count()? > 0 {
                    return Err(NotflixError::Forbidden(
                        "Server is already set up".to_string(),
                    ));
                }
                let user = store.create_e2ee_user(
                    &username,
                    &bundle.auth_secret,
                    &bundle.kdf_salt,
                    &bundle.kdf_params,
                    &bundle.pq_public_key,
                    &bundle.encrypted_private_key,
                    UserRole::Admin,
                    None,
                )?;
                match signup_passcode {
                    Some(ref code) => store.set_signup_passcode(code)?,
                    None => store.burn_signup_passcode()?,
                }
                let signup_enabled = store.is_signup_enabled()?;
                let crypto_bundle = store.get_user_crypto_bundle(&user.id)?;
                let token = store.create_session(&user.id)?;
                Ok((user, crypto_bundle, signup_enabled, token))
            })
            .await?;

        return Ok(respond_with_session_cookie(
            StatusCode::CREATED,
            json!({
                "user": user,
                "crypto_bundle": crypto_bundle,
                "signup_enabled": signup_enabled,
            }),
            Some(&token),
            &headers,
            trust_proxy,
        ));
    }

    let password = require_non_empty(req.password, "password")?;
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

    Ok(respond_with_session_cookie(
        StatusCode::CREATED,
        json!({ "user": user, "signup_enabled": signup_enabled }),
        Some(&token),
        &headers,
        trust_proxy,
    ))
}

pub(in crate::server) async fn handle_auth_register(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    require_auth_enabled(&state, "Registration is disabled")?;
    let ip = check_rate_limit(&state, &headers, connect_info.as_ref())?;

    let req: AuthRegisterReq = parse_json(&body)?;
    let username = require_non_empty(req.username, "username")?;
    let passcode = req.passcode.unwrap_or_default();
    let cfg_default_quota = state.server_config.default_quota_bytes;
    let rate_limiter = state.rate_limiter.clone();
    let trust_proxy = state.server_config.trust_proxy;

    if state.server_config.e2ee_enabled {
        reject_plaintext_password(req.password.is_some())?;
        let bundle = parse_e2ee_bundle(
            req.auth_secret,
            req.kdf_salt,
            req.kdf_params,
            req.pq_public_key,
            req.encrypted_private_key,
        )?;
        let (user, crypto_bundle, token) = state
            .with_store(move |store| {
                let quota = verify_registration_gate(
                    store,
                    &passcode,
                    &rate_limiter,
                    &ip,
                    cfg_default_quota,
                )?;
                let user = store.create_e2ee_user(
                    &username,
                    &bundle.auth_secret,
                    &bundle.kdf_salt,
                    &bundle.kdf_params,
                    &bundle.pq_public_key,
                    &bundle.encrypted_private_key,
                    UserRole::User,
                    quota,
                )?;
                let crypto_bundle = store.get_user_crypto_bundle(&user.id)?;
                let token = store.create_session(&user.id)?;
                rate_limiter.clear(&ip);
                Ok((user, crypto_bundle, token))
            })
            .await?;

        return Ok(respond_with_session_cookie(
            StatusCode::CREATED,
            json!({ "user": user, "crypto_bundle": crypto_bundle }),
            Some(&token),
            &headers,
            trust_proxy,
        ));
    }

    let password = require_non_empty(req.password, "password")?;
    let (user, token) = state
        .with_store(move |store| {
            let quota =
                verify_registration_gate(store, &passcode, &rate_limiter, &ip, cfg_default_quota)?;
            let user = store.create_user(&username, &password, UserRole::User, quota)?;
            let token = store.create_session(&user.id)?;
            rate_limiter.clear(&ip);
            Ok((user, token))
        })
        .await?;

    Ok(respond_with_session_cookie(
        StatusCode::CREATED,
        json!({ "user": user }),
        Some(&token),
        &headers,
        trust_proxy,
    ))
}

pub(in crate::server) async fn handle_auth_login(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    require_auth_enabled(&state, "Authentication is not enabled on this server")?;
    let ip = check_rate_limit(&state, &headers, connect_info.as_ref())?;

    let req: AuthLoginReq = parse_json(&body)?;
    let username = req.username.unwrap_or_default();
    let rate_limiter = state.rate_limiter.clone();
    let trust_proxy = state.server_config.trust_proxy;

    if state.server_config.e2ee_enabled {
        reject_plaintext_password(req.password.is_some())?;
        let auth_secret = req.auth_secret.unwrap_or_default();
        let (user, crypto_bundle, token) = state
            .with_store(move |store| {
                let Some((user, bundle)) =
                    store.verify_e2ee_credentials(&username, &auth_secret)?
                else {
                    rate_limiter.record_failure(&ip);
                    return Err(NotflixError::Unauthorized(
                        "Invalid username or password".to_string(),
                    ));
                };
                let token = store.create_session(&user.id)?;
                rate_limiter.clear(&ip);
                Ok((user, bundle, token))
            })
            .await?;

        return Ok(respond_with_session_cookie(
            StatusCode::OK,
            json!({ "user": user, "crypto_bundle": crypto_bundle }),
            Some(&token),
            &headers,
            trust_proxy,
        ));
    }

    let password = req.password.unwrap_or_default();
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

    Ok(respond_with_session_cookie(
        StatusCode::OK,
        json!({ "user": user }),
        Some(&token),
        &headers,
        trust_proxy,
    ))
}

pub(in crate::server) async fn handle_auth_logout(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response> {
    if let Some(token) = extract_session_token(&headers) {
        state.with_store(move |s| s.delete_session(&token)).await?;
    }

    Ok(respond_with_session_cookie(
        StatusCode::OK,
        json!({ "ok": true }),
        None,
        &headers,
        state.server_config.trust_proxy,
    ))
}

pub(in crate::server) async fn handle_auth_password(
    State(state): State<AppState>,
    ServerUser(user): ServerUser,
    body: Bytes,
) -> Result<Response> {
    let req: AuthPasswordReq = parse_json(&body)?;
    if state.server_config.e2ee_enabled {
        reject_plaintext_password(req.current_password.is_some() || req.new_password.is_some())?;
        let current_auth_secret =
            require_non_empty(req.current_auth_secret, "current_auth_secret")?;
        let new_auth_secret = require_non_empty(req.new_auth_secret, "new_auth_secret")?;
        let new_kdf_salt = require_non_empty(req.new_kdf_salt, "new_kdf_salt")?;
        let new_kdf_params = require_non_empty(req.new_kdf_params, "new_kdf_params")?;
        let new_sk_b64 =
            require_non_empty(req.new_encrypted_private_key, "new_encrypted_private_key")?;
        let new_encrypted_private_key = decode_b64url(&new_sk_b64, "new_encrypted_private_key")?;

        let user_id = user.id;
        let bundle = state
            .with_store(move |s| {
                let changed = s.change_e2ee_user_password(
                    &user_id,
                    &current_auth_secret,
                    &new_auth_secret,
                    &new_kdf_salt,
                    &new_kdf_params,
                    &new_encrypted_private_key,
                )?;
                if !changed {
                    return Ok(None);
                }
                s.get_user_crypto_bundle(&user_id)
            })
            .await?;

        let Some(crypto_bundle) = bundle else {
            return Err(NotflixError::Unauthorized(
                "Current password is incorrect".to_string(),
            ));
        };
        return Ok(json_no_store(
            StatusCode::OK,
            json!({ "ok": true, "crypto_bundle": crypto_bundle }),
        ));
    }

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
