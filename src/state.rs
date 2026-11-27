//! Shared application state.
//!
//! One `AppState` is built in `main` and cloned into every router (axum's `State`
//! extractor). Quoting SPEC_API §0: there are no startup hooks, so the DB pool is
//! filled lazily via [`AppState::set_db`] (one line from `main`/`db` wiring).
//!
//! ```text
//! settings  — SPEC_INFRA §2 single module-level `settings`
//! http      — outbound reqwest client; SPEC_INFRA §2.2 / §13: API_TIMEOUT_SECONDS = 20,
//!             USER_AGENT default `openHunt/0.1 (+https://example.com; contact@example.com)`
//! db        — PostgreSQL pool (SPEC_INFRA §7.2: pool ≈3–5, pre-ping, 5-min recycle,
//!             20 s connect timeout). `OnceLock` because the API process has no lifespan.
//! ```

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use sqlx::PgPool;

use crate::error::AppError;

/// §13: `api_timeout_seconds=20` — ATS APIs, CDX, search providers, Gmail, Telegram.
/// AI calls use `api_timeout_seconds * 3` = 60 s (SPEC_INFRA §3.3), applied per request.
pub const API_TIMEOUT_SECONDS: u64 = 20;

/// SPEC_INFRA §3.3: a single AI/chat-completions call is allowed 60 s (`20 * 3`).
pub const AI_TIMEOUT_MULTIPLIER: u32 = 3;

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    /// Outbound HTTP client. Built with `connect_timeout` + total `timeout` of
    /// [`API_TIMEOUT_SECONDS`]; callers that need the 60 s AI budget override with
    /// `client.post(url).timeout(Duration::from_secs(API_TIMEOUT_SECONDS * 3))`.
    pub http: reqwest::Client,
    /// Filled once at boot (or by the first request); §0 has no lifespan hooks.
    db: Arc<OnceLock<PgPool>>,
}

impl AppState {
    pub fn new(settings: Settings) -> Self {
        let timeout = Duration::from_secs(settings.api_timeout_seconds);
        let http = reqwest::Client::builder()
            // SPEC_INFRA §2.2: outbound requests use USER_AGENT on every call.
            .user_agent(settings.user_agent.clone())
            .connect_timeout(timeout)
            .timeout(timeout)
            .build()
            .expect("failed to build reqwest client");

        Self {
            settings: Arc::new(settings),
            http,
            db: Arc::new(OnceLock::new()),
        }
    }

    /// The pool, once wiring has installed it.
    pub fn db(&self) -> Option<&PgPool> {
        self.db.get()
    }

    /// Install the pool exactly once. Returns the pool back if it was already set.
    pub fn set_db(&self, pool: PgPool) -> Result<(), PgPool> {
        self.db.set(pool)
    }

    /// Handler helper: missing pool is a wiring bug → 500 (plain-text per SPEC §0).
    pub fn require_db(&self) -> Result<&PgPool, AppError> {
        self.db
            .get()
            .ok_or_else(|| AppError::internal("database pool is not initialized"))
    }
}

// =========================================================================
// Config comes from `src/config.rs` (SPEC_INFRA §2). `Settings` is the single
// module-level settings value loaded once in `main`.
// =========================================================================
pub use crate::config::Settings;

#[cfg(test)]
pub(crate) fn settings_for_tests() -> Settings {
    Settings::from_lookup(|name| match name {
        "SECRET_KEY" => Some("test-secret-key-that-is-long-enough-0123456789".to_string()),
        "DATABASE_URL" => Some("postgresql://user:pass@localhost:5432/openhunt".to_string()),
        _ => None,
    })
    .expect("valid test settings")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec_constants() {
        let s = settings_for_tests();
        assert_eq!(s.cors_origins, vec!["http://localhost:3000"]);
        assert_eq!(s.api_timeout_seconds, 20);
        assert_eq!(s.cv_max_bytes, 3_000_000);
        assert_eq!(s.refresh_cookie_name, "openhunt_refresh");
        assert_eq!(s.access_token_expire_minutes * 60, 900);
        assert_eq!(s.refresh_token_days * 24 * 3600, 2_592_000);
    }

    #[test]
    fn db_starts_empty_and_require_db_is_a_500() {
        let state = AppState::new(settings_for_tests());
        assert!(state.db().is_none());
        let err = state.require_db().unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
}
