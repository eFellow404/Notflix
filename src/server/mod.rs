//! Async Axum HTTP server, REST API, byte-range streaming, and embedded static frontend host.

mod assets;
mod auth;
mod episodes;
mod intros;
mod shows;
mod system;
mod uploads;
mod worker;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use crate::error::{NotflixError, Result};
use crate::ffmpeg_bin::FfmpegManager;
use crate::linked_list::EpisodeNode;
use crate::storage::{NotflixStore, UserScope};
use crate::updater::{default_repo_dir, UpdateResult};
use crate::util::{canonicalize_clean, resolve_path};

pub use auth::SESSION_COOKIE_NAME;
pub use uploads::{cleanup_stale_uploads, CHUNK_SIZE_BYTES};

/// Maximum allowed JSON request payload (12 MiB).
pub const MAX_JSON_BODY_BYTES: usize = 12 * 1024 * 1024;

/// Default minimum free disk space reserved on the server media root (2 GiB).
pub const DEFAULT_MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Configuration distinguishing local single-user `notflix` from multi-user `notflix-server`.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub auth_enabled: bool,
    pub media_root: Option<PathBuf>,
    pub min_free_bytes: u64,
    pub default_quota_bytes: Option<u64>,
    pub trust_proxy: bool,
}

impl ServerConfig {
    /// Default configuration for the local single-user `notflix` desktop binary.
    pub fn local() -> Self {
        Self {
            auth_enabled: false,
            media_root: None,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            default_quota_bytes: None,
            trust_proxy: false,
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self::local()
    }
}

/// Shared server state passed to all Axum handlers.
#[derive(Clone)]
pub struct AppState {
    pub store: NotflixStore,
    pub static_dir: Option<PathBuf>,
    pub repo_dir: Arc<StdMutex<PathBuf>>,
    pub allow_release_fallback: Arc<StdMutex<bool>>,
    pub update_lock: Arc<AsyncMutex<()>>,
    pub last_update_result: Arc<StdMutex<Option<UpdateResult>>>,
    pub quiet: bool,
    pub server_config: ServerConfig,
    pub(super) ffmpeg_manager: Arc<FfmpegManager>,
    pub(super) intro_jobs: Arc<intros::IntroJobManager>,
    pub(super) preview_semaphore: Arc<Semaphore>,
    pub(super) thumbnail_semaphore: Arc<Semaphore>,
    pub(super) preview_cache: Arc<episodes::PreviewFrameCache>,
    pub(super) storyboard_jobs: Arc<episodes::StoryboardManager>,
    pub(super) bg_notify: Arc<tokio::sync::Notify>,
    rate_limiter: Arc<auth::LoginRateLimiter>,
    upload_batches: Arc<uploads::UploadBatchCache>,
}

impl AppState {
    pub fn new(
        store: NotflixStore,
        static_dir: Option<PathBuf>,
        repo_dir: Option<PathBuf>,
        initial_update_result: Option<UpdateResult>,
        quiet: bool,
    ) -> Self {
        let allow_release_fallback = repo_dir.is_none();
        let candidate_repo = repo_dir.unwrap_or_else(default_repo_dir);
        let resolved_repo =
            canonicalize_clean(&candidate_repo).unwrap_or_else(|_| default_repo_dir());
        let resolved_static = static_dir.map(|p| canonicalize_clean(&p).unwrap_or(p));
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .max(1);
        Self {
            store,
            static_dir: resolved_static,
            repo_dir: Arc::new(StdMutex::new(resolved_repo)),
            allow_release_fallback: Arc::new(StdMutex::new(allow_release_fallback)),
            update_lock: Arc::new(AsyncMutex::new(())),
            last_update_result: Arc::new(StdMutex::new(initial_update_result)),
            quiet,
            server_config: ServerConfig::local(),
            ffmpeg_manager: Arc::new(FfmpegManager::new_disabled()),
            intro_jobs: Arc::new(intros::IntroJobManager::new()),
            preview_semaphore: Arc::new(Semaphore::new(cores)),
            thumbnail_semaphore: Arc::new(Semaphore::new(cores)),
            preview_cache: Arc::new(episodes::PreviewFrameCache::new()),
            storyboard_jobs: Arc::new(episodes::StoryboardManager::new()),
            bg_notify: Arc::new(tokio::sync::Notify::new()),
            rate_limiter: Arc::new(auth::LoginRateLimiter::new()),
            upload_batches: Arc::new(uploads::UploadBatchCache::new()),
        }
    }

    pub fn with_ffmpeg_manager(mut self, manager: Arc<FfmpegManager>) -> Self {
        self.ffmpeg_manager = manager;
        self
    }

    pub fn with_server_config(mut self, mut cfg: ServerConfig) -> Self {
        cfg.media_root = cfg.media_root.map(|p| resolve_canonical(&p));
        self.server_config = cfg;
        self
    }

    pub fn current_repo_dir(&self) -> PathBuf {
        lock_unpoisoned(&self.repo_dir).clone()
    }

