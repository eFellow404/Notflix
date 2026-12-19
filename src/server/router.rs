//! Axum router assembly and HTTP access-logging middleware.

use std::time::Instant;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, patch, post, put};
use axum::Router;

use super::http::MAX_JSON_BODY_BYTES;
use super::upload_common::MAX_CHUNK_BODY_BYTES;
use super::{assets, auth, episodes, intros, shows, system, uploads, vault, AppState};

fn auth_and_system_routes() -> Router<AppState> {
    Router::new()
        .route("/api/health", get(system::handle_health))
        .route("/api/auth/status", get(auth::handle_auth_status))
        .route("/api/auth/kdf-params", get(auth::handle_auth_kdf_params))
        .route("/api/auth/setup", post(auth::handle_auth_setup))
        .route("/api/auth/register", post(auth::handle_auth_register))
        .route("/api/auth/login", post(auth::handle_auth_login))
        .route("/api/auth/logout", post(auth::handle_auth_logout))
        .route("/api/auth/password", post(auth::handle_auth_password))
        .route(
            "/api/admin/users",
            get(auth::handle_admin_list_users).post(auth::handle_admin_create_user),
        )
        .route(
            "/api/admin/users/{id}",
            patch(auth::handle_admin_update_user).delete(auth::handle_admin_delete_user),
        )
        .route(
            "/api/admin/settings",
            get(auth::handle_admin_get_settings).put(auth::handle_admin_update_settings),
        )
        .route("/api/update/status", get(system::handle_update_status))
        .route("/api/update/check", post(system::handle_update_check))
        .route("/api/update/apply", post(system::handle_update_apply))
}

fn vault_routes() -> Router<AppState> {
    // Per-route 10 MiB body limit is independent of the router-level 12 MiB JSON limit.
    let vault_chunk_route = Router::new()
        .route(
            "/api/vault/uploads/{id}/chunk",
            put(vault::handle_vault_upload_chunk),
        )
        .layer(DefaultBodyLimit::max(MAX_CHUNK_BODY_BYTES));

    Router::new()
        .route("/api/vault/users/keys", get(vault::handle_list_user_keys))
        .route(
            "/api/vault/uploads/init",
            post(vault::handle_vault_upload_init),
        )
        .route(
            "/api/vault/uploads/{id}/complete",
            post(vault::handle_vault_upload_complete),
        )
        .route(
            "/api/vault/uploads/{id}",
            delete(vault::handle_vault_upload_delete),
        )
        .route(
            "/api/vault/items",
            get(vault::handle_list_vault_items).post(vault::handle_create_vault_item),
        )
        .route(
            "/api/vault/items/missing-recipients",
            get(vault::handle_missing_recipients),
        )
        .route(
            "/api/vault/items/{id}",
            get(vault::handle_get_vault_item)
                .patch(vault::handle_update_vault_item)
                .delete(vault::handle_delete_vault_item),
        )
        .route(
            "/api/vault/items/{id}/keys",
            post(vault::handle_upsert_item_keys),
        )
        .route(
            "/api/vault/items/{id}/state",
            get(vault::handle_get_vault_state)
                .put(vault::handle_upsert_vault_state)
                .post(vault::handle_upsert_vault_state),
        )
        .route(
            "/api/vault/blobs/{blob_id}/stream",
            get(vault::handle_stream_vault_blob_get).head(vault::handle_stream_vault_blob_head),
        )
        .merge(vault_chunk_route)
}

