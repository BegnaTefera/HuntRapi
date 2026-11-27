//! openHunt API — Rust rewrite of the FastAPI backend.
//!
//! Behavior contract: docs/specs/*.md (extracted from the Python source +
//! graphify knowledge graph). Deployment target: 0.1 CPU / 512 MB (Render).
//!
//! Boot sequence mirrors the Python container command
//! (`python -m app.startup && exec uvicorn app.main:app ...`):
//!
//! ```text
//! tracing -> config (fail fast on invalid env)
//!         -> db::init_pool()      (SELECT 1; startup fails if the DB is down)
//!         -> db::ensure_schema()  (Alembic-head gate, then embedded migrations)
//!         -> AppState + routes::app(...)
//!         -> serve on 0.0.0.0:${PORT:-API_PORT}
//! ```
//!
//! Deliberately no background scheduler here: the Python API process starts none
//! either; collectors/worker run as a separate binary/CLI (SPEC_INFRA §6).

use openhunt_api::{config, db, routes, state::AppState};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let settings = config::load_or_panic();
    // Private one-line summary: secrets/passwords are masked (§2.1 fail-fast config).
    tracing::info!("{}", settings.masked_summary());

    // --- startup parity: `python -m app.startup` ---------------------------
    let pool = match db::init_pool().await {
        Ok(pool) => pool,
        Err(error) => {
            tracing::error!(%error, "database initialization failed; refusing to start");
            std::process::exit(1);
        }
    };
    if let Err(error) = db::ensure_schema(pool).await {
        tracing::error!(%error, "schema migration failed; refusing to start");
        std::process::exit(1);
    }

    // --- serve parity: `uvicorn app.main:app --host 0.0.0.0 --port ${PORT:-8000}`
    let state = AppState::new(settings.clone());
    if state.set_db(pool.clone()).is_err() {
        // Unreachable: `state` was created above.
        tracing::error!("database pool was already installed");
        std::process::exit(1);
    }
    let app = routes::app(state);

    // The Python CMD passes `--host 0.0.0.0` literally, so API_HOST does not
    // affect the bind address (SPEC_INFRA §2.2).
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(settings.api_port);

    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(%error, port, "failed to bind");
            std::process::exit(1);
        }
    };
    tracing::info!(port, "openHunt API listening");

    if let Err(error) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        tracing::error!(%error, "server error");
    }
}

/// Render sends SIGTERM on redeploy; Ctrl-C covers local development.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            // No SIGTERM handler (should not happen) — wait forever.
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutdown signal received");
}
