//! HTTP middleware, in the exact order documented in SPEC_API §0 / SPEC_INFRA §7.1.
//!
//! Python stack (outermost last):
//! ```python
//! app.add_middleware(CORSMiddleware, ...)          # added first  -> inner
//! @app.middleware("http") security_headers(...)    # added second -> outer
//! ```
//! In axum the last `.layer()` is the outermost, so [`crate::routes::app`] applies
//! CORS first and [`security_headers`] second (see that function).
//!
//! There is deliberately NO request-size middleware (§7.1): "only the CV upload route
//! enforces a limit". [`CV_MAX_BYTES`] / [`cv_upload_body_limit`] exist for that one route.

use std::time::Duration;

use axum::{
    body::{to_bytes, Body},
    extract::{DefaultBodyLimit, Request},
    http::{header, HeaderName, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::state::Settings;

/// SPEC_API §13 / SPEC_INFRA §7.1: `cv_max_bytes = 3_000_000` (~2.86 MiB).
/// `PUT /profile/cv` rejects `Content-Length > cap` AND streamed accumulation `> cap`
/// with `413 {"detail": "The file is too large."}`. The handler owns that check; this
/// constant is the single source of truth for it.
pub const CV_MAX_BYTES: usize = 3_000_000;

/// SPEC_INFRA §7.1 — no global request-size cap.
///
/// FastAPI only has Starlette's default (none for JSON routes), whereas axum's
/// `Bytes`/`Json` extractors default to a 2 MB limit. Disabling it reproduces the
/// Python behaviour; `PUT /profile/cv` streams and enforces [`CV_MAX_BYTES`] itself.
pub fn disable_default_body_limit() -> DefaultBodyLimit {
    DefaultBodyLimit::disable()
}

/// Optional backstop for `PUT /profile/cv` only.
///
/// NOTE for the CV handler: applying this to the route makes an oversized *extractor*
/// fail with axum's plain-text 413, not the required `{"detail": "The file is too
/// large."}`. Prefer streaming `Body` + a manual length check; keep this helper for a
/// defensive `route_layer` if desired.
pub fn cv_upload_body_limit() -> DefaultBodyLimit {
    DefaultBodyLimit::max(CV_MAX_BYTES)
}

/// SPEC_API §0 CORS configuration, byte-for-byte:
/// * `allow_origins = settings.cors_origins` (default `["http://localhost:3000"]`)
/// * `allow_credentials = True`
/// * `allow_methods = ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"]`
/// * `allow_headers = ["Authorization", "Content-Type", "X-OpenHunt-Client", "X-Filename"]`
/// * Starlette default preflight cache: `Access-Control-Max-Age: 600`.
pub fn cors_layer(settings: &Settings) -> CorsLayer {
    let origins: Vec<HeaderValue> = settings
        .cors_origins
        .iter()
        .filter_map(|origin| match HeaderValue::from_str(origin) {
            Ok(value) => Some(value),
            Err(_) => {
                tracing::warn!(%origin, "ignoring invalid CORS origin");
                None
            }
        })
        .collect();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        // Header names are matched case-insensitively; the exact spellings are the
        // ones FastAPI advertises on preflight.
        .allow_headers([
            HeaderName::from_static("authorization"),
            HeaderName::from_static("content-type"),
            HeaderName::from_static("x-openhunt-client"),
            HeaderName::from_static("x-filename"),
        ])
        .max_age(Duration::from_secs(600))
}

/// SPEC_API §0 security headers. `setdefault` semantics: values set by a handler win
/// (`HeaderMap::entry(..).or_insert(..)`).
///
/// * `X-Content-Type-Options: nosniff`
/// * `X-Frame-Options: DENY`
/// * `Referrer-Policy: no-referrer`
/// * `Cache-Control: no-store` for any path starting with `/auth`
pub async fn security_headers(request: Request, next: Next) -> Response {
    // Note: the decision is made from the *request* path, as in Python
    // (`request.url.path.startswith("/auth")`).
    let is_auth_path = request.uri().path().starts_with("/auth");

    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    headers
        .entry(HeaderName::from_static("x-content-type-options"))
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(HeaderName::from_static("x-frame-options"))
        .or_insert(HeaderValue::from_static("DENY"));
    headers
        .entry(HeaderName::from_static("referrer-policy"))
        .or_insert(HeaderValue::from_static("no-referrer"));
    if is_auth_path {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-store"));
    }

    response
}

/// Shape axum's plain-text extractor rejections like FastAPI's validation list.
///
/// The request models still own field-specific validation; this compatibility
/// layer ensures malformed JSON/query/path values at least retain the API's
/// `{"detail": [{"loc", "msg", "type"}]}` wire shape.
pub async fn fastapi_validation_errors(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let has_query = request.uri().query().is_some();
    let has_json_body = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    let response = next.run(request).await;
    let status = response.status();
    let is_validation_status =
        status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY;
    let is_plain_text = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/plain"));
    if !is_validation_status || !is_plain_text {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let bytes = match to_bytes(body, 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(%error, uri = %path, "failed to read extractor rejection");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "Internal Server Error",
            )
                .into_response();
        }
    };
    let message = String::from_utf8_lossy(&bytes).trim().to_string();
    let location = if has_json_body || status == StatusCode::UNPROCESSABLE_ENTITY {
        "body"
    } else if has_query {
        "query"
    } else {
        "path"
    };
    let error_type = if message.to_ascii_lowercase().contains("json") {
        "json_invalid"
    } else if message.to_ascii_lowercase().contains("integer")
        || message.to_ascii_lowercase().contains("number")
    {
        "int_parsing"
    } else {
        "value_error"
    };
    let payload = serde_json::json!({
        "detail": [{
            "loc": [location],
            "msg": message,
            "type": error_type,
        }]
    });
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(payload.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    #[tokio::test]
    async fn security_headers_are_set_and_handler_values_win() {
        let app = Router::new()
            .route(
                "/auth/x",
                get(|| async {
                    (
                        [(header::CACHE_CONTROL, "no-store, private")],
                        StatusCode::OK,
                    )
                }),
            )
            .route("/other", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn(security_headers));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/other")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(response.headers()["x-frame-options"], "DENY");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert!(response.headers().get(header::CACHE_CONTROL).is_none());

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/auth/x")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, private"
        );
    }
}
