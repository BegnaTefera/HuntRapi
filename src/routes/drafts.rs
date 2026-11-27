//! `routes/drafts.py` — NO prefix, tag `drafts` (SPEC_API §8, §12 #32–34).
//!
//! `/jobs/{job_id}/draft` overlaps the dashboard mount only by path segment, never by
//! pattern: dashboard owns `/jobs/{job_id}` and `/jobs/{job_id}/status`.
//!
//! §13.6 quirk: `DraftRead.updated_at` is ALWAYS `null` (the upstream `_read()` never
//! populates it). Keep the field serialized as JSON `null`.

use std::collections::BTreeMap;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::error::AppError;
use crate::models::Job;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new().route(
        "/jobs/{job_id}/draft",
        get(show_draft).post(generate_draft).put(update_draft),
    )
}

/// `DraftRead` (§8.1) — field order exact. `answers` comes from `answers["items"]`
/// with stringified keys/values; `generated_by` defaults to `"unknown"`;
/// `warnings` defaults to `[]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftRead {
    pub job_id: i64,
    pub cover_letter: Option<String>,
    pub answers: BTreeMap<String, String>,
    pub generated_by: String,
    pub warnings: Vec<String>,
    /// ALWAYS `null` (§8.1, §13.6). Field exists for wire compatibility only.
    #[serde(with = "crate::routes::wire_datetime::option")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// `POST /jobs/{job_id}/draft?use_ai=` query — bool, default `True` (§8.2).
#[derive(Debug, Clone, Deserialize)]
pub struct GenerateDraftQuery {
    #[serde(
        default = "default_true",
        deserialize_with = "crate::routes::fastapi_bool::deserialize"
    )]
    pub use_ai: bool,
}

fn default_true() -> bool {
    true
}

/// `DraftUpdate` (§8.3) — `cover_letter` <= 20,000 chars; `answers` defaults to `{}`.
#[derive(Debug, Clone, Deserialize)]
pub struct DraftUpdate {
    pub cover_letter: String,
    #[serde(default)]
    pub answers: BTreeMap<String, String>,
}

/// `GET /jobs/{job_id}/draft` — bearer — `200` `DraftRead`.
/// `404 "Job not found"` or `404 "No draft yet for this job"`.
async fn show_draft(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<i64>,
) -> Result<Json<DraftRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let job_id = i32::try_from(job_id).map_err(|_| AppError::job_not_found())?;
    ensure_job_exists(pool, job_id).await?;
    let application_id: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM applications WHERE user_id = $1 AND job_id = $2",
    )
    .bind(user.id)
    .bind(job_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id = user.id, job_id, "failed to find application for draft");
        AppError::internal("failed to read draft")
    })?;
    let application_id = application_id.ok_or_else(AppError::no_draft)?;
    let document = sqlx::query_as::<_, StoredDocument>(
        "SELECT cover_letter, answers FROM documents WHERE application_id = $1",
    )
    .bind(application_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, application_id, "failed to read draft document");
        AppError::internal("failed to read draft")
    })?
    .ok_or_else(AppError::no_draft)?;
    Ok(Json(draft_read(job_id.into(), document)))
}

