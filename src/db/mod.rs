//! PostgreSQL data layer: pool construction, the startup migration gate and
//! the minimal set of core queries.
//!
//! Behaviour contract: docs/specs/SPEC_DB.md §3.2 (pool), §3.4 (startup
//! migration check).  The Python service used SQLAlchemy with
//! `pool_pre_ping=True`, `pool_size=3`, `max_overflow=2`, `pool_recycle=300`
//! and `connect_timeout=20`; the settings below are the 1:1 translation.
//!
//! The pool is global (`OnceLock`) and built lazily: `init_pool()` validates
//! `DATABASE_URL`, creates a lazy pool and performs one probe query so a bad
//! URL fails at boot, while request handlers only cheaply clone the pool.

use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgPool, PgPoolOptions};

use crate::models::{Job, RefreshToken, User};

// ---------------------------------------------------------------------------
// Constants mirroring the Python configuration
// ---------------------------------------------------------------------------

/// Environment variable holding the PostgreSQL URL (required; fail fast).
pub const DATABASE_URL_ENV: &str = "DATABASE_URL";

/// `pool_size=3` from `api/app/db/session.py`.
pub const POOL_SIZE: u32 = 3;
/// `max_overflow=2` from `api/app/db/session.py`.
pub const MAX_OVERFLOW: u32 = 2;
/// Effective maximum: `pool_size + max_overflow` = 5 connections.
pub const MAX_CONNECTIONS: u32 = POOL_SIZE + MAX_OVERFLOW;
/// `connect_args={"connect_timeout": 20}`.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// `pool_recycle=300` seconds (retire before Neon closes idle connections).
pub const POOL_RECYCLE: Duration = Duration::from_secs(300);

/// Alembic head this build was generated from (`api/HEAD_REVISION`).
pub const HEAD_REVISION: &str = "0007_job_signals";

/// Default page size for `GET /jobs` when `limit` is absent.
pub const DEFAULT_PAGE_LIMIT: i64 = 50;
/// `limit` upper bound from SPEC_API §5.2 (`Query(ge=1, le=500)`).
pub const MAX_PAGE_LIMIT: i64 = 500;

/// Embedded migration set (single consolidated revision that materialises the
/// Alembic head state and records `alembic_version = 0007_job_signals`).
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

static POOL: OnceLock<PgPool> = OnceLock::new();

// ---------------------------------------------------------------------------
// URL + pool
// ---------------------------------------------------------------------------

/// Normalize a provider-supplied database URL into a plain `postgresql://`
/// URL that sqlx understands.
///
/// Python's pydantic validator rewrote `postgres://` / `postgresql://` to
/// `postgresql+psycopg://`; Neon and Heroku hand out driver-less URLs.  sqlx
/// rejects the SQLAlchemy `+driver` suffix, so strip it and canonicalise the
/// scheme (SPEC_DB §3.1, SPEC_INFRA §DATABASE_URL).
pub fn normalize_database_url(raw: &str) -> String {
    let url = raw.trim();

    for prefix in [
        "postgresql+psycopg://",
        "postgres+psycopg://",
        "postgresql+asyncpg://",
        "postgres+asyncpg://",
    ] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return format!("postgresql://{rest}");
        }
    }

    match url.strip_prefix("postgres://") {
        Some(rest) => format!("postgresql://{rest}"),
        None => url.to_string(),
    }
}

/// Pool options matching SQLAlchemy's pool configuration.
pub fn pool_options() -> PgPoolOptions {
    PgPoolOptions::new()
        // Lazy: no connection is opened by this call (min_connections = 0 and
        // `connect_lazy` below).
        .min_connections(0)
        .max_connections(MAX_CONNECTIONS)
        // SQLAlchemy `connect_timeout=20` (seconds).
        .acquire_timeout(CONNECT_TIMEOUT)
        // SQLAlchemy `pool_recycle=300` (seconds).
        .max_lifetime(POOL_RECYCLE)
        // SQLAlchemy `pool_pre_ping=True` — verify a recycled/idle connection
        // before handing it to a request (Neon scale-to-zero drops them).
        .test_before_acquire(true)
}

