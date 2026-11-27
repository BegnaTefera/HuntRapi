//! `routes/companies.py` — prefix `/companies`, tag `companies` (SPEC_API §2, §12 #10–11).
//!
//! Both routes are LIVE and bearer-protected; POST additionally requires admin (§1
//! `require_admin`: non-admin -> `403 "Admin access required"`).

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::models::Company;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(list_companies).post(create_company))
}

/// §2.2: `"greenhouse" | "lever" | "ashby" | "workable"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AtsType {
    Greenhouse,
    Lever,
    Ashby,
    Workable,
}

impl AtsType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Greenhouse => "greenhouse",
            Self::Lever => "lever",
            Self::Ashby => "ashby",
            Self::Workable => "workable",
        }
    }
}

/// `CompanyRead` — `{"id", "name", "ats_type", "ats_slug", "website"}` (§2.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanyRead {
    pub id: i64,
    pub name: String,
    pub ats_type: String,
    pub ats_slug: String,
    pub website: Option<String>,
}

/// `CompanyCreate` (§2.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanyCreate {
    /// `min_length=1, max_length=255`.
    pub name: String,
    pub ats_type: AtsType,
    /// `pattern = ^[A-Za-z0-9._-]{1,255}$`.
    pub ats_slug: String,
    /// optional, default `None`, `max_length=2048`.
    #[serde(default)]
    pub website: Option<String>,
}

/// `GET /companies` — bearer (any user) — `200` `list[CompanyRead]`, ordered by name.
async fn list_companies(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<CompanyRead>>, AppError> {
    let _user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let companies = sqlx::query_as::<_, Company>("SELECT * FROM companies ORDER BY name")
        .fetch_all(pool)
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to list companies");
            AppError::internal("failed to list companies")
        })?;

    Ok(Json(companies.into_iter().map(company_read).collect()))
}

/// `POST /companies` — bearer + admin — `201` `CompanyRead`.
/// Errors: `403 "Admin access required"`, `409 "A company with this name or ATS board slug already exists"`.
async fn create_company(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<CompanyCreate>,
) -> Result<(StatusCode, Json<CompanyRead>), AppError> {
    let user = crate::security::current_user(&state, &headers).await?;
    if !user.is_admin {
        return Err(AppError::admin_required());
    }

    validate_company(&payload)?;
    let pool = state.require_db()?;
    let inserted = sqlx::query_as::<_, Company>(
        "INSERT INTO companies (name, ats_type, ats_slug, website) \
         VALUES ($1, $2, $3, $4) RETURNING *",
    )
    .bind(&payload.name)
    .bind(payload.ats_type.as_str())
    .bind(&payload.ats_slug)
    .bind(&payload.website)
    .fetch_one(pool)
    .await;

    match inserted {
        Ok(company) => Ok((StatusCode::CREATED, Json(company_read(company)))),
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
            Err(AppError::company_already_exists())
        }
        Err(error) => {
            tracing::error!(%error, "failed to create company");
            Err(AppError::internal("failed to create company"))
        }
    }
}

fn company_read(company: Company) -> CompanyRead {
    CompanyRead {
        id: i64::from(company.id),
        name: company.name,
        ats_type: company.ats_type,
        ats_slug: company.ats_slug,
        website: company.website,
    }
}

fn validate_company(payload: &CompanyCreate) -> Result<(), AppError> {
    if payload.name.is_empty() || payload.name.chars().count() > 255 {
        return Err(AppError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "name must contain between 1 and 255 characters",
        ));
    }
    if payload.ats_slug.is_empty()
        || payload.ats_slug.len() > 255
        || !payload
            .ats_slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(AppError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "ats_slug must match ^[A-Za-z0-9._-]{1,255}$",
        ));
    }
    if payload
        .website
        .as_ref()
        .is_some_and(|website| website.chars().count() > 2048)
    {
        return Err(AppError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "website must be at most 2048 characters",
        ));
    }
    Ok(())
}