/// `POST /jobs/{job_id}/draft` — bearer — `200` `DraftRead`.
/// Always computes the template draft; `use_ai=true` may replace it when a provider
/// answers (falls back silently). Creates the application and promotes
/// `new`/`shortlisted` -> `drafted`.
async fn generate_draft(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<i64>,
    Query(query): Query<GenerateDraftQuery>,
) -> Result<Json<DraftRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let job_id = i32::try_from(job_id).map_err(|_| AppError::job_not_found())?;
    let job = sqlx::query_as::<_, Job>("SELECT * FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_optional(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, job_id, "failed to load job for draft");
            AppError::internal("failed to generate draft")
        })?
        .ok_or_else(AppError::job_not_found)?;
    let company = if let Some(company_id) = job.company_id {
        sqlx::query_scalar::<_, String>("SELECT name FROM companies WHERE id = $1")
            .bind(company_id)
            .fetch_optional(pool)
            .await
            .map_err(|error| {
                tracing::error!(%error, company_id, "failed to load draft company");
                AppError::internal("failed to generate draft")
            })?
    } else {
        None
    };
    let profile = draft_profile(pool, user.id).await?;
    let generated = crate::services::drafting::generate_draft(
        &state,
        pool,
        &job.title,
        company.as_deref(),
        job.description.as_deref(),
        &profile,
        query.use_ai,
    )
    .await?;

    let mut transaction = pool.begin().await.map_err(|error| {
        tracing::error!(%error, user_id = user.id, "failed to begin draft transaction");
        AppError::internal("failed to save draft")
    })?;
    let prior = sqlx::query_as::<_, ApplicationStatusRow>(
        "SELECT id, status::text AS status FROM applications WHERE user_id = $1 AND job_id = $2 FOR UPDATE",
    )
    .bind(user.id)
    .bind(job.id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id = user.id, job_id, "failed to read application");
        AppError::internal("failed to save draft")
    })?;
    let old_status = prior
        .as_ref()
        .map(|row| row.status.clone())
        .unwrap_or_else(|| "new".into());
    let application = if let Some(row) = prior {
        let next_status = if row.status == "new" || row.status == "shortlisted" {
            "drafted"
        } else {
            row.status.as_str()
        };
        sqlx::query_as::<_, ApplicationStatusRow>(
            "UPDATE applications SET status = $1::application_status WHERE id = $2 \
             RETURNING id, status::text AS status",
        )
        .bind(next_status)
        .bind(row.id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(|error| {
            tracing::error!(%error, application_id = row.id, "failed to update application");
            AppError::internal("failed to save draft")
        })?
    } else {
        let inserted = sqlx::query_as::<_, ApplicationStatusRow>(
            "INSERT INTO applications (user_id, job_id, status) VALUES ($1, $2, 'new') \
             RETURNING id, status::text AS status",
        )
        .bind(user.id)
        .bind(job.id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(|error| {
            tracing::error!(%error, user_id = user.id, job_id, "failed to create application");
            AppError::internal("failed to save draft")
        })?;
        sqlx::query_as::<_, ApplicationStatusRow>(
            "UPDATE applications SET status = 'drafted' WHERE id = $1 \
             RETURNING id, status::text AS status",
        )
        .bind(inserted.id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(|error| {
            tracing::error!(%error, application_id = inserted.id, "failed to promote new application");
            AppError::internal("failed to save draft")
        })?
    };

    if state.settings.telegram_configured() && old_status != application.status {
        let status_payload = json!({
            "title": job.title,
            "company": company.as_deref().unwrap_or("Company"),
            "url": job.url,
            "old_status": old_status,
            "new_status": application.status,
        });
        sqlx::query(
            "INSERT INTO notification_outbox (user_id, event_type, payload) \
             VALUES ($1, 'application_status', $2)",
        )
        .bind(user.id)
        .bind(status_payload)
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            tracing::error!(%error, user_id = user.id, "failed to enqueue draft status notification");
            AppError::internal("failed to save draft")
        })?;
    }

    let answers = json!({
        "items": generated.answers,
        "generated_by": generated.generated_by,
        "warnings": generated.warnings,
    });
    sqlx::query(
        "INSERT INTO documents (application_id, cover_letter, answers) VALUES ($1, $2, $3) \
         ON CONFLICT (application_id) DO UPDATE SET \
            cover_letter = EXCLUDED.cover_letter, answers = EXCLUDED.answers",
    )
    .bind(application.id)
    .bind(&generated.cover_letter)
    .bind(answers)
    .execute(&mut *transaction)
    .await
    .map_err(|error| {
        tracing::error!(%error, application_id = application.id, "failed to persist generated draft");
        AppError::internal("failed to save draft")
    })?;
    transaction.commit().await.map_err(|error| {
        tracing::error!(%error, user_id = user.id, "failed to commit generated draft");
        AppError::internal("failed to save draft")
    })?;
    Ok(Json(DraftRead {
        job_id: i64::from(job.id),
        cover_letter: Some(generated.cover_letter),
        answers: generated.answers.into_iter().collect(),
        generated_by: generated.generated_by,
        warnings: generated.warnings,
        updated_at: None,
    }))
}

