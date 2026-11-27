//! `routes/integrations.py` — prefix `/integrations`, tag `integrations`
//! (SPEC_API §7, §12 #24–31).
//!
//! Gmail notes:
//! * `GET /integrations/gmail/callback` is PUBLIC and never fails; every error becomes a
//!   `303` redirect to `{web_app_url}/account?gmail=error`.
//! * The other thread endpoints require a connection: `409 "Connect a Gmail account first."`
//! * `GET /integrations/gmail/applications` explicitly does NOT require a connection.
//! * `last_message_at` is Gmail `internalDate` in **milliseconds** (int), not a datetime.

use axum::{
    body::Body,
    extract::{Path, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;

use crate::error::AppError;
use crate::routes::dashboard::ApplicationStatus;
use crate::security::decode_access_token;
use crate::services::gmail;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/gmail", get(gmail_status).delete(disconnect_gmail))
        .route("/gmail/connect", get(connect_gmail))
        .route("/gmail/callback", get(gmail_callback))
        .route("/gmail/threads", get(list_threads).post(track_thread))
        .route("/gmail/threads/{tracked_id}", delete(untrack_thread))
        .route("/gmail/applications", get(list_applications))
}

// ---------------------------------------------------------------------------
// §7.1 `GET /integrations/gmail`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GmailStatus {
    pub connected: bool,
    pub gmail_address: Option<String>,
    pub tracked_threads: i64,
    pub oauth_configured: bool,
    pub telegram_alerts_enabled: bool,
}

/// §7.2 `GET /integrations/gmail/connect` success body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizationUrl {
    pub authorization_url: String,
}

/// §7.3 `GET /integrations/gmail/callback` query params — all optional, all capped:
/// `state` <=200, `code` <=4096, `error` <=100.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GmailCallbackQuery {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

impl GmailCallbackQuery {
    fn from_raw_query(raw_query: &str) -> Self {
        let Some(url) = reqwest::Url::parse(&format!("http://localhost/?{raw_query}")).ok() else {
            return Self::default();
        };

        let mut query = Self::default();
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "state" => query.state = Some(value.into_owned()),
                "code" => query.code = Some(value.into_owned()),
                "error" => query.error = Some(value.into_owned()),
                _ => {}
            }
        }
        query
    }
}

/// §7.4 `GET /integrations/gmail/threads` query — `limit` 1..=50, default 25.
#[derive(Debug, Clone, Deserialize)]
pub struct GmailThreadsQuery {
    #[serde(default = "default_threads_limit")]
    pub limit: i64,
}

fn default_threads_limit() -> i64 {
    25
}

/// §7.4 `GmailThreadRead` — `subject` falls back to the literal `"(No subject)"`;
/// `last_message_at` is epoch **milliseconds**.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GmailThreadRead {
    pub thread_id: String,
    pub subject: String,
    pub last_message_at: i64,
    pub tracked: bool,
    pub tracked_id: Option<i64>,
    pub application_id: Option<i64>,
}

/// §7.5 `GmailApplicationRead`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GmailApplicationRead {
    pub id: i64,
    pub job_id: i64,
    pub title: String,
    pub company: Option<String>,
    pub status: ApplicationStatus,
}

/// §7.6 `TrackGmailThreadRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackGmailThreadRequest {
    /// `min_length=1, max_length=255, pattern=^[A-Za-z0-9_-]+$`.
    pub thread_id: String,
    /// `Field(gt=0)`.
    pub application_id: i64,
}

/// §7.6 `TrackedGmailThreadRead`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedGmailThreadRead {
    pub id: i64,
    pub thread_id: String,
    pub application_id: i64,
}

// ---------------------------------------------------------------------------
// Handlers — LIVE endpoints.
// ---------------------------------------------------------------------------

