//! `routes/dashboard.py` — NO prefix, tag `dashboard` (SPEC_API §5, §12 #16–22).
//!
//! Live routes: `/roles`, `/jobs`, `/jobs/{job_id}`, `/jobs/{job_id}/status`,
//! `/profile`, `/stats`. All bearer-protected.
//!
//! Scoring (§5.9) is deterministic and pure — later agents own it. This module owns the
//! wire shapes so the JSON bytes cannot drift.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::error::AppError;
use crate::models::{ApplicationStatusPayload, Job};
use crate::services::{roles, scoring};
use crate::state::AppState;

const RANKED_JOBS_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_RANKED_JOBS_CACHE_ENTRIES: usize = 8;

struct RankedJob {
    row: JobListRow,
    score: i32,
    reasons: Vec<String>,
}

struct CachedRankedJobs {
    cached_at: Instant,
    jobs: Arc<Vec<RankedJob>>,
}

static RANKED_JOBS_CACHE: LazyLock<Mutex<HashMap<i32, CachedRankedJobs>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_ranked_jobs(user_id: i32, now: Instant) -> Option<Arc<Vec<RankedJob>>> {
    let mut cache = RANKED_JOBS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|_, entry| now.saturating_duration_since(entry.cached_at) < RANKED_JOBS_CACHE_TTL);
    cache.get(&user_id).map(|entry| Arc::clone(&entry.jobs))
}

fn cache_ranked_jobs(user_id: i32, jobs: Arc<Vec<RankedJob>>, now: Instant) {
    let mut cache = RANKED_JOBS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|_, entry| now.saturating_duration_since(entry.cached_at) < RANKED_JOBS_CACHE_TTL);
    if !cache.contains_key(&user_id) && cache.len() >= MAX_RANKED_JOBS_CACHE_ENTRIES {
        if let Some(oldest_user_id) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.cached_at)
            .map(|(cached_user_id, _)| *cached_user_id)
        {
            cache.remove(&oldest_user_id);
        }
    }
    cache.insert(
        user_id,
        CachedRankedJobs {
            cached_at: now,
            jobs,
        },
    );
}

fn invalidate_ranked_jobs(user_id: i32) {
    RANKED_JOBS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&user_id);
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/roles", get(list_roles))
        .route("/jobs", get(list_jobs))
        .route("/jobs/{job_id}", get(job_detail))
        .route("/jobs/{job_id}/status", patch(update_status))
        .route("/profile", get(get_profile).put(put_profile))
        .route("/stats", get(stats))
}

// ---------------------------------------------------------------------------
// Shared enum (§5.0) — exact lowercase wire values.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApplicationStatus {
    New,
    Shortlisted,
    Drafted,
    Applied,
    Replied,
    Interview,
    Rejected,
    Offer,
    Skipped,
}

impl ApplicationStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Shortlisted => "shortlisted",
            Self::Drafted => "drafted",
            Self::Applied => "applied",
            Self::Replied => "replied",
            Self::Interview => "interview",
            Self::Rejected => "rejected",
            Self::Offer => "offer",
            Self::Skipped => "skipped",
        }
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("shortlisted") => Self::Shortlisted,
            Some("drafted") => Self::Drafted,
            Some("applied") => Self::Applied,
            Some("replied") => Self::Replied,
            Some("interview") => Self::Interview,
            Some("rejected") => Self::Rejected,
            Some("offer") => Self::Offer,
            Some("skipped") => Self::Skipped,
            _ => Self::New,
        }
    }
}
// ---------------------------------------------------------------------------
// §5.1 `GET /roles` — 18 fixed families, exact order from `catalog()`.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleFamilyRead {
    pub key: String,
    pub label: String,
}

// ---------------------------------------------------------------------------
// §5.2 / §5.8 `GET /jobs` and shared dashboard shape.
// ---------------------------------------------------------------------------

/// Query params, exact names (§5.2). Bounds are enforced by the handler:
/// `limit` 1..=500, `offset` >= 0; booleans use FastAPI parsing (`routes::fastapi_bool`).
#[derive(Debug, Clone, Deserialize)]
pub struct JobsQuery {
    pub source: Option<String>,
    pub company_id: Option<i64>,
    pub seniority: Option<String>,
    #[serde(default, deserialize_with = "crate::routes::fastapi_bool::deserialize")]
    pub new_today: bool,
    pub status: Option<ApplicationStatus>,
    #[serde(default, deserialize_with = "crate::routes::fastapi_bool::deserialize")]
    pub tracked: bool,
    #[serde(default, deserialize_with = "crate::routes::fastapi_bool::deserialize")]
    pub include_excluded: bool,
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: i64,
}

/// `JobDashboardRead` — field order from §5.2/§5.8. `description` is ALWAYS `null`
/// in the list endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobDashboardRead {
    pub id: i64,
    pub title: String,
    pub source: String,
    pub url: String,
    pub company: Option<String>,
    pub company_id: Option<i64>,
    pub location: Option<String>,
    pub seniority: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    #[serde(with = "crate::routes::wire_datetime::option")]
    pub posted_at: Option<DateTime<Utc>>,
    #[serde(with = "crate::routes::wire_datetime")]
    pub first_seen_at: DateTime<Utc>,
    pub score: i64,
    pub score_reasons: Vec<String>,
    pub status: ApplicationStatus,
}