/// `PUT /jobs/{job_id}/draft` — bearer — `200` `DraftRead`.
/// Stores `generated_by = "edited"`, preserves the previous `warnings`; no status
/// promotion and no outbox row.
async fn update_draft(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<i64>,
    Json(payload): Json<DraftUpdate>,
) -> Result<Json<DraftRead>, AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    if payload.cover_letter.chars().count() > 20_000 {
        return Err(AppError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cover_letter must be at most 20000 characters",
        ));
    }
    let pool = state.require_db()?;
    let job_id = i32::try_from(job_id).map_err(|_| AppError::job_not_found())?;
    let job = sqlx::query_as::<_, Job>("SELECT * FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_optional(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, job_id, "failed to load job for draft update");
            AppError::internal("failed to save draft")
        })?
        .ok_or_else(AppError::job_not_found)?;
    let mut transaction = pool.begin().await.map_err(|error| {
        tracing::error!(%error, user_id = user.id, "failed to begin draft transaction");
        AppError::internal("failed to save draft")
    })?;
    let application = sqlx::query_as::<_, ApplicationStatusRow>(
        "INSERT INTO applications (user_id, job_id, status) VALUES ($1, $2, 'new') \
         ON CONFLICT (user_id, job_id) DO UPDATE SET status = applications.status \
         RETURNING id, status::text AS status",
    )
    .bind(user.id)
    .bind(job.id)
    .fetch_one(&mut *transaction)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id = user.id, job_id, "failed to get application for draft");
        AppError::internal("failed to save draft")
    })?;
    let previous: Option<Value> = sqlx::query_scalar(
        "SELECT answers FROM documents WHERE application_id = $1",
    )
    .bind(application.id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|error| {
        tracing::error!(%error, application_id = application.id, "failed to load previous draft");
        AppError::internal("failed to save draft")
    })?;
    let warnings = previous
        .as_ref()
        .and_then(|value| value.get("warnings"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let answers = json!({
        "items": payload.answers,
        "generated_by": "edited",
        "warnings": warnings,
    });
    sqlx::query(
        "INSERT INTO documents (application_id, cover_letter, answers) VALUES ($1, $2, $3) \
         ON CONFLICT (application_id) DO UPDATE SET \
            cover_letter = EXCLUDED.cover_letter, answers = EXCLUDED.answers",
    )
    .bind(application.id)
    .bind(&payload.cover_letter)
    .bind(answers)
    .execute(&mut *transaction)
    .await
    .map_err(|error| {
        tracing::error!(%error, application_id = application.id, "failed to update draft document");
        AppError::internal("failed to save draft")
    })?;
    transaction.commit().await.map_err(|error| {
        tracing::error!(%error, user_id = user.id, "failed to commit draft update");
        AppError::internal("failed to save draft")
    })?;
    Ok(Json(DraftRead {
        job_id: i64::from(job.id),
        cover_letter: Some(payload.cover_letter),
        answers: payload.answers,
        generated_by: "edited".into(),
        warnings,
        updated_at: None,
    }))
}

#[derive(Debug, FromRow)]
struct StoredDocument {
    cover_letter: Option<String>,
    answers: Value,
}

#[derive(Debug, FromRow)]
struct ApplicationStatusRow {
    id: i32,
    status: String,
}

#[derive(Debug, FromRow)]
struct DraftProfileRow {
    skills: Vec<String>,
    target_roles: Vec<String>,
    preferences: Value,
}

async fn ensure_job_exists(pool: &sqlx::PgPool, job_id: i32) -> Result<(), AppError> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobs WHERE id = $1)")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, job_id, "failed to verify job for draft");
            AppError::internal("failed to read draft")
        })?;
    if exists {
        Ok(())
    } else {
        Err(AppError::job_not_found())
    }
}

fn draft_read(job_id: i64, document: StoredDocument) -> DraftRead {
    let answers = document.answers.get("items").and_then(Value::as_object);
    DraftRead {
        job_id,
        cover_letter: Some(document.cover_letter.unwrap_or_default()),
        answers: answers
            .map(|items| {
                items
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            value
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| value.to_string()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        generated_by: document
            .answers
            .get("generated_by")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        warnings: document
            .answers
            .get("warnings")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| item.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default(),
        updated_at: None,
    }
}

async fn draft_profile(
    pool: &sqlx::PgPool,
    user_id: i32,
) -> Result<crate::services::drafting::DraftProfile, AppError> {
    let record = sqlx::query_as::<_, DraftProfileRow>(
        "SELECT skills, target_roles, preferences FROM profile WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, user_id, "failed to load profile for draft");
        AppError::internal("failed to generate draft")
    })?;
    let cv_text: String =
        sqlx::query_scalar("SELECT extracted_text FROM cv_documents WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .map_err(|error| {
                tracing::error!(%error, user_id, "failed to load CV for draft");
                AppError::internal("failed to generate draft")
            })?
            .unwrap_or_default();
    let default = DraftProfileRow {
        skills: Vec::new(),
        target_roles: Vec::new(),
        preferences: Value::Null,
    };
    let record = record.unwrap_or(default);
    let preferences = record.preferences;
    let projects = preferences
        .get("projects")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_string();
                    if name.is_empty() {
                        return None;
                    }
                    Some(crate::services::drafting::DraftProject {
                        name,
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into(),
                        url: item
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(crate::services::drafting::DraftProfile {
        full_name: preferences
            .get("full_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        headline: preferences
            .get("headline")
            .and_then(Value::as_str)
            .map(str::to_string),
        summary: preferences
            .get("summary")
            .and_then(Value::as_str)
            .map(str::to_string),
        skills: record.skills,
        target_roles: record.target_roles,
        projects,
        cv_excerpt: cv_text,
    })
}
