//! Admin user management and server-settings endpoints.

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::server::http::{
    deserialize_double_option, effective_default_quota, json_no_store, parse_json,
};
use crate::server::AppState;
use crate::storage::UserRole;

use super::{require_non_empty, ServerAdmin};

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

pub(in crate::server) async fn handle_admin_list_users(
    _admin: ServerAdmin,
    State(state): State<AppState>,
) -> Result<Response> {
    let users = state.with_store(|s| s.list_users()).await?;
    Ok(json_no_store(StatusCode::OK, json!({ "users": users })))
}

pub(in crate::server) async fn handle_admin_create_user(
    _admin: ServerAdmin,
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Response> {
    if state.server_config.e2ee_enabled {
        return Err(NotflixError::Forbidden(
            "Zero-knowledge E2EE accounts must be created by the user's browser using an invite passcode.".to_string(),
        ));
    }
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

pub(in crate::server) async fn handle_admin_update_user(
    _admin: ServerAdmin,
    State(state): State<AppState>,
    AxumPath(target_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: AdminUpdateUserReq = parse_json(&body)?;
    if state.server_config.e2ee_enabled && req.password.is_some() {
        return Err(NotflixError::Forbidden(
            "Administrators cannot reset passwords for zero-knowledge E2EE accounts.".to_string(),
        ));
    }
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

pub(in crate::server) async fn handle_admin_delete_user(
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

pub(in crate::server) async fn handle_admin_get_settings(
    _admin: ServerAdmin,
    State(state): State<AppState>,
) -> Result<Response> {
    let payload = state.blocking(build_admin_settings_json).await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_admin_update_settings(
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
