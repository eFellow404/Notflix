//! Async Axum HTTP server, REST API, byte-range streaming, and embedded static frontend host.

mod assets;
mod auth;
mod episodes;
mod http;
mod intros;
mod router;
mod shows;
mod system;
mod upload_common;
mod uploads;
mod vault;
mod worker;

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use axum::response::Response;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use crate::error::Result;
use crate::ffmpeg_bin::FfmpegManager;
use crate::storage::NotflixStore;
use crate::updater::{default_repo_dir, UpdateResult};
use crate::util::canonicalize_clean;

pub use auth::SESSION_COOKIE_NAME;
pub use http::MAX_JSON_BODY_BYTES;
pub use router::build_router;
pub use upload_common::CHUNK_SIZE_BYTES;
pub use uploads::cleanup_stale_uploads;
pub use vault::cleanup_stale_vault_uploads;

use http::{available_cores, binary_response, lock_unpoisoned, resolve_canonical, run_blocking};

/// Default minimum free disk space reserved on the server media root (2 GiB).
pub const DEFAULT_MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Configuration distinguishing local single-user `notflix` from multi-user `notflix-server`.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub auth_enabled: bool,
    pub e2ee_enabled: bool,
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
            e2ee_enabled: false,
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
    pub(in crate::server) ffmpeg_manager: Arc<FfmpegManager>,
    pub(in crate::server) intro_jobs: Arc<intros::IntroJobManager>,
    pub(in crate::server) preview_semaphore: Arc<Semaphore>,
    pub(in crate::server) thumbnail_semaphore: Arc<Semaphore>,
    pub(in crate::server) preview_cache: Arc<episodes::PreviewFrameCache>,
    pub(in crate::server) storyboard_jobs: Arc<episodes::StoryboardManager>,
    pub(in crate::server) bg_notify: Arc<tokio::sync::Notify>,
    pub(in crate::server) rate_limiter: Arc<auth::LoginRateLimiter>,
    pub(in crate::server) upload_batches: Arc<uploads::UploadBatchCache>,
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
        let cores = available_cores();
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

    pub(in crate::server) fn notify_background_processor(&self) {
        self.bg_notify.notify_one();
    }

    pub(in crate::server) async fn with_store<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&NotflixStore) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let store = self.store.clone();
        run_blocking(move || f(&store)).await?
    }

    pub(in crate::server) async fn blocking<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&AppState) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let state = self.clone();
        run_blocking(move || f(&state)).await?
    }

    pub(in crate::server) fn cached_binary_response(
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
        binary_response(
            axum::http::StatusCode::OK,
            content_type,
            &cache_control,
            body,
        )
    }
}