/// Resolve the route-local bearer dependency without changing shared auth middleware.
async fn authenticated_user_id(state: &AppState, headers: &HeaderMap) -> Result<i32, AppError> {
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(AppError::valid_bearer_token_required)?;
    let (scheme, token) = raw
        .split_once(' ')
        .ok_or_else(AppError::valid_bearer_token_required)?;
    if !scheme.eq_ignore_ascii_case("bearer")
        || token.is_empty()
        || token.trim() != token
        || token.chars().any(char::is_whitespace)
    {
        return Err(AppError::valid_bearer_token_required());
    }
    let claims = decode_access_token(&state.settings.secret_key, token)
        .map_err(|_| AppError::valid_bearer_token_required())?;
    let user_id = claims
        .user_id()
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(AppError::valid_bearer_token_required)?;
    let token_version =
        i32::try_from(claims.ver).map_err(|_| AppError::valid_bearer_token_required())?;
    let pool = state.require_db()?;
    let active = sqlx::query(
        "SELECT id FROM users WHERE id = $1 AND is_active = TRUE AND token_version = $2",
    )
    .bind(user_id)
    .bind(token_version)
    .fetch_optional(pool)
    .await
    .map_err(|error| AppError::internal(error.to_string()))?;
    active
        .map(|_| user_id)
        .ok_or_else(AppError::valid_bearer_token_required)
}

/// `GET /integrations/gmail` — bearer — `200` `GmailStatus`.
async fn gmail_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<GmailStatus>, AppError> {
    let user_id = authenticated_user_id(&state, &headers).await?;
    let pool = state.require_db()?;
    let connection = gmail::connection_for_user(pool, user_id)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    let tracked_threads: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tracked_gmail_threads WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await
            .map_err(|error| AppError::internal(error.to_string()))?;
    Ok(Json(GmailStatus {
        connected: connection.is_some(),
        gmail_address: connection.map(|connection| connection.gmail_address),
        tracked_threads,
        oauth_configured: state.settings.gmail_oauth_configured(),
        telegram_alerts_enabled: state.settings.telegram_configured(),
    }))
}

/// `GET /integrations/gmail/connect` — bearer — `200` `{authorization_url}` / `503`.
/// Starts OAuth: placeholder `gmail_address="pending"`, `sha256(state)`, TTL 10 min.
async fn connect_gmail(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AuthorizationUrl>, AppError> {
    let user_id = authenticated_user_id(&state, &headers).await?;
    let authorization_url = gmail::start_oauth(&state, user_id)
        .await
        .map_err(|error| AppError::gmail_service_unavailable(error.to_string()))?;
    Ok(Json(AuthorizationUrl { authorization_url }))
}

/// `GET /integrations/gmail/callback` — **no auth** — `303` redirect, never fails.
/// Redirect target: `{web_app_url}/account?gmail=connected|error`.
async fn gmail_callback(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, AppError> {
    let query = callback_query(raw_query.as_deref().unwrap_or_default());
    let mut success = false;
    if let (Some(oauth_state), Some(code)) = (query.state.as_deref(), query.code.as_deref()) {
        if !oauth_state.is_empty()
            && !code.is_empty()
            && query.error.is_none()
            && oauth_state.len() <= 200
            && code.len() <= 4096
        {
            match gmail::finish_oauth(&state, oauth_state, code).await {
                Ok(()) => success = true,
                Err(error) => tracing::warn!(error = %error, "Gmail OAuth callback failed"),
            }
        }
    }
    let destination = format!(
        "{}/account?gmail={}",
        state.settings.web_app_url.trim_end_matches('/'),
        if success { "connected" } else { "error" }
    );
    let location = HeaderValue::from_str(&destination)
        .unwrap_or_else(|_| HeaderValue::from_static("http://localhost:3000/account?gmail=error"));
    Ok(Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .unwrap_or_else(|_| {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::SEE_OTHER;
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_static("http://localhost:3000/account?gmail=error"),
            );
            response
        }))
}

fn callback_query(raw_query: &str) -> GmailCallbackQuery {
    let Some(url) = query_url(raw_query) else {
        return GmailCallbackQuery::default();
    };
    let mut query = GmailCallbackQuery::default();
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "state" => query.state = Some(value.into_owned()),
            "code" => query.code = Some(value.into_owned()),
            "error" => query.error = Some(value.into_owned()),
            _ => {}
        }
    }
    query
}

