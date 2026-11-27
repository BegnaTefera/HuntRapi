//! App-shell tests (SPEC_API §0/§11/§12): health bytes, middleware, fallbacks.
//!
//! The shell's modules are included by path so this test target compiles them even
//! before `main.rs` is wired (module declarations live in `src/main.rs` once wired).
//! Child modules of `routes` resolve relative to `src/routes/`.

#[path = "../src/config.rs"]
mod config;
#[path = "../src/db/mod.rs"]
mod db;
#[path = "../src/error.rs"]
mod error;
#[path = "../src/middleware.rs"]
mod middleware;
#[path = "../src/models.rs"]
mod models;
#[path = "../src/routes/mod.rs"]
mod routes;
#[path = "../src/security/mod.rs"]
mod security;
#[path = "../src/services/mod.rs"]
mod services;
#[path = "../src/state.rs"]
mod state;

use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    Router,
};
use tower::ServiceExt;

use state::AppState;

fn app() -> Router {
    routes::app(AppState::new(state::settings_for_tests()))
}

async fn send(request: Request<Body>) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    let response = app().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
}

fn request(method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

// -------------------------------------------------------------------------
// GET /health — §0
// -------------------------------------------------------------------------

#[tokio::test]
async fn health_is_exactly_the_spec_body() {
    let (status, headers, body) = send(request(Method::GET, "/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, br#"{"status":"ok"}"#);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    // §0 security headers are present on every response.
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["x-frame-options"], "DENY");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    // Not under /auth.
    assert!(headers.get(header::CACHE_CONTROL).is_none());
}

#[tokio::test]
async fn head_health_is_auto_supported() {
    // §12: Starlette auto-adds HEAD for every GET route.
    let (status, _headers, body) = send(request(Method::HEAD, "/health")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

// -------------------------------------------------------------------------
// §0 default bodies
// -------------------------------------------------------------------------

#[tokio::test]
async fn unknown_path_is_json_not_found() {
    let (status, headers, body) = send(request(Method::GET, "/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert_eq!(body, br#"{"detail":"Not Found"}"#);
}

#[tokio::test]
async fn wrong_method_is_json_method_not_allowed() {
    let (status, headers, body) = send(request(Method::GET, "/auth/login")).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert_eq!(body, br#"{"detail":"Method Not Allowed"}"#);
}

#[tokio::test]
async fn malformed_json_uses_fastapi_validation_envelope() {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/companies")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{"))
        .unwrap();
    let (status, headers, body) = send(request).await;
    assert!(status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(payload["detail"].is_array());
    assert!(payload["detail"][0]["loc"].is_array());
    assert!(payload["detail"][0]["msg"].is_string());
    assert!(payload["detail"][0]["type"].is_string());
}

// -------------------------------------------------------------------------
// CORS — §0 exact allowlist / methods / headers / credentials
// -------------------------------------------------------------------------

#[tokio::test]
async fn cors_preflight_matches_fastapi_configuration() {
    let request = Request::builder()
        .method(Method::OPTIONS)
        .uri("/auth/login")
        .header(header::ORIGIN, "http://localhost:3000")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            "authorization, content-type, x-openhunt-client, x-filename",
        )
        .body(Body::empty())
        .unwrap();

    let (status, headers, _body) = send(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://localhost:3000"
    );
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");

    let methods = headers[header::ACCESS_CONTROL_ALLOW_METHODS]
        .to_str()
        .unwrap()
        .to_ascii_uppercase();
    for method in ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
        assert!(methods.contains(method), "missing {method} in {methods:?}");
    }
    // Spec excludes HEAD from allow_methods; HEAD is only a simple method.
    assert!(!methods.contains("HEAD"), "unexpected HEAD in {methods:?}");

    let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    for name in [
        "authorization",
        "content-type",
        "x-openhunt-client",
        "x-filename",
    ] {
        assert!(allowed.contains(name), "missing {name} in {allowed:?}");
    }
    assert_eq!(headers[header::ACCESS_CONTROL_MAX_AGE], "600");
}

#[tokio::test]
async fn cors_actual_request_echoes_allowed_origin_only() {
    let request = Request::builder()
        .method(Method::GET)
        .uri("/health")
        .header(header::ORIGIN, "http://localhost:3000")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _body) = send(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://localhost:3000"
    );

    let request = Request::builder()
        .method(Method::GET)
        .uri("/health")
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _body) = send(request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
}

// -------------------------------------------------------------------------
// Security headers — §0
// -------------------------------------------------------------------------

#[tokio::test]
async fn auth_paths_get_cache_control_no_store() {
    // Missing bearer credentials are rejected before the route touches the database.
    let (status, headers, body) = send(request(Method::GET, "/auth/me")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, br#"{"detail":"Valid bearer token required"}"#);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn non_auth_paths_do_not_get_cache_control() {
    let (status, headers, _body) = send(request(Method::GET, "/companies")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get(header::CACHE_CONTROL).is_none());
}

// -------------------------------------------------------------------------
// §9 dead routes stay dead
// -------------------------------------------------------------------------

#[tokio::test]
async fn dead_jobs_routes_are_not_mounted() {
    // `GET /jobs/health` must NOT return the dead handler's 200 {"status":"ok"};
    // it falls into the live `/jobs/{job_id}` pattern (non-int id).
    let (status, _headers, body) = send(request(Method::GET, "/jobs/health")).await;
    assert_ne!(status, StatusCode::OK);
    assert_ne!(body, br#"{"status":"ok"}"#);

    // `POST /jobs/score` has no POST route.
    let (status, _headers, _body) = send(request(Method::POST, "/jobs/score")).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

// -------------------------------------------------------------------------
// Live route table: every §12 endpoint must exist with the right method.
// -------------------------------------------------------------------------

#[tokio::test]
async fn all_thirty_four_live_endpoints_are_mounted() {
    let cases: &[(Method, &str, &str)] = &[
        // 1-9 auth
        (Method::POST, "/auth/signup", "{}"),
        (Method::POST, "/auth/login", "{}"),
        (Method::POST, "/auth/refresh", ""),
        (Method::POST, "/auth/logout", ""),
        (Method::POST, "/auth/logout-all", ""),
        (Method::GET, "/auth/me", ""),
        (Method::POST, "/auth/onboarding/complete", ""),
        (Method::POST, "/auth/change-password", "{}"),
        (Method::DELETE, "/auth/account", "{}"),
        // 10-11 companies
        (Method::GET, "/companies", ""),
        (Method::POST, "/companies", "{}"),
        // 12-15 cv
        (Method::PUT, "/profile/cv", "cv bytes"),
        (Method::GET, "/profile/cv", ""),
        (Method::GET, "/profile/cv/download", ""),
        (Method::DELETE, "/profile/cv", ""),
        // 16-22 dashboard
        (Method::GET, "/roles", ""),
        (Method::GET, "/jobs", ""),
        (Method::GET, "/jobs/1", ""),
        (Method::PATCH, "/jobs/1/status", r#"{"status":"new"}"#),
        (Method::GET, "/profile", ""),
        (Method::PUT, "/profile", "{}"),
        (Method::GET, "/stats", ""),
        // 23 discovery
        (Method::GET, "/discovery", ""),
        // 24-31 integrations
        (Method::GET, "/integrations/gmail", ""),
        (Method::GET, "/integrations/gmail/connect", ""),
        (Method::GET, "/integrations/gmail/callback", ""),
        (Method::GET, "/integrations/gmail/threads", ""),
        (Method::GET, "/integrations/gmail/applications", ""),
        (Method::POST, "/integrations/gmail/threads", "{}"),
        (Method::DELETE, "/integrations/gmail/threads/1", ""),
        (Method::DELETE, "/integrations/gmail", ""),
        // 32-34 drafts
        (Method::GET, "/jobs/1/draft", ""),
        (Method::POST, "/jobs/1/draft?use_ai=true", ""),
        (Method::PUT, "/jobs/1/draft", "{}"),
    ];

    assert_eq!(cases.len(), 34, "§12 has 34 non-health endpoints");

    for (method, uri, body) in cases {
        let request = Request::builder()
            .method(method.clone())
            .uri(*uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (status, _headers, _body) = send(request).await;
        assert_ne!(
            status,
            StatusCode::NOT_FOUND,
            "{method} {uri} is not mounted"
        );
        assert_ne!(
            status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {uri} is mounted with the wrong method"
        );
    }
}
