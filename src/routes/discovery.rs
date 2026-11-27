//! `routes/discovery.py` — prefix `/discovery`, tag `discovery` (SPEC_API §6, §12 #23).
//!
//! Only one LIVE route. Provider order is fixed: `serpapi`, `serper`, `commoncrawl`.
//! Budget defaults (§13): serpapi monthly 250; serper daily 20 / total 2000;
//! commoncrawl enabled, no caps (`remaining_now = null`).

use axum::{extract::State, http::HeaderMap, routing::get, Json, Router};
use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::models::DiscoveryCandidate;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(discovery_status))
}

/// `ProviderBudgetRead` — exact key order from §6.1.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderBudgetRead {
    pub name: String,
    pub configured: bool,
    pub used_today: i64,
    pub daily_cap: Option<i64>,
    pub used_this_month: i64,
    pub monthly_cap: Option<i64>,
    pub used_total: i64,
    pub total_cap: Option<i64>,
    /// `null` when the provider has no caps at all (commoncrawl).
    pub remaining_now: Option<i64>,
}

/// One recent `discovery_candidates` row (§6.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryCandidateRead {
    pub ats_type: String,
    pub ats_slug: String,
    pub source: String,
    pub status: String,
    pub reason: Option<String>,
    pub company_id: Option<i64>,
    #[serde(with = "crate::routes::wire_datetime")]
    pub found_at: DateTime<Utc>,
}

/// `DiscoveryStatus` (§6.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryStatus {
    pub providers: Vec<ProviderBudgetRead>,
    pub added_total: i64,
    pub rejected_total: i64,
    #[serde(with = "crate::routes::wire_datetime::option")]
    pub last_run_at: Option<DateTime<Utc>>,
    /// Latest `events.details` JSONB object, or `null`.
    pub last_run: Option<serde_json::Value>,
    pub recent_candidates: Vec<DiscoveryCandidateRead>,
}

/// `GET /discovery` — bearer — `200` `DiscoveryStatus`.
async fn discovery_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<DiscoveryStatus>, AppError> {
    let _user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let today = Utc::now().date_naive();
    let month_start = today
        .with_day(1)
        .ok_or_else(|| AppError::internal("invalid UTC date"))?;

    let mut providers = Vec::with_capacity(3);
    for (name, configured, daily_cap, monthly_cap, total_cap) in [
        (
            "serpapi",
            !state.settings.serpapi_api_key.is_empty(),
            None,
            Some(state.settings.serpapi_monthly_cap),
            None,
        ),
        (
            "serper",
            !state.settings.serper_api_key.is_empty(),
            Some(state.settings.serper_daily_cap),
            None,
            Some(state.settings.serper_total_cap),
        ),
        (
            "commoncrawl",
            state.settings.commoncrawl_enabled,
            None,
            None,
            None,
        ),
    ] {
        let used_today: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(count), 0)::BIGINT FROM api_usage WHERE provider = $1 AND day = $2",
        )
        .bind(name)
        .bind(today)
        .fetch_one(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, provider = name, "failed to read discovery usage");
            AppError::internal("failed to read discovery status")
        })?;
        let used_this_month: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(count), 0)::BIGINT FROM api_usage \
             WHERE provider = $1 AND day >= $2 AND day <= $3",
        )
        .bind(name)
        .bind(month_start)
        .bind(today)
        .fetch_one(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, provider = name, "failed to read monthly discovery usage");
            AppError::internal("failed to read discovery status")
        })?;
        let used_total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(count), 0)::BIGINT FROM api_usage WHERE provider = $1",
        )
        .bind(name)
        .fetch_one(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, provider = name, "failed to read total discovery usage");
            AppError::internal("failed to read discovery status")
        })?;

        let remaining_now = [
            daily_cap.map(|cap| cap - used_today),
            monthly_cap.map(|cap| cap - used_this_month),
            total_cap.map(|cap| cap - used_total),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|remaining| remaining.max(0));
        providers.push(ProviderBudgetRead {
            name: name.to_string(),
            configured,
            used_today,
            daily_cap,
            used_this_month,
            monthly_cap,
            used_total,
            total_cap,
            remaining_now,
        });
    }

    let added_total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM discovery_candidates WHERE status = 'added'",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, "failed to count added discovery candidates");
        AppError::internal("failed to read discovery status")
    })?;
    let rejected_total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM discovery_candidates WHERE status = 'rejected'",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, "failed to count rejected discovery candidates");
        AppError::internal("failed to read discovery status")
    })?;
    let last_run: Option<(DateTime<Utc>, serde_json::Value)> = sqlx::query_as(
        "SELECT occurred_at, details FROM events \
         WHERE entity_type = 'discovery' AND action = 'run_completed' \
         ORDER BY occurred_at DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|error| {
        tracing::error!(%error, "failed to read latest discovery run");
        AppError::internal("failed to read discovery status")
    })?;
    let candidates: Vec<DiscoveryCandidate> =
        sqlx::query_as("SELECT * FROM discovery_candidates ORDER BY found_at DESC LIMIT 50")
            .fetch_all(pool)
            .await
            .map_err(|error| {
                tracing::error!(%error, "failed to read discovery candidates");
                AppError::internal("failed to read discovery status")
            })?;

    Ok(Json(DiscoveryStatus {
        providers,
        added_total,
        rejected_total,
        last_run_at: last_run.as_ref().map(|(occurred_at, _)| *occurred_at),
        last_run: last_run.map(|(_, details)| details),
        recent_candidates: candidates
            .into_iter()
            .map(|item| DiscoveryCandidateRead {
                ats_type: item.ats_type,
                ats_slug: item.ats_slug,
                source: item.source,
                status: item.status,
                reason: item.reason,
                company_id: item.company_id.map(i64::from),
                found_at: item.found_at,
            })
            .collect(),
    }))
}