/// `JobDetailRead` = `JobDashboardRead` + `employment_type` + `salary_text` (§5.3).
/// Field order in JSON: id, title, source, url, company, company_id, location,
/// seniority, description, tags, posted_at, first_seen_at, score, score_reasons,
/// status, employment_type, salary_text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobDetailRead {
    pub id: i64,
    pub title: String,
    pub source: String,
    pub url: String,
    pub company: Option<String>,
    pub company_id: Option<i64>,
    pub location: Option<String>,
    pub seniority: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    #[serde(with = "crate::routes::wire_datetime::option")]
    pub posted_at: Option<DateTime<Utc>>,
    #[serde(with = "crate::routes::wire_datetime")]
    pub first_seen_at: DateTime<Utc>,
    pub score: i64,
    pub score_reasons: Vec<String>,
    pub status: ApplicationStatus,
    pub employment_type: Option<String>,
    pub salary_text: Option<String>,
}

/// `PATCH /jobs/{job_id}/status` body (§5.4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplicationStatusUpdate {
    pub status: ApplicationStatus,
}

// ---------------------------------------------------------------------------
// §5.5 / §5.6 profile shapes.
// ---------------------------------------------------------------------------

/// `ProfileProject` (§5.6). `description`/`url` default to `""`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileProject {
    /// `min_length=1, max_length=200`.
    pub name: String,
    /// default `""`, `max_length=600`.
    #[serde(default)]
    pub description: String,
    /// default `""`, `max_length=2048`.
    #[serde(default)]
    pub url: String,
}

/// `ProfileRead` (§5.5) — exact key set and defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileRead {
    pub skills: Vec<String>,
    pub target_roles: Vec<String>,
    pub seniority: Option<String>,
    pub years_experience: Option<i32>,
    pub country: Option<String>,
    pub timezones: Vec<String>,
    pub work_authorizations: Vec<String>,
    pub allowed_seniority: Vec<String>,
    pub custom_title_keywords: Vec<String>,
    pub full_name: Option<String>,
    pub headline: Option<String>,
    pub summary: Option<String>,
    pub projects: Vec<ProfileProject>,
}

/// Sentinel for optional profile updates: omitted values keep stored preferences.
///
/// * absent        -> [`MaybeField::Missing`] (keep stored value)
/// * `null`        -> [`MaybeField::Null`]    (store `null`)
/// * scalar/list   -> [`MaybeField::Value`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaybeField<T> {
    Missing,
    Null,
    Value(T),
}

impl<T> Default for MaybeField<T> {
    fn default() -> Self {
        Self::Missing
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MaybeField<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => MaybeField::Value(value),
            None => MaybeField::Null,
        })
    }
}

/// `ProfileUpdate` (§5.6). List caps: skills 100, target_roles 30, timezones 30,
/// work_authorizations 30, allowed_seniority 10, custom_title_keywords 20, projects 10.
/// years_experience 0..=80; `full_name` <=200, `headline` <=300, `summary` <=1200.
#[derive(Debug, Clone, Deserialize)]
pub struct ProfileUpdate {
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub target_roles: Vec<String>,
    #[serde(default)]
    pub seniority: Option<String>,
    /// Partial update: omitted -> keep; explicit null -> clear.
    #[serde(default)]
    pub years_experience: MaybeField<i32>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub timezones: Vec<String>,
    #[serde(default)]
    pub work_authorizations: Vec<String>,
    #[serde(default)]
    pub allowed_seniority: Vec<String>,
    #[serde(default)]
    pub custom_title_keywords: Vec<String>,
    /// Partial update: omitted -> keep; explicit null -> null.
    #[serde(default)]
    pub full_name: MaybeField<String>,
    #[serde(default)]
    pub headline: MaybeField<String>,
    #[serde(default)]
    pub summary: MaybeField<String>,
    #[serde(default)]
    pub projects: MaybeField<Vec<ProfileProject>>,
}

// ---------------------------------------------------------------------------
// §5.7 `GET /stats`.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceStats {
    pub source: String,
    pub jobs_found: i64,
    pub applied: i64,
    pub replies: i64,
    pub interviews: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardStats {
    pub jobs_found: i64,
    pub applied: i64,
    pub replies: i64,
    pub interviews: i64,
    pub by_source: Vec<SourceStats>,
}

// ---------------------------------------------------------------------------
// Handlers — LIVE endpoints.
// ---------------------------------------------------------------------------