/// `GET /integrations/gmail/threads` — bearer — `200` `list[GmailThreadRead]`.
/// `409` when not connected; Gmail failures -> `502` with the GmailError message.
async fn list_threads(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, AppError> {
    let user_id = authenticated_user_id(&state, &headers).await?;
    let query = match threads_query(raw_query.as_deref().unwrap_or_default()) {
        Ok(query) => query,
        Err(response) => return Ok(response),
    };
    if query.limit < 1 {
        return Ok(pydantic_validation(
            "query",
            "limit",
            "Input should be greater than or equal to 1",
            "greater_than_equal",
            json!(query.limit),
            Some(json!({"ge": 1})),
        ));
    }
    if query.limit > 50 {
        return Ok(pydantic_validation(
            "query",
            "limit",
            "Input should be less than or equal to 50",
            "less_than_equal",
            json!(query.limit),
            Some(json!({"le": 50})),
        ));
    }
    let pool = state.require_db()?;
    let mut connection = gmail::connection_for_user(pool, user_id)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?
        .ok_or_else(AppError::gmail_not_connected)?;
    let threads = gmail::recent_sent_threads(&state, &mut connection, query.limit)
        .await
        .map_err(|error| AppError::gmail_bad_gateway(error.to_string()))?;
    let threads = threads
        .into_iter()
        .map(|thread| {
            serde_json::from_value(thread).map_err(|error| AppError::internal(error.to_string()))
        })
        .collect::<Result<Vec<GmailThreadRead>, _>>()?;
    Ok(Json(threads).into_response())
}

/// `GET /integrations/gmail/applications` — bearer — `200` `list[GmailApplicationRead]`.
/// No Gmail-connection check here (§13.11).
async fn list_applications(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<GmailApplicationRead>>, AppError> {
    let user_id = authenticated_user_id(&state, &headers).await?;
    let pool = state.require_db()?;
    let rows = sqlx::query(
        "SELECT a.id AS id, j.id AS job_id, j.title AS title, c.name AS company, \
         a.status::text AS status FROM applications AS a \
         JOIN jobs AS j ON j.id = a.job_id \
         LEFT JOIN companies AS c ON c.id = j.company_id \
         WHERE a.user_id = $1 AND a.status::text = ANY($2) \
         ORDER BY a.applied_at DESC NULLS LAST, j.title ASC LIMIT 200",
    )
    .bind(user_id)
    .bind(["applied", "replied", "interview", "rejected", "offer"].as_slice())
    .fetch_all(pool)
    .await
    .map_err(|error| AppError::internal(error.to_string()))?;
    let mut applications = Vec::with_capacity(rows.len());
    for row in rows {
        let status_text: String = row.get("status");
        let status = serde_json::from_value::<ApplicationStatus>(json!(status_text))
            .map_err(|error| AppError::internal(error.to_string()))?;
        applications.push(GmailApplicationRead {
            id: row.get("id"),
            job_id: row.get("job_id"),
            title: row.get("title"),
            company: row.get("company"),
            status,
        });
    }
    Ok(Json(applications))
}

/// `POST /integrations/gmail/threads` — bearer — `201` `TrackedGmailThreadRead`.
/// Errors: `409`, `422` (application not found / thread not sent by user), `502`.
async fn track_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<TrackGmailThreadRequest>,
) -> Result<Response, AppError> {
    let user_id = authenticated_user_id(&state, &headers).await?;
    if payload.thread_id.is_empty() {
        return Ok(pydantic_validation(
            "body",
            "thread_id",
            "String should have at least 1 character",
            "string_too_short",
            json!(payload.thread_id),
            Some(json!({"min_length": 1})),
        ));
    }
    if payload.thread_id.chars().count() > 255 {
        return Ok(pydantic_validation(
            "body",
            "thread_id",
            "String should have at most 255 characters",
            "string_too_long",
            json!(payload.thread_id),
            Some(json!({"max_length": 255})),
        ));
    }
    if !payload
        .thread_id
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '-')
    {
        return Ok(pydantic_validation(
            "body",
            "thread_id",
            "String should match pattern '^[A-Za-z0-9_-]+$'",
            "string_pattern_mismatch",
            json!(payload.thread_id),
            Some(json!({"pattern": "^[A-Za-z0-9_-]+$"})),
        ));
    }
    if payload.application_id <= 0 {
        return Ok(pydantic_validation(
            "body",
            "application_id",
            "Input should be greater than 0",
            "greater_than",
            json!(payload.application_id),
            Some(json!({"gt": 0})),
        ));
    }
    let pool = state.require_db()?;
    let mut connection = gmail::connection_for_user(pool, user_id)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?
        .ok_or_else(AppError::gmail_not_connected)?;
    let (id, thread_id, application_id) = gmail::track_thread(
        &state,
        &mut connection,
        user_id,
        payload.application_id,
        &payload.thread_id,
    )
    .await
    .map_err(|error| match error.to_string().as_str() {
        "Application not found for this account." => AppError::gmail_application_not_found(),
        "Only a thread containing mail sent from this Gmail account can be tracked." => {
            AppError::gmail_thread_not_sent_by_user()
        }
        _ => AppError::gmail_bad_gateway(error.to_string()),
    })?;
    let response = TrackedGmailThreadRead {
        id: id.into(),
        thread_id,
        application_id: application_id.into(),
    };
    Ok((StatusCode::CREATED, Json(response)).into_response())
}

