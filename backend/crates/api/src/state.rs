//! Shared application state handed to every handler.

use std::path::PathBuf;
use std::sync::Arc;

use transflator_config::{AppConfig, Secrets};
use transflator_jobs::JobManager;
use transflator_media::PathGuard;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    /// Canonical directory holding rolling log files (downloadable via Health).
    pub logs_dir: PathBuf,
    pub pool: sqlx::SqlitePool,
    /// Used by the Settings endpoints (Phase 6); the manager holds its own copy.
    pub secrets: Arc<Secrets>,
    /// Guards every filesystem path the API touches (§6.9).
    pub guard: Arc<PathGuard>,
    /// Job queue + state machine (Phase 4).
    pub manager: Arc<JobManager>,
    /// Shared HTTP client for provider model discovery (FR-11 extension).
    pub http: reqwest::Client,
    /// Brute-force brake for `/api/auth/login`.
    pub login_limiter: Arc<crate::accounts::LoginLimiter>,
    /// Bounds concurrent ffmpeg thumbnail renders (a folder of hundreds of
    /// videos must not start hundreds of processes).
    pub thumb_sem: Arc<tokio::sync::Semaphore>,
}

/// Concurrent thumbnail renders.
pub const THUMBNAIL_CONCURRENCY: usize = 3;