/// `GET /roles` — bearer — `200` `[{"key", "label"}]`, 18 entries in catalog order.
async fn list_roles(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RoleFamilyRead>>, AppError> {
    crate::security::current_user(&state, &headers).await?;
    Ok(Json(
        roles::catalog()
            .into_iter()
            .map(|(key, label)| RoleFamilyRead {
                key: key.to_string(),
                label: label.to_string(),
            })
            .collect(),
    ))
}

/// `GET /jobs` — bearer — `200` `list[JobDashboardRead]`.
///
/// Response headers (exact names, §5.2):
/// * `X-Total-Count: <len(ranked)>`
/// * `X-Excluded-Count: <excluded_count>`
///
/// The handler will need to return `Response` instead of `Json<Vec<_>>` to set them.
async fn list_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<JobsQuery>,
) -> Result<Response, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    if query.limit.is_some_and(|limit| !(1..=500).contains(&limit)) || query.offset < 0 {
        return Err(AppError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 500 and offset must be non-negative",
        ));
    }
    let pool = state.require_db()?;
    let ranked_jobs = ranked_jobs_for_user(pool, user.id).await?;
    let today = Utc::now().date_naive();
    let (ranked, excluded_count) = filter_ranked_jobs(&ranked_jobs, &query, today);
    let total_count = ranked.len();
    let limit = query.limit.unwrap_or(if query.tracked { 500 } else { 50 }) as usize;
    let items = ranked
        .into_iter()
        .skip(query.offset as usize)
        .take(limit)
        .map(|job| JobDashboardRead {
            id: i64::from(job.row.id),
            title: job.row.title.clone(),
            source: job.row.source.clone(),
            url: job.row.url.clone(),
            company: job.row.company_name.clone(),
            company_id: job.row.company_id.map(i64::from),
            location: job.row.location_text.clone(),
            seniority: job.row.seniority.clone(),
            description: None,
            tags: job.row.tags.clone(),
            posted_at: job.row.posted_at.clone(),
            first_seen_at: job.row.first_seen_at.clone(),
            score: i64::from(job.score),
            score_reasons: job.reasons.clone(),
            status: ApplicationStatus::parse(job.row.application_status.as_deref()),
        })
        .collect::<Vec<_>>();
    let mut response = (StatusCode::OK, Json(items)).into_response();
    response.headers_mut().insert(
        "x-total-count",
        HeaderValue::from_str(&total_count.to_string())
            .map_err(|_| AppError::internal("invalid total count header"))?,
    );
    response.headers_mut().insert(
        "x-excluded-count",
        HeaderValue::from_str(&excluded_count.to_string())
            .map_err(|_| AppError::internal("invalid excluded count header"))?,
    );
    Ok(response)
}

/// `GET /jobs/{job_id}` — bearer — `200` `JobDetailRead` / `404 "Job not found"`.
/// No `is_active` filter; may write recomputed signals back to the DB.
async fn job_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<i64>,
) -> Result<Json<JobDetailRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let row = sqlx::query_as::<_, JobDetailRow>(
        "SELECT j.*, c.name AS company_name, a.status::text AS application_status \
         FROM jobs j LEFT JOIN companies c ON c.id = j.company_id \
         LEFT JOIN applications a ON a.job_id = j.id AND a.user_id = $2 \
         WHERE j.id = $1",
    )
    .bind(i32::try_from(job_id).map_err(|_| AppError::job_not_found())?)
    .bind(user.id)
    .fetch_optional(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, job_id, "failed to query job detail");
        AppError::internal("failed to query job")
    })?
    .ok_or_else(AppError::job_not_found)?;

    let stored_signals = row
        .job
        .signals
        .as_ref()
        .and_then(|signals| serde_json::to_value(signals).ok());
    let signals = current_signals(
        stored_signals.clone(),
        Some(&row.job.title),
        row.job.location_text.as_deref(),
        row.job.description.as_deref(),
    );
    if stored_signals
        .as_ref()
        .and_then(|value| value.get("v"))
        .and_then(Value::as_u64)
        != Some(scoring::SIGNALS_VERSION as u64)
    {
        let encoded = serde_json::to_value(&signals)
            .map_err(|_| AppError::internal("failed to serialize job signals"))?;
        sqlx::query("UPDATE jobs SET signals = $1 WHERE id = $2")
            .bind(encoded)
            .bind(row.job.id)
            .execute(pool)
            .await
            .map_err(|error| {
                tracing::error!(%error, job_id, "failed to persist job signals");
                AppError::internal("failed to update job signals")
            })?;
    }
    let profile = load_profile(pool, user.id).await?;
    let score_profile = scoring_profile(profile.as_ref());
    let (score, reasons) = score_job_entity(&row.job, &score_profile, Some(&signals));
    Ok(Json(JobDetailRead {
        id: i64::from(row.job.id),
        title: row.job.title,
        source: row.job.source,
        url: row.job.url,
        company: row.company_name,
        company_id: row.job.company_id.map(i64::from),
        location: row.job.location_text,
        seniority: row.job.seniority,
        description: row.job.description,
        tags: row.job.tags,
        posted_at: row.job.posted_at,
        first_seen_at: row.job.first_seen_at,
        score: i64::from(score),
        score_reasons: reasons,
        status: ApplicationStatus::parse(row.application_status.as_deref()),
        employment_type: row.job.employment_type,
        salary_text: row.job.salary_text,
    }))
}