/// Build a lazily-connected pool for `url` without touching the network.
///
/// URL normalization happens here so every caller (server, tests, CLI) gets
/// identical behavior.  Use [`init_pool`] for the process-wide pool.
pub fn build_pool(url: &str) -> Result<PgPool, sqlx::Error> {
    let normalized = normalize_database_url(url);
    pool_options().connect_lazy(&normalized)
}

/// Read and validate `DATABASE_URL` (required; no default — SPEC_DB §3.1).
pub fn database_url() -> anyhow::Result<String> {
    let raw = std::env::var(DATABASE_URL_ENV)
        .map_err(|_| anyhow::anyhow!("{DATABASE_URL_ENV} is not set"))?;
    let normalized = normalize_database_url(&raw);
    if normalized.is_empty() {
        anyhow::bail!("{DATABASE_URL_ENV} is empty");
    }
    Ok(normalized)
}

/// Initialize the process-wide pool exactly once.
///
/// The pool is created lazily, then a single `SELECT 1` is executed so a
/// misconfigured URL / unreachable database fails during startup rather than
/// on the first request.  Concurrent callers are safe: the losing pool is
/// simply dropped.
pub async fn init_pool() -> anyhow::Result<&'static PgPool> {
    if let Some(pool) = POOL.get() {
        return Ok(pool);
    }

    let url = database_url()?;
    let pool = build_pool(&url)?;
    sqlx::query("SELECT 1").execute(&pool).await?;

    let _ = POOL.set(pool);
    let pool = POOL.get().expect("pool was set above");
    tracing::info!(
        max_connections = MAX_CONNECTIONS,
        recycle_secs = POOL_RECYCLE.as_secs(),
        "database pool initialized"
    );
    Ok(pool)
}

/// The global pool, if [`init_pool`] has run.
pub fn try_pool() -> Option<&'static PgPool> {
    POOL.get()
}

/// The global pool; panics when startup forgot to call [`init_pool`].
pub fn pool() -> &'static PgPool {
    POOL.get()
        .expect("database pool not initialized; call db::init_pool() during startup")
}

// ---------------------------------------------------------------------------
// Startup migration gate (mirrors api/app/startup.py — SPEC_DB §3.4)
// ---------------------------------------------------------------------------

/// Pure truth table from `startup.needs_migration`:
///
/// * equal revisions (including both `None`)? → no migration
/// * unknown head (`None`)? → migrate (fail safe)
/// * any other mismatch (fresh DB included)? → migrate
pub fn needs_migration(current: Option<&str>, head: Option<&str>) -> bool {
    match head {
        None => true,
        Some(head) => current != Some(head),
    }
}

/// Read `alembic_version` directly, exactly like `startup.current_revision()`.
///
/// Any error (table missing, database asleep, permissions) is treated as
/// "unknown" → `None` → the caller runs migrations.  This must never panic at
/// boot.
pub async fn current_revision(pool: &PgPool) -> Option<String> {
    let result = sqlx::query_scalar::<_, String>("SELECT version_num FROM alembic_version LIMIT 1")
        .fetch_optional(pool)
        .await;

    match result {
        Ok(revision) => revision,
        Err(err) => {
            // Fresh DB (relation does not exist) / DB asleep: not an error at
            // this stage; the migration run below will report real problems.
            tracing::debug!(error = %err, "could not read schema revision; treating as unknown");
            None
        }
    }
}

async fn upgrade_0006_to_0007(pool: &PgPool) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let current = sqlx::query_scalar::<_, String>(
        "SELECT version_num FROM alembic_version LIMIT 1 FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await?;

    match current.as_deref() {
        Some(HEAD_REVISION) => {
            tx.commit().await?;
            return Ok(());
        }
        Some("0006_gmail_tracking") => {}
        Some(revision) => anyhow::bail!("unsupported schema revision {revision:?}"),
        None => anyhow::bail!("alembic_version has no recorded revision"),
    }

    sqlx::query("ALTER TABLE jobs ADD COLUMN IF NOT EXISTS signals JSONB")
        .execute(&mut *tx)
        .await?;
    let updated = sqlx::query("UPDATE alembic_version SET version_num = $1 WHERE version_num = $2")
        .bind(HEAD_REVISION)
        .bind("0006_gmail_tracking")
        .execute(&mut *tx)
        .await?;
    if updated.rows_affected() != 1 {
        anyhow::bail!(
            "expected one alembic_version row at 0006_gmail_tracking, updated {}",
            updated.rows_affected()
        );
    }

    tx.commit().await?;
    Ok(())
}

