//! `GET /health` — SPEC_API §0 (defined in `app/main.py`, after the routers).
//!
//! ```python
//! @app.get("/health")
//! def healthcheck() -> dict[str, str]:
//!     return {"status": "ok"}
//! ```
//! * no auth
//! * `200`
//! * body exactly `{"status": "ok"}`
//! * **no DB touch** (Render health check; Python handler is sync but does no I/O)

use axum::Json;
use serde_json::{json, Value};

pub async fn healthcheck() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}