/// `PATCH /jobs/{job_id}/status` — bearer — `200` `JobDashboardRead` / `404`.
async fn update_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<i64>,
    Json(payload): Json<ApplicationStatusUpdate>,
) -> Result<Json<JobDashboardRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let mut job = sqlx::query_as::<_, Job>("SELECT * FROM jobs WHERE id = $1")
        .bind(i32::try_from(job_id).map_err(|_| AppError::job_not_found())?)
        .fetch_optional(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, job_id, "failed to query job for status update");
            AppError::internal("failed to query job")
        })?
        .ok_or_else(AppError::job_not_found)?;

    let mut transaction = pool.begin().await.map_err(|error| {
        tracing::error!(%error, job_id, user_id = user.id, "failed to begin status update");
        AppError::internal("failed to update application status")
    })?;
    let prior = sqlx::query_as::<_, ApplicationRow>(
        "SELECT id, status::text AS status, applied_at FROM applications \
         WHERE job_id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(job.id)
    .bind(user.id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|error| {
        tracing::error!(%error, job_id, user_id = user.id, "failed to query application");
        AppError::internal("failed to update application status")
    })?;
    let old_status = prior.as_ref().map(|application| application.status.clone());
    let applied_at = if payload.status == ApplicationStatus::Applied {
        prior
            .as_ref()
            .and_then(|application| application.applied_at)
            .or_else(|| Some(Utc::now()))
    } else {
        prior
            .as_ref()
            .and_then(|application| application.applied_at)
    };
    if let Some(application) = &prior {
        sqlx::query(
            "UPDATE applications SET status = $1::application_status, applied_at = $2 WHERE id = $3",
        )
        .bind(payload.status.as_str())
        .bind(applied_at)
        .bind(application.id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            tracing::error!(%error, job_id, "failed to update application status");
            AppError::internal("failed to update application status")
        })?;
    } else {
        sqlx::query(
            "INSERT INTO applications (user_id, job_id, status, applied_at) \
             VALUES ($1, $2, $3::application_status, $4)",
        )
        .bind(user.id)
        .bind(job.id)
        .bind(payload.status.as_str())
        .bind(applied_at)
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            tracing::error!(%error, job_id, "failed to create application status");
            AppError::internal("failed to update application status")
        })?;
    }

    if state.settings.telegram_configured()
        && old_status.as_deref() != Some(payload.status.as_str())
    {
        let company = if let Some(company_id) = job.company_id {
            sqlx::query_scalar::<_, String>("SELECT name FROM companies WHERE id = $1")
                .bind(company_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(|error| {
                    tracing::error!(%error, company_id, "failed to read company for notification");
                    AppError::internal("failed to update application status")
                })?
                .unwrap_or_else(|| "Company".into())
        } else {
            "Company".into()
        };
        let payload = ApplicationStatusPayload {
            title: job.title.clone(),
            company,
            url: job.url.clone(),
            old_status: old_status.unwrap_or_else(|| "not tracked".into()),
            new_status: payload.status.as_str().to_string(),
        };
        sqlx::query(
            "INSERT INTO notification_outbox (user_id, event_type, payload) \
             VALUES ($1, 'application_status', $2)",
        )
        .bind(user.id)
        .bind(
            serde_json::to_value(payload)
                .map_err(|_| AppError::internal("failed to serialize application notification"))?,
        )
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            tracing::error!(%error, user_id = user.id, "failed to enqueue status notification");
            AppError::internal("failed to update application status")
        })?;
    }
    transaction.commit().await.map_err(|error| {
        tracing::error!(%error, job_id, user_id = user.id, "failed to commit status update");
        AppError::internal("failed to update application status")
    })?;
    invalidate_ranked_jobs(user.id);
    let company_name = if let Some(company_id) = job.company_id {
        sqlx::query_scalar::<_, String>("SELECT name FROM companies WHERE id = $1")
            .bind(company_id)
            .fetch_optional(pool)
            .await
            .map_err(|error| {
                tracing::error!(%error, company_id, "failed to read company");
                AppError::internal("failed to query company")
            })?
    } else {
        None
    };
    let profile = load_profile(pool, user.id).await?;
    let score_profile = scoring_profile(profile.as_ref());
    let signals_value = job
        .signals
        .as_ref()
        .and_then(|signals| serde_json::to_value(signals).ok());
    let signals = current_signals(
        signals_value.clone(),
        Some(&job.title),
        job.location_text.as_deref(),
        job.description.as_deref(),
    );
    if signals_value
        .as_ref()
        .and_then(|value| value.get("v"))
        .and_then(Value::as_u64)
        != Some(scoring::SIGNALS_VERSION as u64)
    {
        let encoded = serde_json::to_value(&signals)
            .map_err(|_| AppError::internal("failed to serialize job signals"))?;
        sqlx::query("UPDATE jobs SET signals = $1 WHERE id = $2")
            .bind(encoded)
            .bind(job.id)
            .execute(pool)
            .await
            .map_err(|error| {
                tracing::error!(%error, job_id, "failed to persist job signals");
                AppError::internal("failed to update job signals")
            })?;
        job.signals = Some(
            serde_json::from_value(
                serde_json::to_value(&signals)
                    .map_err(|_| AppError::internal("failed to serialize job signals"))?,
            )
            .map_err(|_| AppError::internal("failed to decode job signals"))?,
        );
    }
    let (score, reasons) = score_job_entity(&job, &score_profile, Some(&signals));
    Ok(Json(job_dashboard_read(
        job,
        company_name,
        payload.status,
        score,
        reasons,
    )))
}

/// `GET /profile` — bearer — `200` `ProfileRead` (defaults when no row).
async fn get_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ProfileRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let profile = load_profile(state.require_db()?, user.id).await?;
    Ok(Json(profile_read(profile.as_ref())))
}