/// `DELETE /integrations/gmail/threads/{tracked_id}` — bearer — `204`.
/// Missing row or another user's row -> `404 "Tracked Gmail thread not found."`.
async fn untrack_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tracked_id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let user_id = authenticated_user_id(&state, &headers).await?;
    let pool = state.require_db()?;
    let result = sqlx::query("DELETE FROM tracked_gmail_threads WHERE id = $1 AND user_id = $2")
        .bind(i32::try_from(tracked_id).unwrap_or(-1))
        .bind(user_id)
        .execute(pool)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    if result.rows_affected() == 0 {
        return Err(AppError::tracked_thread_not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /integrations/gmail` — bearer — `204`; deletes emails + tracked threads +
/// connection for the user, always succeeds.
async fn disconnect_gmail(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, AppError> {
    let user_id = authenticated_user_id(&state, &headers).await?;
    let pool = state.require_db()?;
    let mut transaction = pool
        .begin()
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    sqlx::query("DELETE FROM emails WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    sqlx::query("DELETE FROM tracked_gmail_threads WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    sqlx::query("DELETE FROM gmail_connections WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    transaction
        .commit()
        .await
        .map_err(|error| AppError::internal(error.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

fn threads_query(raw_query: &str) -> Result<GmailThreadsQuery, Response> {
    let Some(url) = query_url(raw_query) else {
        return Ok(GmailThreadsQuery {
            limit: default_threads_limit(),
        });
    };
    let limit = url
        .query_pairs()
        .filter(|(key, _)| key == "limit")
        .map(|(_, value)| value.into_owned())
        .last();
    match limit {
        None => Ok(GmailThreadsQuery {
            limit: default_threads_limit(),
        }),
        Some(raw) => raw
            .parse::<i64>()
            .map(|limit| GmailThreadsQuery { limit })
            .map_err(|_| {
                pydantic_validation(
                    "query",
                    "limit",
                    "Input should be a valid integer, unable to parse string as an integer",
                    "int_parsing",
                    json!(raw),
                    None,
                )
            }),
    }
}

fn query_url(raw_query: &str) -> Option<reqwest::Url> {
    reqwest::Url::parse(&format!("http://localhost/?{raw_query}")).ok()
}

fn pydantic_validation(
    location: &str,
    field: &str,
    message: &str,
    error_type: &str,
    input: serde_json::Value,
    context: Option<serde_json::Value>,
) -> Response {
    let mut error = json!({
        "loc": [location, field],
        "msg": message,
        "type": error_type,
        "input": input
    });
    if let Some(context) = context {
        error
            .as_object_mut()
            .unwrap()
            .insert("ctx".to_owned(), context);
    }
    let response = Json(json!({ "detail": [error] }));
    (StatusCode::UNPROCESSABLE_ENTITY, response).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_query_decodes_oauth_parameters() {
        let query = callback_query("state=state%2Bvalue&code=abc&error=");
        assert_eq!(query.state.as_deref(), Some("state+value"));
        assert_eq!(query.code.as_deref(), Some("abc"));
        assert_eq!(query.error.as_deref(), Some(""));
    }

    #[test]
    fn threads_query_uses_default_and_fastapi_integer_errors() {
        assert_eq!(threads_query("").unwrap().limit, 25);
        assert_eq!(threads_query("limit=50").unwrap().limit, 50);
        assert_eq!(
            threads_query("limit=nope").unwrap_err().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}
