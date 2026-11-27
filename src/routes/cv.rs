//! `routes/cv.py` — prefix `/profile/cv`, tag `cv` (SPEC_API §3, §12 #12–15).
//!
//! `PUT /profile/cv` is the ONLY raw-body upload (NOT multipart) and the only handler
//! that is `async def` upstream; the filename arrives in `X-Filename` (case-insensitive
//! lookup of `x-filename`). Size cap: [`crate::middleware::CV_MAX_BYTES`] = 3_000_000,
//! enforced by the handler with `413 "The file is too large."`.

use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
    routing::{get, put},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::models::CvDocument;
use crate::services::cv;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        // Axum maps the nested "/" route to "/profile/cv" (and "/profile/cv/").
        .route("/", put(upload_cv).get(show_cv).delete(delete_cv))
        .route("/download", get(download_cv))
}

/// `CvRead.suggestions` — `{"full_name": str|null, "skills": [str]}` (§3.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CvSuggestions {
    pub full_name: Option<String>,
    pub skills: Vec<String>,
}

/// `CvRead` — exact field set/order from §3.1.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CvRead {
    pub filename: String,
    /// `detect_kind` result: `application/pdf`,
    /// `application/vnd.openxmlformats-officedocument.wordprocessingml.document`,
    /// `text/plain; charset=utf-8`.
    pub content_type: String,
    pub size_bytes: i64,
    /// pydantic serializes UTC with a `Z` suffix (§0); see `routes::wire_datetime`.
    #[serde(with = "crate::routes::wire_datetime")]
    pub uploaded_at: DateTime<Utc>,
    /// `len(document.extracted_text)` (post-truncation).
    pub text_characters: i64,
    pub suggestions: CvSuggestions,
}

/// `PUT /profile/cv` — bearer — `200` `CvRead`.
///
/// `_body` is the raw file (do not buffer it blindly: stream and abort once
/// `CV_MAX_BYTES` is exceeded, §3.1 `_read_limited_body`). `_headers` carries
/// `X-Filename` (`headers.get("x-filename")`).
async fn upload_cv(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<CvRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let max_bytes = state.settings.cv_max_bytes;
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > max_bytes)
    {
        return Err(AppError::file_too_large());
    }

    let body_bytes = to_bytes(body, max_bytes.saturating_add(1))
        .await
        .map_err(|_| AppError::file_too_large())?;
    if body_bytes.len() > max_bytes {
        return Err(AppError::file_too_large());
    }
    if body_bytes.is_empty() {
        return Err(AppError::cv_file_empty());
    }
    let kind = cv::detect_kind(&body_bytes)?;
    let extracted_text = cv::extract_text(kind, &body_bytes)?;
    if extracted_text.trim().chars().count() < 40 {
        return Err(AppError::cv_no_readable_text());
    }

    let filename = safe_filename(
        headers
            .get("x-filename")
            .and_then(|value| value.to_str().ok()),
        kind.extension(),
    );
    let pool = state.require_db()?;
    let document = sqlx::query_as::<_, CvDocument>(
        "INSERT INTO cv_documents \
            (user_id, filename, content_type, size_bytes, data, extracted_text) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (user_id) DO UPDATE SET \
            filename = EXCLUDED.filename, content_type = EXCLUDED.content_type, \
            size_bytes = EXCLUDED.size_bytes, data = EXCLUDED.data, \
            extracted_text = EXCLUDED.extracted_text, uploaded_at = now() \
         RETURNING *",
    )
    .bind(user.id)
    .bind(filename)
    .bind(kind.content_type())
    .bind(i32::try_from(body_bytes.len()).unwrap_or(i32::MAX))
    .bind(body_bytes.as_ref())
    .bind(&extracted_text)
    .fetch_one(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id = user.id, "failed to store CV");
        AppError::internal("failed to store CV")
    })?;
    Ok(Json(cv_read(document)))
}

/// `GET /profile/cv` — bearer — `200` `CvRead | null` (literal JSON `null` when none).
async fn show_cv(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Option<CvRead>>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let document = sqlx::query_as::<_, CvDocument>("SELECT * FROM cv_documents WHERE user_id = $1")
        .bind(user.id)
        .fetch_optional(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, user_id = user.id, "failed to read CV");
            AppError::internal("failed to read CV")
        })?;
    Ok(Json(document.map(cv_read)))
}

/// `GET /profile/cv/download` — bearer — `200` raw bytes / `404 "No CV uploaded"`.
///
/// Required response headers (§3.3):
/// * `Content-Disposition: attachment; filename*=UTF-8''<percent-encoded filename>`
/// * `X-Content-Type-Options: nosniff`
/// * `Cache-Control: private, no-store`
/// * `Content-Type` = the stored content type.
async fn download_cv(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let document = sqlx::query_as::<_, CvDocument>("SELECT * FROM cv_documents WHERE user_id = $1")
        .bind(user.id)
        .fetch_optional(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, user_id = user.id, "failed to read CV for download");
            AppError::internal("failed to read CV")
        })?
        .ok_or_else(AppError::no_cv_uploaded)?;
    let mut response = Response::new(Body::from(document.data));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&document.content_type)
            .map_err(|_| AppError::internal("stored CV has an invalid content type"))?,
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename*=UTF-8''{}",
            percent_encode_filename(&document.filename)
        ))
        .map_err(|_| AppError::internal("stored CV filename is invalid"))?,
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

/// `DELETE /profile/cv` — bearer — always `204` (idempotent).
async fn delete_cv(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    sqlx::query("DELETE FROM cv_documents WHERE user_id = $1")
        .bind(user.id)
        .execute(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, user_id = user.id, "failed to delete CV");
            AppError::internal("failed to delete CV")
        })?;
    Ok(StatusCode::NO_CONTENT)
}

fn cv_read(document: CvDocument) -> CvRead {
    let suggestions = cv::suggest_profile(&document.extracted_text);
    CvRead {
        filename: document.filename,
        content_type: document.content_type,
        size_bytes: i64::from(document.size_bytes),
        uploaded_at: document.uploaded_at,
        text_characters: document.extracted_text.chars().count() as i64,
        suggestions: CvSuggestions {
            full_name: suggestions.full_name,
            skills: suggestions.skills,
        },
    }
}

fn safe_filename(raw: Option<&str>, extension: &str) -> String {
    let decoded = percent_decode(raw.unwrap_or_default());
    let normalized = decoded.replace('\\', "/");
    let name = normalized
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let mut safe = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || "._ -".contains(character) {
                character
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches(|character| character == ' ' || character == '.')
        .chars()
        .take(120)
        .collect::<String>();
    if safe.is_empty() {
        safe = "cv".to_string();
    }
    if !safe.to_lowercase().ends_with(extension) {
        if let Some((stem, _)) = safe.rsplit_once('.') {
            safe = format!("{stem}{extension}");
        } else {
            safe.push_str(extension);
        }
    }
    safe
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &value[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn percent_encode_filename(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}