/// `PUT /profile` — bearer — `200` `ProfileRead` (upsert; partial update rules §5.6).
async fn put_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ProfileUpdate>,
) -> Result<Json<ProfileRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    validate_profile(&payload)?;
    let pool = state.require_db()?;
    let mut existing = load_profile(pool, user.id).await?;
    let preferences = existing
        .as_mut()
        .map(|record| record.preferences.take())
        .unwrap_or_else(|| json!({}));

    let (target_roles, legacy_text) = roles::split_role_values(&payload.target_roles);
    let mut keywords = Vec::new();
    for item in payload
        .custom_title_keywords
        .iter()
        .chain(legacy_text.iter())
    {
        let cleaned: String = item.trim().chars().take(60).collect();
        if !cleaned.is_empty()
            && !keywords
                .iter()
                .any(|previous: &String| previous.eq_ignore_ascii_case(&cleaned))
        {
            keywords.push(cleaned);
        }
    }
    let mut preferences = if preferences.is_object() {
        preferences
    } else {
        json!({})
    };
    let map = preferences
        .as_object_mut()
        .ok_or_else(|| AppError::internal("profile preferences are not an object"))?;
    map.insert("country".into(), json!(&payload.country));
    map.insert("timezones".into(), json!(&payload.timezones));
    map.insert(
        "work_authorizations".into(),
        json!(&payload.work_authorizations),
    );
    map.insert(
        "allowed_seniority".into(),
        json!(&payload.allowed_seniority),
    );
    map.insert("custom_title_keywords".into(), json!(keywords));
    match payload.years_experience {
        MaybeField::Missing => {}
        MaybeField::Null => {
            map.insert("years_experience".into(), Value::Null);
        }
        MaybeField::Value(value) => {
            map.insert("years_experience".into(), json!(value));
        }
    }
    set_optional_preference(map, "full_name", payload.full_name);
    set_optional_preference(map, "headline", payload.headline);
    set_optional_preference(map, "summary", payload.summary);
    match payload.projects {
        MaybeField::Value(projects) => {
            map.insert(
                "projects".into(),
                serde_json::to_value(projects)
                    .map_err(|_| AppError::internal("failed to serialize profile projects"))?,
            );
        }
        MaybeField::Null => {
            return Err(AppError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "projects must be a list",
            ));
        }
        MaybeField::Missing => {}
    }

    let profile_json = serde_json::to_value(&preferences)
        .map_err(|_| AppError::internal("failed to serialize profile preferences"))?;
    let updated = sqlx::query_as::<_, ProfileRow>(
        "INSERT INTO profile (user_id, skills, target_roles, seniority, preferences) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (user_id) DO UPDATE SET skills = EXCLUDED.skills, \
         target_roles = EXCLUDED.target_roles, seniority = EXCLUDED.seniority, \
         preferences = EXCLUDED.preferences \
         RETURNING skills, target_roles, seniority, preferences",
    )
    .bind(user.id)
    .bind(payload.skills)
    .bind(target_roles)
    .bind(payload.seniority)
    .bind(profile_json)
    .fetch_one(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id = user.id, "failed to update profile");
        AppError::internal("failed to update profile")
    })?;
    invalidate_ranked_jobs(user.id);
    Ok(Json(profile_read(Some(&updated))))
}

/// `GET /stats` — bearer — `200` `DashboardStats`.
async fn stats(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DashboardStats>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let rows = sqlx::query_as::<_, StatsRow>(
        "SELECT j.source, COUNT(*)::BIGINT AS jobs_found, \
         COUNT(*) FILTER (WHERE a.status::text IN ('applied','replied','interview','offer'))::BIGINT AS applied, \
         COUNT(*) FILTER (WHERE a.status::text IN ('replied','interview','offer'))::BIGINT AS replies, \
         COUNT(*) FILTER (WHERE a.status::text IN ('interview','offer'))::BIGINT AS interviews \
         FROM jobs j LEFT JOIN applications a ON a.job_id = j.id AND a.user_id = $1 \
         WHERE j.is_active = TRUE GROUP BY j.source ORDER BY j.source",
    )
    .bind(user.id)
    .fetch_all(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id = user.id, "failed to load dashboard stats");
        AppError::internal("failed to load dashboard stats")
    })?;
    let by_source = rows
        .into_iter()
        .map(|row| SourceStats {
            source: row.source,
            jobs_found: row.jobs_found,
            applied: row.applied,
            replies: row.replies,
            interviews: row.interviews,
        })
        .collect::<Vec<_>>();
    Ok(Json(DashboardStats {
        jobs_found: by_source.iter().map(|row| row.jobs_found).sum(),
        applied: by_source.iter().map(|row| row.applied).sum(),
        replies: by_source.iter().map(|row| row.replies).sum(),
        interviews: by_source.iter().map(|row| row.interviews).sum(),
        by_source,
    }))
}

#[derive(Debug, Clone, FromRow)]
struct ProfileRow {
    skills: Vec<String>,
    target_roles: Vec<String>,
    seniority: Option<String>,
    preferences: Value,
}

#[derive(Debug, FromRow)]
struct JobListRow {
    id: i32,
    title: String,
    source: String,
    url: String,
    company_id: Option<i32>,
    location_text: Option<String>,
    seniority: Option<String>,
    tags: Vec<String>,
    posted_at: Option<DateTime<Utc>>,
    first_seen_at: DateTime<Utc>,
    signals: Option<Value>,
    company_name: Option<String>,
    application_status: Option<String>,
}