/// Startup gate: skip when the DB is exactly at [`HEAD_REVISION`], otherwise
/// upgrade the previous Alembic revision or run the embedded migration for a
/// fresh database.
///
/// Unknown existing revisions are rejected rather than applying the
/// consolidated fresh-schema migration over an existing database.
pub async fn ensure_schema(pool: &PgPool) -> anyhow::Result<()> {
    let current = current_revision(pool).await;

    if current.as_deref() == Some(HEAD_REVISION) {
        tracing::info!(
            revision = HEAD_REVISION,
            "database schema is current; skipping migrations"
        );
        return Ok(());
    }

    tracing::info!(
        current = current.as_deref().unwrap_or("<none>"),
        head = HEAD_REVISION,
        "database schema is behind; running migrations"
    );

    match current.as_deref() {
        Some("0006_gmail_tracking") => upgrade_0006_to_0007(pool).await?,
        Some(revision) => anyhow::bail!("unsupported schema revision {revision:?}"),
        None => MIGRATOR.run(pool).await?,
    }

    // Confirm the SQL really left the DB at the expected Alembic revision.
    let after = current_revision(pool).await;
    if after.as_deref() != Some(HEAD_REVISION) {
        anyhow::bail!(
            "schema migration finished but alembic_version is {:?}, expected {:?}",
            after,
            HEAD_REVISION
        );
    }

    tracing::info!(revision = HEAD_REVISION, "database migrations applied");
    Ok(())
}

// ---------------------------------------------------------------------------
// Core queries (only the documented, shared reads/writes)
// ---------------------------------------------------------------------------

