//! Library surface for the openHunt Rust rewrite.
//!
//! Everything lives here; `src/main.rs` is a thin binary that loads the config,
//! runs the startup migration gate (the parity equivalent of
//! `python -m app.startup && exec uvicorn app.main:app`), installs the pool on
//! [`state::AppState`] and serves [`routes::app`].
//!
//! Integration tests in `tests/` import this crate directly (no HTTP server).

pub mod config;
pub mod db;
pub mod error;
pub mod middleware;
pub mod models;
pub mod routes;
pub mod security;
pub mod services;
pub mod state;