#[derive(Debug, FromRow)]
struct StaleSignalRow {
    id: i32,
    title: String,
    location_text: Option<String>,
    description: Option<String>,
}

#[derive(Debug, FromRow)]
struct JobDetailRow {
    #[sqlx(flatten)]
    job: Job,
    company_name: Option<String>,
    application_status: Option<String>,
}

#[derive(Debug, FromRow)]
struct ApplicationRow {
    id: i32,
    status: String,
    applied_at: Option<DateTime<Utc>>,
}

#[derive(Debug, FromRow)]
struct StatsRow {
    source: String,
    jobs_found: i64,
    applied: i64,
    replies: i64,
    interviews: i64,
}

async fn ranked_jobs_for_user(
    pool: &sqlx::PgPool,
    user_id: i32,
) -> Result<Arc<Vec<RankedJob>>, AppError> {
    if let Some(jobs) = cached_ranked_jobs(user_id, Instant::now()) {
        return Ok(jobs);
    }

    let profile = load_profile(pool, user_id).await?;
    let scoring_profile = scoring_profile(profile.as_ref());
    let mut rows = sqlx::query_as::<_, JobListRow>(
        "SELECT j.id, j.title, j.source, j.url, j.company_id, j.location_text, j.seniority, \
                j.tags, j.posted_at, j.first_seen_at, j.signals, c.name AS company_name, \
                a.status::text AS application_status \
         FROM jobs j \
         LEFT JOIN companies c ON c.id = j.company_id \
         LEFT JOIN applications a ON a.job_id = j.id AND a.user_id = $1 \
         WHERE j.is_active = TRUE ORDER BY j.id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id, "failed to query dashboard jobs");
        AppError::internal("failed to query jobs")
    })?;
    refresh_stale_signals(pool, &mut rows).await?;

    let mut ranked = rows
        .into_iter()
        .map(|row| {
            let (score, reasons) = score_list_row(&row, &scoring_profile);
            RankedJob {
                row,
                score,
                reasons,
            }
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.row.first_seen_at.cmp(&left.row.first_seen_at))
    });

    let ranked = Arc::new(ranked);
    cache_ranked_jobs(user_id, Arc::clone(&ranked), Instant::now());
    Ok(ranked)
}

fn filter_ranked_jobs<'a>(
    jobs: &'a [RankedJob],
    query: &JobsQuery,
    today: chrono::NaiveDate,
) -> (Vec<&'a RankedJob>, usize) {
    let mut filtered = Vec::new();
    let mut excluded_count = 0usize;
    for job in jobs {
        let row = &job.row;
        if query
            .source
            .as_ref()
            .is_some_and(|source| source != &row.source)
            || query
                .company_id
                .is_some_and(|company| Some(company) != row.company_id.map(i64::from))
            || query.seniority.as_ref().is_some_and(|seniority| {
                row.seniority.as_deref().unwrap_or("").to_lowercase() != seniority.to_lowercase()
            })
            || (query.new_today && row.first_seen_at.date_naive() < today)
            || (query.tracked && row.application_status.is_none())
            || query
                .status
                .is_some_and(|status| row.application_status.as_deref() != Some(status.as_str()))
        {
            continue;
        }
        if job.score == 0 {
            excluded_count += 1;
        }
        if query.include_excluded || query.tracked || job.score > 0 {
            filtered.push(job);
        }
    }
    (filtered, excluded_count)
}

async fn load_profile(pool: &sqlx::PgPool, user_id: i32) -> Result<Option<ProfileRow>, AppError> {
    sqlx::query_as::<_, ProfileRow>(
        "SELECT skills, target_roles, seniority, preferences FROM profile WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id, "failed to load profile");
        AppError::internal("failed to load profile")
    })
}

