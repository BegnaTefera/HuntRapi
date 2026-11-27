//! Router skeleton — the exact live surface from SPEC_API §12.
//!
//! Mounting order is copied from SPEC_API §0 (`app/main.py`):
//!
//! ```text
//! auth /auth -> companies /companies -> cv /profile/cv -> dashboard (root)
//!   -> discovery /discovery -> integrations /integrations -> drafts (root)
//!   -> /health (defined last)
//! ```
//!
//! §9 dead routes (`GET /jobs/health`, `POST /jobs/score` from `routes/jobs.py`) are
//! intentionally ABSENT.
//!
//! Route handlers implement the live Python API surface; `/health` remains the
//! sole unauthenticated liveness endpoint.
//!
//! A compatibility layer reshapes axum's plain-text extractor rejections to the
//! FastAPI `{"detail":[{loc,msg,type}, ...]}` envelope.

pub mod auth;
pub mod companies;
pub mod cv;
pub mod dashboard;
pub mod discovery;
pub mod drafts;
pub mod health;
pub mod integrations;

use axum::{extract::State, routing::get, Router};

use crate::error::AppError;
use crate::middleware;
use crate::state::AppState;

/// §0: `settings.cors_origins` are exact string origins, `allow_credentials=True`.
/// §0: security headers wrap CORS (added second == outermost).
///
/// `main` should serve exactly this value:
/// ```ignore
/// let app = routes::app(AppState::new(settings));
/// axum::serve(listener, app).await?;
/// ```
pub fn app(state: AppState) -> Router {
    let cors = middleware::cors_layer(&state.settings);

    router(state)
        // Normalize extractor rejections while still inside CORS and security headers.
        .layer(axum::middleware::from_fn(
            middleware::fastapi_validation_errors,
        ))
        // Applied first => innermost, matching `app.add_middleware(CORSMiddleware, ...)`.
        .layer(cors)
        // Applied second => outermost, matching `@app.middleware("http")`.
        .layer(axum::middleware::from_fn(middleware::security_headers))
        // §7.1: no request-size middleware; JSON routes are uncapped like FastAPI.
        .layer(middleware::disable_default_body_limit())
}

/// Route table only (no layers) — useful for tests and for `main` if it wants to
/// install its own outer layers.
pub fn router(state: AppState) -> Router {
    Router::new()
        // 1. routes/auth.py — prefix /auth
        .nest("/auth", auth::router())
        // 2. routes/companies.py — prefix /companies
        .nest("/companies", companies::router())
        // 3. routes/cv.py — prefix /profile/cv
        .nest("/profile/cv", cv::router())
        // 4. routes/dashboard.py — NO prefix
        .merge(dashboard::router())
        // 5. routes/discovery.py — prefix /discovery
        .nest("/discovery", discovery::router())
        // 6. routes/integrations.py — prefix /integrations
        .nest("/integrations", integrations::router())
        // 7. routes/drafts.py — NO prefix
        .merge(drafts::router())
        // 8. healthcheck defined in main.py after the routers
        .route("/health", get(health::healthcheck))
        // §0: unknown path -> 404 {"detail": "Not Found"}; wrong method -> 405
        // {"detail": "Method Not Allowed"} (FastAPI defaults).
        .fallback(route_not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state)
}

/// §0 default 404 body. Also reached for FastAPI auto-routes we consciously drop
/// (`/docs`, `/redoc`, `/openapi.json`).
async fn route_not_found(State(_state): State<AppState>) -> AppError {
    AppError::route_not_found()
}

/// §0 default 405 body.
async fn method_not_allowed(State(_state): State<AppState>) -> AppError {
    AppError::method_not_allowed()
}

// =========================================================================
// §0 — query-string bool parsing exactly like FastAPI/Starlette:
// `1`/`true`/`yes`/`on` (any case) => true; `0`/`false`/`no`/`off` => false;
// anything else => 422.
// =========================================================================
pub mod fastapi_bool {
    use serde::{de, Deserialize, Deserializer};

    pub fn deserialize<'de, D>(deserializer: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(de::Error::custom("Input should be a valid boolean")),
        }
    }
}

// =========================================================================
// §0 — datetime serialization: pydantic v2 ISO-8601, UTC instants with a `Z`
// suffix; microseconds only when non-zero; `null` stays `null`.
//
// chrono's default serde impl emits `+00:00`, which is NOT byte-compatible, so
// every response model timestamp uses these helpers:
//   #[serde(with = "crate::routes::wire_datetime")]
//   #[serde(with = "crate::routes::wire_datetime::option")]
// =========================================================================
pub mod wire_datetime {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    /// `2026-01-01T12:34:56Z` / `2026-01-01T12:34:56.789012Z` (pydantic v2).
    pub fn format(value: &DateTime<Utc>) -> String {
        value.to_rfc3339_opts(SecondsFormat::AutoSi, true)
    }

    pub fn serialize<S>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format(value))
    }

    /// Inverse of [`serialize`]; used only because the wire models derive
    /// `Deserialize` too (tests / future request reuse).
    pub fn deserialize<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        DateTime::parse_from_rfc3339(&raw)
            .map(|value| value.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }

    pub mod option {
        use super::{format, DateTime, Deserialize, Deserializer, Serializer, Utc};

        pub fn serialize<S>(value: &Option<DateTime<Utc>>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            match value {
                Some(value) => serializer.serialize_some(&format(value)),
                None => serializer.serialize_none(),
            }
        }

        pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<DateTime<Utc>>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let raw = Option::<String>::deserialize(deserializer)?;
            match raw {
                Some(raw) => DateTime::parse_from_rfc3339(&raw)
                    .map(|value| Some(value.with_timezone(&Utc)))
                    .map_err(serde::de::Error::custom),
                None => Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn datetime_matches_pydantic_shape() {
        let whole = Utc.with_ymd_and_hms(2026, 1, 1, 12, 34, 56).unwrap();
        let micros = whole + chrono::Duration::microseconds(789_012);
        assert_eq!(wire_datetime::format(&whole), "2026-01-01T12:34:56Z");
        assert_eq!(
            wire_datetime::format(&micros),
            "2026-01-01T12:34:56.789012Z"
        );
    }

    #[test]
    fn fastapi_bool_values() {
        use serde::de::IntoDeserializer;
        let de: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
            "YES".into_deserializer();
        assert!(fastapi_bool::deserialize(de).unwrap());
        let de: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
            "off".into_deserializer();
        assert!(!fastapi_bool::deserialize(de).unwrap());
        let de: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
            "maybe".into_deserializer();
        assert!(fastapi_bool::deserialize(de).is_err());
    }
}
