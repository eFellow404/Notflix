//! Show episode navigation, selection, drag-and-drop reordering, and bulk watched handlers.

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{NotflixError, Result};
use crate::server::auth::AuthScope;
use crate::server::http::{deserialize_opt_lenient_string, json_no_store, opt_trimmed, parse_json};
use crate::server::AppState;
use crate::storage::{NotflixStore, UserScope};

#[derive(Deserialize, Default)]
struct EmptyReq {}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SelectEpisodeReq {
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    episode_id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReorderEpisodeReq {
    #[serde(deserialize_with = "deserialize_opt_lenient_string")]
    episode_id: Option<String>,
    target_index: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BulkWatchedReq {
    episode_ids: Option<Vec<Value>>,
    watched: Option<bool>,
    reset_position: Option<bool>,
}

fn handle_step(
    store: &NotflixStore,
    show_id: &str,
    forward: bool,
    scope: &UserScope,
) -> Result<Value> {
    let boundary_key = if forward { "at_end" } else { "at_start" };
    let res = if forward {
        store.advance_next_for(show_id, scope)?
    } else {
        store.step_prev_for(show_id, scope)?
    };

    let Some((node, ll)) = res else {
        let (_, ll) = store
            .get_show_for(show_id, scope)?
            .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
        return Ok(json!({
            "episode": Value::Null,
            boundary_key: true,
            "linked_list": ll.to_json(),
        }));
    };

    let at_boundary = if forward {
        ll.next_id_of(&node.id).is_none()
    } else {
        ll.prev_id_of(&node.id).is_none()
    };
    let ep_json = ll.node_to_json(&node.id, ll.index_of(&node.id));

    Ok(json!({
        "episode": ep_json,
        boundary_key: at_boundary,
        "linked_list": ll.to_json(),
    }))
}

pub(in crate::server) async fn handle_next_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let _: EmptyReq = parse_json(&body)?;
    let payload = state
        .with_store(move |store| handle_step(store, &show_id, true, &scope))
        .await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_prev_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let _: EmptyReq = parse_json(&body)?;
    let payload = state
        .with_store(move |store| handle_step(store, &show_id, false, &scope))
        .await?;
    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_select_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: SelectEpisodeReq = parse_json(&body)?;
    let episode_id = opt_trimmed(req.episode_id)
        .ok_or_else(|| NotflixError::BadRequest("episode_id is required".to_string()))?;

    let payload = state
        .with_store(move |store| {
            let node = store
                .select_episode_for(&show_id, &episode_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show or episode not found".to_string()))?;
            let (_, ll) = store
                .get_show_for(&show_id, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))?;
            let ep_json = ll.node_to_json(&node.id, ll.index_of(&node.id));
            Ok(json!({ "episode": ep_json, "linked_list": ll.to_json() }))
        })
        .await?;

    Ok(json_no_store(StatusCode::OK, payload))
}

pub(in crate::server) async fn handle_reorder_episode(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: ReorderEpisodeReq = parse_json(&body)?;
    let (Some(episode_id), Some(target_idx)) = (opt_trimmed(req.episode_id), req.target_index)
    else {
        return Err(NotflixError::BadRequest(
            "episode_id and integer target_index are required".to_string(),
        ));
    };

    let ll = state
        .with_store(move |store| {
            store
                .reorder_episode_for(&show_id, &episode_id, target_idx as isize, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show or episode not found".to_string()))
        })
        .await?;
    Ok(json_no_store(
        StatusCode::OK,
        json!({ "linked_list": ll.to_json() }),
    ))
}

pub(in crate::server) async fn handle_bulk_watched(
    State(state): State<AppState>,
    AuthScope(scope): AuthScope,
    AxumPath(show_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response> {
    let req: BulkWatchedReq = parse_json(&body)?;
    let raw_ids = req
        .episode_ids
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            NotflixError::BadRequest("episode_ids must be a non-empty list".to_string())
        })?;
    let episode_ids: Vec<String> = raw_ids
        .into_iter()
        .map(|v| match v {
            Value::String(s) => s,
            other => other.to_string(),
        })
        .collect();
    let watched = req.watched.unwrap_or(true);
    let reset_position = req.reset_position.unwrap_or(false);

    let ll = state
        .with_store(move |store| {
            store
                .set_episodes_watched_for(&show_id, &episode_ids, watched, reset_position, &scope)?
                .ok_or_else(|| NotflixError::NotFound("Show not found".to_string()))
        })
        .await?;
    Ok(json_no_store(
        StatusCode::OK,
        json!({ "linked_list": ll.to_json() }),
    ))
}