    pub fn allow_release_fallback(&self) -> bool {
        *lock_unpoisoned(&self.allow_release_fallback)
    }

    pub fn set_repo_dir(&self, dir: PathBuf) {
        *lock_unpoisoned(&self.repo_dir) = dir;
        *lock_unpoisoned(&self.allow_release_fallback) = false;
    }

    /// Spawn the idle background library processor that pre-scans unscanned shows,
    /// thumbnails, and storyboards even when zero clients are connected.
    pub fn start_background_processor(&self) -> tokio::task::JoinHandle<()> {
        worker::spawn_background_processor(self.clone())
    }

    pub(super) fn notify_background_processor(&self) {
        self.bg_notify.notify_one();
    }

    pub(super) async fn with_store<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&NotflixStore) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let store = self.store.clone();
        run_blocking(move || f(&store)).await?
    }

    pub(super) async fn blocking<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&AppState) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let state = self.clone();
        run_blocking(move || f(&state)).await?
    }

    pub(super) fn cached_binary_response(
        &self,
        content_type: &str,
        max_age_secs: u32,
        body: Vec<u8>,
    ) -> Response {
        let scope = if self.server_config.auth_enabled {
            "private"
        } else {
            "public"
        };
        let cache_control = format!("{scope}, max-age={max_age_secs}");
        binary_response(StatusCode::OK, content_type, &cache_control, body)
    }
}

/// Build the complete Axum router for Notflix.
pub fn build_router(state: AppState) -> Router {
    let uploads_enabled =
        state.server_config.auth_enabled && state.server_config.media_root.is_some();

    let mut router = Router::new()
        .route("/api/health", get(system::handle_health))
        .route("/api/auth/status", get(auth::handle_auth_status))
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

    if uploads_enabled {
        let chunk_route = Router::new()
            .route("/api/uploads/{id}/chunk", put(uploads::handle_upload_chunk))
            .layer(DefaultBodyLimit::max(uploads::MAX_CHUNK_BODY_BYTES));

        router = router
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
            .merge(chunk_route);
    }

    router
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

pub(super) fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn resolve_canonical(path: &Path) -> PathBuf {
    canonicalize_clean(path).unwrap_or_else(|_| resolve_path(path))
}

pub(super) fn effective_default_quota(
    store: &NotflixStore,
    config_default: Option<u64>,
) -> Result<Option<u64>> {
    Ok(store
        .get_default_quota_bytes()?
        .filter(|&q| q > 0)
        .or_else(|| config_default.filter(|&q| q > 0)))
}

pub(super) fn json_no_store(status: StatusCode, payload: impl Serialize) -> Response {
    let mut resp = (status, Json(payload)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub(super) fn binary_response(
    status: StatusCode,
    content_type: &str,
    cache_control: &str,
    body: Vec<u8>,
) -> Response {
    let mut resp = (status, body).into_response();
    let ct = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    let cc = HeaderValue::from_str(cache_control)
        .unwrap_or_else(|_| HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(header::CACHE_CONTROL, cc);
    resp
}

/// Parse a JSON request body into `T`, accepting empty/whitespace bodies as `{}` and
/// tolerating missing `Content-Type` headers (e.g. `navigator.sendBeacon`).
pub(super) fn parse_json<T: DeserializeOwned>(body: &Bytes) -> Result<T> {
    if body.len() > MAX_JSON_BODY_BYTES {
        return Err(NotflixError::BadRequest(
            "Invalid JSON body: Request body too large".to_string(),
        ));
    }
    let text = std::str::from_utf8(body)
        .map_err(|e| NotflixError::BadRequest(format!("Invalid JSON body: {e}")))?;
    let trimmed = text.trim();
    let src = if trimmed.is_empty() { "{}" } else { trimmed };
    serde_json::from_str(src)
        .map_err(|e| NotflixError::BadRequest(format!("Invalid JSON body: {e}")))
}

/// Serde helper distinguishing omitted JSON keys (`None`), explicit `null` (`Some(None)`),
/// and present values (`Some(Some(val))`).
pub(super) fn deserialize_double_option<'de, T, D>(
    de: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(de).map(Some)
}

/// Deserialize a JSON string, number, or boolean into a trimmed `String` (`null`/absent -> `None`).
pub(super) fn deserialize_opt_lenient_string<'de, D>(
    de: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<Value>::deserialize(de)? {
        Some(Value::String(s)) => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    })
}

pub(super) fn opt_trimmed(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub(super) fn require_episode_for(
    store: &NotflixStore,
    episode_id: &str,
    scope: &UserScope,
) -> Result<EpisodeNode> {
    store
        .get_episode_for(episode_id, scope)?
        .map(|(ep, _)| ep)
        .ok_or_else(|| NotflixError::NotFound("Episode not found".to_string()))
}

pub(super) fn read_file_or_not_found(path: &Path, not_found_msg: &str) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            NotflixError::NotFound(not_found_msg.to_string())
        } else {
            NotflixError::Io(e)
        }
    })
}

pub(super) async fn run_blocking<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| NotflixError::Internal(e.to_string()))
}