/// `SELECT * FROM users WHERE id = $1`.
pub async fn get_user_by_id(pool: &PgPool, id: i32) -> sqlx::Result<Option<User>> {
    sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// `SELECT * FROM users WHERE email = $1`.
///
/// Callers normalize the email first (trim + lowercase), matching
/// `accounts._normalize_email`; the DB has no case-insensitive index.
pub async fn get_user_by_email(pool: &PgPool, email: &str) -> sqlx::Result<Option<User>> {
    sqlx::query_as::<_, User>("SELECT * FROM users WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await
}

/// `SELECT * FROM jobs WHERE id = $1` (no `is_active` filter: detail pages can
/// fetch inactive jobs — SPEC_API §5.3).
pub async fn get_job_by_id(pool: &PgPool, id: i32) -> sqlx::Result<Option<Job>> {
    sqlx::query_as::<_, Job>("SELECT * FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// Clamp a requested page to the API contract: `limit` defaults to
/// [`DEFAULT_PAGE_LIMIT`], is at least 1 and at most [`MAX_PAGE_LIMIT`];
/// `offset` is never negative.
fn page_bounds(limit: Option<i64>, offset: i64) -> (i64, i64) {
    let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT);
    (limit, offset.max(0))
}

/// Active jobs, newest first, for `GET /jobs`.
///
/// The Python handler selects active jobs and applies the score in-process,
/// then sorts by `(score desc, first_seen_at desc)` and slices.  Score is never
/// persisted, so the DB can only supply the documented tie-breaker ordering
/// here; the route layer re-ranks the returned window.  The default page is
/// 50 rows (500 for `tracked = true`, chosen by the caller before calling).
pub async fn list_jobs_paginated(
    pool: &PgPool,
    limit: Option<i64>,
    offset: i64,
) -> sqlx::Result<Vec<Job>> {
    let (limit, offset) = page_bounds(limit, offset);

    sqlx::query_as::<_, Job>(
        "SELECT * FROM jobs \
         WHERE is_active = TRUE \
         ORDER BY first_seen_at DESC, id DESC \
         LIMIT $1 OFFSET $2",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// Insert a refresh token row (`token_hash` is sha256 hex, `family_id` a
/// client-generated UUID v4 string).  Server defaults fill `created_at`.
pub async fn insert_refresh_token(
    pool: &PgPool,
    user_id: i32,
    token_hash: &str,
    family_id: &str,
    expires_at: DateTime<Utc>,
) -> sqlx::Result<RefreshToken> {
    sqlx::query_as::<_, RefreshToken>(
        "INSERT INTO refresh_tokens (user_id, token_hash, family_id, expires_at) \
         VALUES ($1, $2, $3, $4) \
         RETURNING *",
    )
    .bind(user_id)
    .bind(token_hash)
    .bind(family_id)
    .bind(expires_at)
    .fetch_one(pool)
    .await
}

/// Look up a refresh token by its sha256 hex hash (the only lookup used by
/// `/auth/refresh` and `/auth/logout`).
pub async fn get_refresh_token_by_hash(
    pool: &PgPool,
    token_hash: &str,
) -> sqlx::Result<Option<RefreshToken>> {
    sqlx::query_as::<_, RefreshToken>("SELECT * FROM refresh_tokens WHERE token_hash = $1")
        .bind(token_hash)
        .fetch_optional(pool)
        .await
}

/// Mark a single refresh token as revoked (rotation / logout).  Returns
/// whether a live row was actually updated.
pub async fn revoke_refresh_token(pool: &PgPool, id: i32) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE refresh_tokens SET revoked_at = now() \
         WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() > 0)
}

/// Revoke every live token in a rotation family (reuse detection / logout).
pub async fn revoke_refresh_family(pool: &PgPool, family_id: &str) -> sqlx::Result<u64> {
    let result = sqlx::query(
        "UPDATE refresh_tokens SET revoked_at = now() \
         WHERE family_id = $1 AND revoked_at IS NULL",
    )
    .bind(family_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

/// Revoke all of a user's live tokens (`logout-all`, change-password, account
/// deletion).  The caller bumps `users.token_version` in the same unit of work.
pub async fn revoke_all_refresh_tokens(pool: &PgPool, user_id: i32) -> sqlx::Result<u64> {
    let result = sqlx::query(
        "UPDATE refresh_tokens SET revoked_at = now() \
         WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

// ---------------------------------------------------------------------------
// Unit tests (no database required)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_provider_database_urls() {
        assert_eq!(
            normalize_database_url("postgres://u:p@host:5432/db"),
            "postgresql://u:p@host:5432/db"
        );
        assert_eq!(
            normalize_database_url("postgresql://u:p@host/db?sslmode=require"),
            "postgresql://u:p@host/db?sslmode=require"
        );
        assert_eq!(
            normalize_database_url("postgresql+psycopg://u:p@host/db"),
            "postgresql://u:p@host/db"
        );
        assert_eq!(
            normalize_database_url("  postgres+psycopg://u:p@host/db  "),
            "postgresql://u:p@host/db"
        );
    }

    #[test]
    fn migration_gate_matches_startup_truth_table() {
        // ("0007_job_signals", "0007_job_signals") -> False
        assert!(!needs_migration(Some(HEAD_REVISION), Some(HEAD_REVISION)));
        // ("0006_gmail_tracking", head) -> True
        assert!(needs_migration(
            Some("0006_gmail_tracking"),
            Some(HEAD_REVISION)
        ));
        // (None, head) — fresh DB -> True
        assert!(needs_migration(None, Some(HEAD_REVISION)));
        // (current, None) — unknown head -> True (fail safe)
        assert!(needs_migration(Some(HEAD_REVISION), None));
        // (None, None) -> True
        assert!(needs_migration(None, None));
    }

    #[test]
    fn page_bounds_follow_the_api_contract() {
        assert_eq!(page_bounds(None, 0), (DEFAULT_PAGE_LIMIT, 0));
        assert_eq!(page_bounds(Some(0), -5), (1, 0));
        assert_eq!(page_bounds(Some(10_000), 40), (MAX_PAGE_LIMIT, 40));
        assert_eq!(page_bounds(Some(25), 50), (25, 50));
    }

    #[test]
    fn pool_budget_matches_python() {
        assert_eq!(POOL_SIZE, 3);
        assert_eq!(MAX_OVERFLOW, 2);
        assert_eq!(MAX_CONNECTIONS, 5);
        assert_eq!(CONNECT_TIMEOUT.as_secs(), 20);
        assert_eq!(POOL_RECYCLE.as_secs(), 300);
    }
}