fn profile_read(record: Option<&ProfileRow>) -> ProfileRead {
    let empty = Value::Null;
    let preferences = record.map(|row| &row.preferences).unwrap_or(&empty);
    let get_string = |key: &str| {
        preferences
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let get_strings = |key: &str| {
        preferences
            .get(key)
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let years_experience = preferences
        .get("years_experience")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok());
    let projects = preferences
        .get("projects")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_string();
                    Some(ProfileProject {
                        name,
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        url: item
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    ProfileRead {
        skills: record.map(|row| row.skills.clone()).unwrap_or_default(),
        target_roles: record
            .map(|row| row.target_roles.clone())
            .unwrap_or_default(),
        seniority: record.and_then(|row| row.seniority.clone()),
        years_experience,
        country: get_string("country"),
        timezones: get_strings("timezones"),
        work_authorizations: get_strings("work_authorizations"),
        allowed_seniority: get_strings("allowed_seniority"),
        custom_title_keywords: get_strings("custom_title_keywords"),
        full_name: get_string("full_name"),
        headline: get_string("headline"),
        summary: get_string("summary"),
        projects,
    }
}

fn scoring_profile(record: Option<&ProfileRow>) -> scoring::Profile {
    let profile = profile_read(record);
    scoring::Profile {
        preferred_roles: profile.target_roles,
        custom_title_keywords: profile.custom_title_keywords,
        tech_stack: profile
            .skills
            .into_iter()
            .map(|skill| skill.to_lowercase())
            .collect::<BTreeSet<_>>(),
        years_experience: profile.years_experience,
        allowed_seniority: profile
            .allowed_seniority
            .into_iter()
            .map(|value| value.to_lowercase())
            .collect(),
        country: profile.country,
        timezones: profile.timezones.into_iter().collect(),
        work_authorizations: profile.work_authorizations.into_iter().collect(),
        ..scoring::Profile::default()
    }
}

fn current_signals(
    stored: Option<Value>,
    title: Option<&str>,
    location: Option<&str>,
    description: Option<&str>,
) -> scoring::Signals {
    if let Some(value) = stored
        .as_ref()
        .filter(|value| scoring::signals_are_current(value))
    {
        if let Ok(signals) = serde_json::from_value(value.clone()) {
            return signals;
        }
    }

    let mut signals = scoring::extract_signals(title, location, description);
    if description.map_or(true, str::is_empty) {
        if let Some(value) = stored {
            if let Ok(legacy) = serde_json::from_value::<scoring::Signals>(value) {
                if legacy.v == 1 {
                    signals.country = legacy.country;
                    signals.tz = legacy.tz;
                    signals.auth = legacy.auth;
                    signals.terms = legacy.terms;
                }
            }
        }
    }
    signals
}

fn score_list_row(row: &JobListRow, profile: &scoring::Profile) -> (i32, Vec<String>) {
    let signals = row
        .signals
        .as_ref()
        .filter(|value| scoring::signals_are_current(value))
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    scoring::score_job(
        &scoring::JobInput {
            title: Some(&row.title),
            description: None,
            location_text: row.location_text.as_deref(),
            seniority: row.seniority.as_deref(),
            skills: &row.tags,
            signals: signals.as_ref(),
            ..scoring::JobInput::default()
        },
        profile,
    )
}

async fn refresh_stale_signals(
    pool: &sqlx::PgPool,
    rows: &mut [JobListRow],
) -> Result<(), AppError> {
    const BATCH_SIZE: usize = 100;

    let stored_signals: HashMap<i32, Value> = rows
        .iter()
        .filter_map(|row| row.signals.clone().map(|signals| (row.id, signals)))
        .collect();
    let stale_ids: Vec<i32> = rows
        .iter()
        .filter(|row| {
            row.signals
                .as_ref()
                .map_or(true, |value| !scoring::signals_are_current(value))
        })
        .map(|row| row.id)
        .collect();
    let mut refreshed = HashMap::new();

    for batch in stale_ids.chunks(BATCH_SIZE) {
        let stale_rows = sqlx::query_as::<_, StaleSignalRow>(
            "SELECT id, title, location_text, description FROM jobs WHERE id = ANY($1)",
        )
        .bind(batch)
        .fetch_all(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to load jobs for signal refresh");
            AppError::internal("failed to refresh job signals")
        })?;

        let mut updates = Vec::with_capacity(stale_rows.len());
        for stale in stale_rows {
            let signals = current_signals(
                stored_signals.get(&stale.id).cloned(),
                Some(&stale.title),
                stale.location_text.as_deref(),
                stale.description.as_deref(),
            );
            let value = serde_json::to_value(signals)
                .map_err(|_| AppError::internal("failed to serialize job signals"))?;
            updates.push(json!({"id": stale.id, "signals": value}));
            refreshed.insert(stale.id, value);
        }

        if !updates.is_empty() {
            let payload = serde_json::to_value(updates)
                .map_err(|_| AppError::internal("failed to serialize job signals"))?;
            sqlx::query(
                "UPDATE jobs AS job SET signals = updates.signals \
                 FROM jsonb_to_recordset($1) AS updates(id INTEGER, signals JSONB) \
                 WHERE job.id = updates.id \
                   AND COALESCE(job.signals->>'v', '') <> $2",
            )
            .bind(sqlx::types::Json(payload))
            .bind(scoring::SIGNALS_VERSION.to_string())
            .execute(pool)
            .await
            .map_err(|error| {
                tracing::error!(%error, "failed to persist refreshed job signals");
                AppError::internal("failed to refresh job signals")
            })?;
        }
    }

    for row in rows {
        if let Some(signals) = refreshed.remove(&row.id) {
            row.signals = Some(signals);
        }
    }
    Ok(())
}

fn score_job_entity(
    job: &Job,
    profile: &scoring::Profile,
    signals: Option<&scoring::Signals>,
) -> (i32, Vec<String>) {
    scoring::score_job(
        &scoring::JobInput {
            title: Some(&job.title),
            description: job.description.as_deref(),
            location_text: job.location_text.as_deref(),
            seniority: job.seniority.as_deref(),
            skills: &job.tags,
            signals,
            ..scoring::JobInput::default()
        },
        profile,
    )
}

fn job_dashboard_read(
    job: Job,
    company_name: Option<String>,
    status: ApplicationStatus,
    score: i32,
    reasons: Vec<String>,
) -> JobDashboardRead {
    JobDashboardRead {
        id: i64::from(job.id),
        title: job.title,
        source: job.source,
        url: job.url,
        company: company_name,
        company_id: job.company_id.map(i64::from),
        location: job.location_text,
        seniority: job.seniority,
        description: None,
        tags: job.tags,
        posted_at: job.posted_at,
        first_seen_at: job.first_seen_at,
        score: i64::from(score),
        score_reasons: reasons,
        status,
    }
}

fn validate_profile(payload: &ProfileUpdate) -> Result<(), AppError> {
    let valid = payload.skills.len() <= 100
        && payload.target_roles.len() <= 30
        && payload.timezones.len() <= 30
        && payload.work_authorizations.len() <= 30
        && payload.allowed_seniority.len() <= 10
        && payload.custom_title_keywords.len() <= 20
        && match &payload.years_experience {
            MaybeField::Value(value) => (0..=80).contains(value),
            MaybeField::Missing | MaybeField::Null => true,
        }
        && string_field_within(&payload.full_name, 200)
        && string_field_within(&payload.headline, 300)
        && string_field_within(&payload.summary, 1200)
        && match &payload.projects {
            MaybeField::Value(projects) => {
                projects.len() <= 10
                    && projects.iter().all(|project| {
                        !project.name.is_empty()
                            && project.name.chars().count() <= 200
                            && project.description.chars().count() <= 600
                            && project.url.chars().count() <= 2048
                    })
            }
            MaybeField::Missing | MaybeField::Null => true,
        };
    if valid {
        Ok(())
    } else {
        Err(AppError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "profile fields exceed their allowed limits",
        ))
    }
}

fn string_field_within(value: &MaybeField<String>, limit: usize) -> bool {
    match value {
        MaybeField::Missing | MaybeField::Null => true,
        MaybeField::Value(value) => value.chars().count() <= limit,
    }
}

fn set_optional_preference(
    preferences: &mut serde_json::Map<String, Value>,
    key: &str,
    value: MaybeField<String>,
) {
    match value {
        MaybeField::Missing => {}
        MaybeField::Null => {
            preferences.insert(key.to_string(), Value::Null);
        }
        MaybeField::Value(value) => {
            preferences.insert(key.to_string(), json!(value));
        }
    }
}

#[cfg(test)]
mod ranked_jobs_tests {
    use super::*;

    fn job(id: i32, score: i32, status: Option<&str>) -> RankedJob {
        RankedJob {
            row: JobListRow {
                id,
                title: format!("Job {id}"),
                source: "greenhouse".into(),
                url: format!("https://example.test/jobs/{id}"),
                company_id: Some(10),
                location_text: None,
                seniority: None,
                tags: Vec::new(),
                posted_at: None,
                first_seen_at: Utc::now(),
                signals: None,
                company_name: Some("Example".into()),
                application_status: status.map(str::to_string),
            },
            score,
            reasons: Vec::new(),
        }
    }

    #[test]
    fn ranked_job_cache_expires_and_can_be_invalidated() {
        let user_id = i32::MIN;
        let now = Instant::now();
        cache_ranked_jobs(user_id, Arc::new(Vec::new()), now);

        assert!(cached_ranked_jobs(
            user_id,
            now + RANKED_JOBS_CACHE_TTL - Duration::from_secs(1)
        )
        .is_some());
        assert!(cached_ranked_jobs(user_id, now + RANKED_JOBS_CACHE_TTL).is_none());

        cache_ranked_jobs(user_id, Arc::new(Vec::new()), Instant::now());
        invalidate_ranked_jobs(user_id);
        assert!(cached_ranked_jobs(user_id, Instant::now()).is_none());
    }

    #[test]
    fn ranked_job_filters_keep_status_and_exclusion_counts() {
        let jobs = vec![
            job(1, 80, None),
            job(2, 0, Some("applied")),
            job(3, 0, Some("skipped")),
        ];
        let query = JobsQuery {
            source: Some("greenhouse".into()),
            company_id: Some(10),
            seniority: None,
            new_today: false,
            status: Some(ApplicationStatus::Applied),
            tracked: true,
            include_excluded: false,
            limit: Some(20),
            offset: 0,
        };

        let (filtered, excluded_count) = filter_ranked_jobs(&jobs, &query, Utc::now().date_naive());

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].row.id, 2);
        assert_eq!(excluded_count, 1);
    }

    #[test]
    fn profile_years_experience_is_optional_and_bounded() {
        let omitted: ProfileUpdate = serde_json::from_value(json!({})).unwrap();
        assert!(matches!(omitted.years_experience, MaybeField::Missing));
        assert!(validate_profile(&omitted).is_ok());

        let cleared: ProfileUpdate =
            serde_json::from_value(json!({"years_experience": null})).unwrap();
        assert!(matches!(cleared.years_experience, MaybeField::Null));
        assert!(validate_profile(&cleared).is_ok());

        for value in [0, 80] {
            let profile: ProfileUpdate =
                serde_json::from_value(json!({"years_experience": value})).unwrap();
            assert!(validate_profile(&profile).is_ok());
        }
        for value in [-1, 81] {
            let profile: ProfileUpdate =
                serde_json::from_value(json!({"years_experience": value})).unwrap();
            assert_eq!(
                validate_profile(&profile).unwrap_err().status,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }

    #[test]
    fn stale_signals_keep_legacy_restrictions_when_description_is_missing() {
        let signals = current_signals(
            Some(json!({
                "v": 1,
                "country": ["Germany"],
                "tz": [],
                "auth": [],
                "terms": ["python"]
            })),
            Some("Backend Engineer"),
            Some("Remote"),
            None,
        );

        assert_eq!(signals.v, scoring::SIGNALS_VERSION);
        assert_eq!(signals.country, vec!["Germany"]);
        assert_eq!(signals.terms, vec!["python"]);
    }
}