fn plaintext_media_routes(uploads_enabled: bool) -> Router<AppState> {
    let router = Router::new()
        .route("/api/fs/browse", get(shows::handle_fs_browse))
        .route("/api/library/export", get(shows::handle_export_library))
        .route("/api/library/import", post(shows::handle_import_library))
        .route(
            "/api/shows",
            get(shows::handle_list_shows).post(shows::handle_create_show),
        )
        .route(
            "/api/shows/{id}",
            get(shows::handle_get_show)
                .patch(shows::handle_rename_show)
                .post(shows::handle_rename_show)
                .delete(shows::handle_delete_show),
        )
        .route("/api/shows/{id}/poster", get(shows::handle_show_poster))
        .route("/api/shows/{id}/rescan", post(shows::handle_rescan_show))
        .route("/api/shows/{id}/next", post(shows::handle_next_episode))
        .route("/api/shows/{id}/prev", post(shows::handle_prev_episode))
        .route("/api/shows/{id}/select", post(shows::handle_select_episode))
        .route(
            "/api/shows/{id}/reorder",
            post(shows::handle_reorder_episode),
        )
        .route(
            "/api/shows/{id}/detect-intros",
            post(intros::handle_detect_intros),
        )
        .route(
            "/api/shows/{id}/intro-status",
            get(intros::handle_intro_status),
        )
        .route("/api/shows/{id}/watched", post(shows::handle_bulk_watched))
        .route(
            "/api/episodes/{id}/progress",
            patch(episodes::handle_progress_update).post(episodes::handle_progress_update),
        )
        .route(
            "/api/episodes/{id}/intro",
            patch(episodes::handle_intro_update).post(episodes::handle_intro_update),
        )
        .route(
            "/api/episodes/{id}/tracks",
            get(episodes::handle_episode_tracks),
        )
        .route(
            "/api/episodes/{id}/subtitles/{index}",
            get(episodes::handle_episode_subtitle),
        )
        .route(
            "/api/episodes/{id}/thumbnail",
            get(episodes::handle_episode_thumbnail),
        )
        .route(
            "/api/episodes/{id}/preview",
            get(episodes::handle_episode_preview),
        )
        .route(
            "/api/episodes/{id}/storyboard",
            get(episodes::handle_episode_storyboard),
        )
        .route(
            "/api/episodes/{id}/storyboard/image",
            get(episodes::handle_episode_storyboard_image),
        )
        .route(
            "/api/episodes/{id}/stream",
            get(episodes::handle_stream_get).head(episodes::handle_stream_head),
        )
        .route(
            "/api/episodes/{id}/download",
            get(episodes::handle_download_get).head(episodes::handle_download_head),
        );

    if !uploads_enabled {
        return router;
    }

    // Per-route 10 MiB body limit is independent of the router-level 12 MiB JSON limit.
    let chunk_route = Router::new()
        .route("/api/uploads/{id}/chunk", put(uploads::handle_upload_chunk))
        .layer(DefaultBodyLimit::max(MAX_CHUNK_BODY_BYTES));

    router
        .route("/api/uploads/init", post(uploads::handle_upload_init))
        .route(
            "/api/uploads/finalize",
            post(uploads::handle_upload_finalize),
        )
        .route(
            "/api/uploads/{id}/complete",
            post(uploads::handle_upload_complete),
        )
        .route("/api/uploads/{id}", delete(uploads::handle_upload_cancel))
        .merge(chunk_route)
}

fn static_asset_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/",
            get(assets::handle_index_get).head(assets::handle_index_head),
        )
        .route(
            "/sw.js",
            get(assets::handle_sw_get).head(assets::handle_sw_head),
        )
        .route(
            "/manifest.json",
            get(assets::handle_manifest_get).head(assets::handle_manifest_head),
        )
        .route(
            "/static/{*path}",
            get(assets::handle_static_get).head(assets::handle_static_head),
        )
        .fallback(assets::handle_fallback)
}

/// Build the complete Axum router for Notflix.
pub fn build_router(state: AppState) -> Router {
    let e2ee_enabled = state.server_config.e2ee_enabled;
    let uploads_enabled =
        state.server_config.auth_enabled && state.server_config.media_root.is_some();

    let mut router = auth_and_system_routes();

    // Plaintext media routes are completely unmounted (404) when `e2ee_enabled` is true.
    if e2ee_enabled {
        if uploads_enabled {
            router = router.merge(vault_routes());
        }
    } else {
        router = router.merge(plaintext_media_routes(uploads_enabled));
    }

    router
        .merge(static_asset_routes())
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            access_log_middleware,
        ))
        .with_state(state)
}

async fn access_log_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if state.quiet {
        return next.run(req).await;
    }
    let method = req.method().clone();
    let uri = req.uri().clone();
    let start = Instant::now();
    let response = next.run(req).await;
    tracing::info!(
        "{method} {uri} -> {} ({}ms)",
        response.status().as_u16(),
        start.elapsed().as_millis()
    );
    response
}
