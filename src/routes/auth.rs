//! Authentication routes (`SPEC_API.md` §1).

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderValue, Response, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post},
    Json, Router,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::AppError;
use crate::models::{RefreshToken, User};
use crate::security::jwt::create_access_token_with_ttl;
use crate::security::{
    apply_failed_login, hash_refresh_token, new_refresh_token_with_hash, on_login_success,
    password_needs_rehash, verify_password,
};
use crate::state::AppState;

pub const CLIENT_HEADER: &str = "x-openhunt-client";
pub const CLIENT_HEADER_VALUE: &str = "web";
pub const REFRESH_COOKIE_NAME: &str = "openhunt_refresh";
pub const REFRESH_COOKIE_MAX_AGE_SECONDS: i64 = 30 * 24 * 3600;
const REFRESH_REUSE_GRACE_SECONDS: i64 = 10;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/signup", post(signup))
        .route("/login", post(login))
        .route("/refresh", post(refresh))
        .route("/logout", post(logout))
        .route("/logout-all", post(logout_all))
        .route("/me", get(me))
        .route("/onboarding/complete", post(complete_onboarding))
        .route("/change-password", post(change_password))
        .route("/account", delete(delete_account))
}

// ---------------------------------------------------------------------------
// Request and response schemas
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignupRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteAccountRequest {
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRead {
    pub id: i64,
    pub email: String,
    pub is_admin: bool,
    pub onboarding_completed: bool,
}

impl From<&User> for UserRead {
    fn from(user: &User) -> Self {
        Self {
            id: i64::from(user.id),
            email: user.email.clone(),
            is_admin: user.is_admin,
            onboarding_completed: user.onboarding_completed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: i64,
    pub user: UserRead,
}

impl AuthResponse {
    fn new(access_token: String, expires_in: i64, user: &User) -> Self {
        Self {
            access_token,
            token_type: "bearer".to_string(),
            expires_in,
            user: UserRead::from(user),
        }
    }
}

// Pydantic's max_length errors are returned as the conventional FastAPI validation
// list, rather than as an account-rule HTTPException.
#[derive(Debug)]
struct TooLong {
    field: &'static str,
    input: String,
    max_length: usize,
}

#[derive(Debug)]
enum AuthFailure {
    Api(AppError),
    Validation(Vec<TooLong>),
}

impl From<AppError> for AuthFailure {
    fn from(error: AppError) -> Self {
        Self::Api(error)
    }
}

impl IntoResponse for AuthFailure {
    fn into_response(self) -> Response<Body> {
        match self {
            Self::Api(error) => error.into_response(),
            Self::Validation(errors) => {
                let detail: Vec<_> = errors
                    .into_iter()
                    .map(|error| {
                        json!({
                            "type": "string_too_long",
                            "loc": ["body", error.field],
                            "msg": format!("String should have at most {} characters", error.max_length),
                            "input": error.input,
                            "ctx": {"max_length": error.max_length}
                        })
                    })
                    .collect();
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": detail})),
                )
                    .into_response()
            }
        }
    }
}

type AuthResult<T> = Result<T, AuthFailure>;

fn validate_lengths(fields: &[(&'static str, &str, usize)]) -> AuthResult<()> {
    let errors: Vec<_> = fields
        .iter()
        .filter_map(|(field, value, max_length)| {
            (value.chars().count() > *max_length).then(|| TooLong {
                field,
                input: (*value).to_string(),
                max_length: *max_length,
            })
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(AuthFailure::Validation(errors))
    }
}

// ---------------------------------------------------------------------------
// Account validation and bounded CPU-heavy password operations
// ---------------------------------------------------------------------------

const COMMON_PASSWORDS: &[&str] = &[
    "password",
    "password1",
    "password12",
    "password123",
    "passw0rd123",
    "1234567890",
    "12345678910",
    "123456789012",
    "qwertyuiop",
    "qwerty123456",
    "iloveyou123",
    "letmein1234",
    "welcome1234",
    "admin12345",
    "administrator",
    "changeme123",
    "abcdefghij",
    "0123456789",
    "1q2w3e4r5t",
    "openhunt123",
];

fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

fn validate_email(email: &str) -> Result<String, AppError> {
    let normalized = normalize_email(email);
    static EMAIL_RE: OnceLock<regex::Regex> = OnceLock::new();
    let valid = normalized.chars().count() <= 254
        && EMAIL_RE
            .get_or_init(|| regex::Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").unwrap())
            .is_match(&normalized);
    if valid {
        Ok(normalized)
    } else {
        Err(AppError::invalid_email())
    }
}

fn validate_password(password: &str, email: &str) -> Result<(), AppError> {
    let length = password.chars().count();
    if length < 10 {
        return Err(AppError::password_too_short());
    }
    if length > 128 {
        return Err(AppError::password_too_long());
    }

    let folded = crate::config::casefold(password);
    let distinct: HashSet<char> = folded.chars().collect();
    if COMMON_PASSWORDS.contains(&folded.as_str()) || distinct.len() < 4 {
        return Err(AppError::password_too_common());
    }

    let local = email.split('@').next().unwrap_or_default();
    if local.chars().count() >= 4 && folded.contains(&crate::config::casefold(local)) {
        return Err(AppError::password_contains_email_name());
    }
    Ok(())
}

static PASSWORD_WORKER: OnceLock<Mutex<()>> = OnceLock::new();

async fn password_work<T, F>(operation: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let gate = PASSWORD_WORKER.get_or_init(|| Mutex::new(()));
        let _guard = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        operation()
    })
    .await
    .map_err(|error| AppError::internal(format!("password worker failed: {error}")))
}

fn database_error(context: &str, error: impl std::fmt::Display) -> AppError {
    AppError::internal(format!("{context}: {error}"))
}

fn refresh_expiry(state: &AppState, now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::days(state.settings.refresh_token_days)
}

fn access_token(state: &AppState, user: &User) -> Result<String, AppError> {
    create_access_token_with_ttl(
        &state.settings.secret_key,
        &user.id.to_string(),
        i64::from(user.token_version),
        state.settings.access_token_ttl_seconds(),
    )
    .map_err(|error| AppError::internal(format!("could not create access token: {error}")))
}

async fn issue_refresh(
    tx: &mut Transaction<'_, Postgres>,
    user_id: i32,
    family_id: &str,
    expires_at: DateTime<Utc>,
) -> Result<String, AppError> {
    let (raw, hash) = new_refresh_token_with_hash();
    sqlx::query(
        "INSERT INTO refresh_tokens (user_id, token_hash, family_id, expires_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(user_id)
    .bind(hash)
    .bind(family_id)
    .bind(expires_at)
    .execute(&mut **tx)
    .await
    .map_err(|error| database_error("could not create refresh session", error))?;
    Ok(raw)
}

async fn start_session(state: &AppState, user: &User) -> Result<(String, String, i64), AppError> {
    let pool = state.require_db()?;
    let access = access_token(state, user)?;
    let family_id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let expires_at = refresh_expiry(state, now);
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| database_error("could not start session transaction", error))?;
    let refresh = issue_refresh(&mut tx, user.id, &family_id, expires_at).await?;
    tx.commit()
        .await
        .map_err(|error| database_error("could not commit session", error))?;
    Ok((access, refresh, state.settings.access_token_ttl_seconds()))
}

fn set_refresh_cookie(
    state: &AppState,
    response: &mut Response<Body>,
    raw_token: &str,
) -> Result<(), AppError> {
    let secure = if state.settings.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    let value = format!(
        "{}={}; HttpOnly; Max-Age={}; Path=/; SameSite=strict{}",
        state.settings.refresh_cookie_name,
        raw_token,
        state.settings.refresh_cookie_max_age_seconds(),
        secure
    );
    let header = HeaderValue::from_str(&value)
        .map_err(|error| AppError::internal(format!("invalid refresh cookie: {error}")))?;
    response.headers_mut().append(header::SET_COOKIE, header);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(())
}

fn clear_refresh_cookie(state: &AppState, response: &mut Response<Body>) -> Result<(), AppError> {
    let secure = if state.settings.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    let value = format!(
        "{}=; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/; HttpOnly; SameSite=strict{}",
        state.settings.refresh_cookie_name, secure
    );
    let header = HeaderValue::from_str(&value)
        .map_err(|error| AppError::internal(format!("invalid refresh cookie: {error}")))?;
    response.headers_mut().append(header::SET_COOKIE, header);
    Ok(())
}

fn auth_response(
    state: &AppState,
    user: &User,
    access_token: String,
    refresh_token: &str,
    status: StatusCode,
) -> AuthResult<Response<Body>> {
    let mut response = (
        status,
        Json(AuthResponse::new(
            access_token,
            state.settings.access_token_ttl_seconds(),
            user,
        )),
    )
        .into_response();
    set_refresh_cookie(state, &mut response, refresh_token)?;
    Ok(response)
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|cookie| {
            let (key, value) = cookie.trim().split_once('=')?;
            if key.trim() == name {
                Some(value.trim().trim_matches('"').to_string())
            } else {
                None
            }
        })
}

fn require_client_header(headers: &HeaderMap) -> Result<(), AppError> {
    if headers
        .get(CLIENT_HEADER)
        .and_then(|value| value.to_str().ok())
        == Some(CLIENT_HEADER_VALUE)
    {
        Ok(())
    } else {
        Err(AppError::missing_client_header())
    }
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// POST /auth/signup
async fn signup(
    State(state): State<AppState>,
    Json(payload): Json<SignupRequest>,
) -> AuthResult<Response<Body>> {
    validate_lengths(&[
        ("email", &payload.email, 320),
        ("password", &payload.password, 256),
    ])?;
    let email = validate_email(&payload.email)?;
    validate_password(&payload.password, &email)?;
    if !state.settings.signup_enabled {
        return Err(AppError::signups_closed().into());
    }
    if !state.settings.allowed_signup_email_set.is_empty()
        && !state
            .settings
            .allowed_signup_email_set
            .contains(&crate::config::casefold(&email))
    {
        return Err(AppError::email_not_invited().into());
    }

    let password = payload.password;
    let password_hash = password_work(move || crate::security::hash_password(&password))
        .await?
        .map_err(|error| database_error("could not hash password", error))?;
    let pool = state.require_db()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| database_error("could not start signup transaction", error))?;
    let inserted = sqlx::query_as::<_, User>(
        "INSERT INTO users (email, password_hash) VALUES ($1, $2) RETURNING *",
    )
    .bind(&email)
    .bind(&password_hash)
    .fetch_one(&mut *tx)
    .await;
    let user = match inserted {
        Ok(user) => user,
        Err(error) => {
            if error
                .as_database_error()
                .and_then(|db_error| db_error.code())
                .as_deref()
                == Some("23505")
            {
                return Err(AppError::email_already_registered().into());
            }
            return Err(database_error("could not create account", error).into());
        }
    };
    sqlx::query(
        "INSERT INTO profile (user_id, skills, target_roles, preferences) \
         VALUES ($1, ARRAY[]::TEXT[], ARRAY[]::TEXT[], '{}'::jsonb)",
    )
    .bind(user.id)
    .execute(&mut *tx)
    .await
    .map_err(|error| database_error("could not create account profile", error))?;
    tx.commit()
        .await
        .map_err(|error| database_error("could not commit signup", error))?;

    let (access, refresh, _) = start_session(&state, &user).await?;
    auth_response(&state, &user, access, &refresh, StatusCode::CREATED)
}

/// POST /auth/login
async fn login(
    State(state): State<AppState>,
    Json(payload): Json<LoginRequest>,
) -> AuthResult<Response<Body>> {
    validate_lengths(&[
        ("email", &payload.email, 320),
        ("password", &payload.password, 256),
    ])?;
    let pool = state.require_db()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| database_error("could not start login transaction", error))?;
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE email = $1 FOR UPDATE")
        .bind(normalize_email(&payload.email))
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| database_error("could not look up login account", error))?;

    let Some(mut user) = user else {
        let password = payload.password;
        password_work(move || crate::security::burn_password_check(&password)).await?;
        return Err(AppError::invalid_credentials().into());
    };
    if !user.is_active {
        let password = payload.password;
        password_work(move || crate::security::burn_password_check(&password)).await?;
        return Err(AppError::invalid_credentials().into());
    }

    let now = Utc::now();
    if user.locked_until.is_some_and(|until| until > now) {
        let password = payload.password;
        password_work(move || crate::security::burn_password_check(&password)).await?;
        return Err(AppError::invalid_credentials().into());
    }

    let candidate = payload.password.clone();
    let stored_hash = user.password_hash.clone();
    let verified = password_work(move || verify_password(&candidate, &stored_hash)).await?;
    if !verified {
        let state_after_failure = apply_failed_login(
            i64::from(user.failed_login_attempts),
            user.locked_until,
            state.settings.max_failed_logins,
            state.settings.lockout_minutes,
            now,
        );
        user.failed_login_attempts = state_after_failure.failed_login_attempts as i32;
        user.locked_until = state_after_failure.locked_until;
        sqlx::query("UPDATE users SET failed_login_attempts = $2, locked_until = $3 WHERE id = $1")
            .bind(user.id)
            .bind(user.failed_login_attempts)
            .bind(user.locked_until)
            .execute(&mut *tx)
            .await
            .map_err(|error| database_error("could not update login lockout", error))?;
        tx.commit()
            .await
            .map_err(|error| database_error("could not commit login failure", error))?;
        return Err(AppError::invalid_credentials().into());
    }

    let fresh_state = on_login_success();
    user.failed_login_attempts = fresh_state.failed_login_attempts as i32;
    user.locked_until = fresh_state.locked_until;
    if password_needs_rehash(&user.password_hash) {
        let password = payload.password;
        user.password_hash = password_work(move || crate::security::hash_password(&password))
            .await?
            .map_err(|error| database_error("could not rehash password", error))?;
    }
    sqlx::query(
        "UPDATE users SET failed_login_attempts = 0, locked_until = NULL, password_hash = $2 \
         WHERE id = $1",
    )
    .bind(user.id)
    .bind(&user.password_hash)
    .execute(&mut *tx)
    .await
    .map_err(|error| database_error("could not persist login", error))?;
    tx.commit()
        .await
        .map_err(|error| database_error("could not commit login", error))?;

    let (access, refresh, _) = start_session(&state, &user).await?;
    auth_response(&state, &user, access, &refresh, StatusCode::OK)
}

/// POST /auth/refresh
async fn refresh(State(state): State<AppState>, headers: HeaderMap) -> AuthResult<Response<Body>> {
    require_client_header(&headers)?;
    let raw_token = cookie_value(&headers, &state.settings.refresh_cookie_name)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AuthFailure::Api(AppError::not_signed_in()))?;

    let pool = state.require_db()?;
    let hash = hash_refresh_token(&raw_token);
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| database_error("could not start refresh transaction", error))?;
    let record = sqlx::query_as::<_, RefreshToken>(
        "SELECT * FROM refresh_tokens WHERE token_hash = $1 FOR UPDATE",
    )
    .bind(hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| database_error("could not look up refresh session", error))?;
    let invalid = || AuthFailure::Api(AppError::session_expired());
    let Some(record) = record else {
        return Err(invalid());
    };

    let now = Utc::now();
    if let Some(revoked_at) = record.revoked_at {
        if now.signed_duration_since(revoked_at) > Duration::seconds(REFRESH_REUSE_GRACE_SECONDS) {
            sqlx::query(
                "UPDATE refresh_tokens SET revoked_at = $2 \
                 WHERE family_id = $1 AND revoked_at IS NULL",
            )
            .bind(&record.family_id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|error| database_error("could not revoke reused refresh family", error))?;
            tx.commit().await.map_err(|error| {
                database_error("could not commit refresh-family revocation", error)
            })?;
        }
        return Err(invalid());
    }
    if record.expires_at <= now {
        return Err(invalid());
    }

    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(record.user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| database_error("could not look up refresh account", error))?;
    let Some(user) = user.filter(|user| user.is_active) else {
        return Err(invalid());
    };

    let access = access_token(&state, &user)?;
    sqlx::query("UPDATE refresh_tokens SET revoked_at = $2 WHERE id = $1 AND revoked_at IS NULL")
        .bind(record.id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| database_error("could not rotate refresh token", error))?;
    let new_refresh = issue_refresh(
        &mut tx,
        user.id,
        &record.family_id,
        refresh_expiry(&state, now),
    )
    .await?;
    tx.commit()
        .await
        .map_err(|error| database_error("could not commit refresh rotation", error))?;

    auth_response(&state, &user, access, &new_refresh, StatusCode::OK)
}

/// POST /auth/logout
async fn logout(State(state): State<AppState>, headers: HeaderMap) -> AuthResult<Response<Body>> {
    require_client_header(&headers)?;
    let raw_token = cookie_value(&headers, &state.settings.refresh_cookie_name)
        .filter(|value| !value.is_empty());
    if let Some(raw_token) = raw_token {
        let pool = state.require_db()?;
        let mut tx = pool
            .begin()
            .await
            .map_err(|error| database_error("could not start logout transaction", error))?;
        let family_id = sqlx::query_scalar::<_, String>(
            "SELECT family_id FROM refresh_tokens WHERE token_hash = $1",
        )
        .bind(hash_refresh_token(&raw_token))
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| database_error("could not look up logout session", error))?;
        if let Some(family_id) = family_id {
            sqlx::query(
                "UPDATE refresh_tokens SET revoked_at = $2 \
                 WHERE family_id = $1 AND revoked_at IS NULL",
            )
            .bind(family_id)
            .bind(Utc::now())
            .execute(&mut *tx)
            .await
            .map_err(|error| database_error("could not revoke logout session", error))?;
            tx.commit()
                .await
                .map_err(|error| database_error("could not commit logout", error))?;
        }
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    clear_refresh_cookie(&state, &mut response)?;
    Ok(response)
}

/// POST /auth/logout-all
async fn logout_all(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AuthResult<Response<Body>> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| database_error("could not start logout-all transaction", error))?;
    let updated = sqlx::query_as::<_, User>(
        "UPDATE users SET token_version = token_version + 1 WHERE id = $1 RETURNING *",
    )
    .bind(user.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| database_error("could not invalidate access tokens", error))?
    .ok_or_else(AppError::valid_bearer_token_required)?;
    sqlx::query(
        "UPDATE refresh_tokens SET revoked_at = $2 WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user.id)
    .bind(Utc::now())
    .execute(&mut *tx)
    .await
    .map_err(|error| database_error("could not revoke refresh sessions", error))?;
    tx.commit()
        .await
        .map_err(|error| database_error("could not commit logout-all", error))?;
    let mut response = StatusCode::NO_CONTENT.into_response();
    clear_refresh_cookie(&state, &mut response)?;
    let _ = updated;
    Ok(response)
}

/// GET /auth/me
async fn me(State(state): State<AppState>, headers: HeaderMap) -> AuthResult<Response<Body>> {
    let user = crate::security::current_user(&state, &headers).await?;
    Ok(Json(UserRead::from(&user)).into_response())
}

/// POST /auth/onboarding/complete
async fn complete_onboarding(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AuthResult<Response<Body>> {
    let user = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let updated = sqlx::query_as::<_, User>(
        "UPDATE users SET onboarding_completed = TRUE WHERE id = $1 RETURNING *",
    )
    .bind(user.id)
    .fetch_one(pool)
    .await
    .map_err(|error| database_error("could not complete onboarding", error))?;
    Ok(Json(UserRead::from(&updated)).into_response())
}

/// POST /auth/change-password
async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ChangePasswordRequest>,
) -> AuthResult<Response<Body>> {
    validate_lengths(&[
        ("current_password", &payload.current_password, 256),
        ("new_password", &payload.new_password, 256),
    ])?;
    let authenticated = crate::security::current_user(&state, &headers).await?;
    let pool = state.require_db()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| database_error("could not start password-change transaction", error))?;
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1 FOR UPDATE")
        .bind(authenticated.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| database_error("could not reload password account", error))?
        .ok_or_else(AppError::valid_bearer_token_required)?;
    let candidate = payload.current_password.clone();
    let old_hash = user.password_hash.clone();
    if !password_work(move || verify_password(&candidate, &old_hash)).await? {
        return Err(AppError::current_password_incorrect().into());
    }
    validate_password(&payload.new_password, &user.email)?;
    if payload.current_password == payload.new_password {
        return Err(AppError::password_reused().into());
    }
    let password = payload.new_password;
    let password_hash = password_work(move || crate::security::hash_password(&password))
        .await?
        .map_err(|error| database_error("could not hash new password", error))?;
    let user = sqlx::query_as::<_, User>(
        "UPDATE users SET password_hash = $2, password_changed_at = $3, \
         token_version = token_version + 1 WHERE id = $1 RETURNING *",
    )
    .bind(user.id)
    .bind(password_hash)
    .bind(Utc::now())
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| database_error("could not change password", error))?;
    sqlx::query(
        "UPDATE refresh_tokens SET revoked_at = $2 WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user.id)
    .bind(Utc::now())
    .execute(&mut *tx)
    .await
    .map_err(|error| database_error("could not revoke prior sessions", error))?;
    tx.commit()
        .await
        .map_err(|error| database_error("could not commit password change", error))?;

    let (access, refresh, _) = start_session(&state, &user).await?;
    auth_response(&state, &user, access, &refresh, StatusCode::OK)
}

/// DELETE /auth/account
async fn delete_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<DeleteAccountRequest>,
) -> AuthResult<Response<Body>> {
    validate_lengths(&[("password", &payload.password, 256)])?;
    let user = crate::security::current_user(&state, &headers).await?;
    let password = payload.password;
    let stored_hash = user.password_hash.clone();
    if !password_work(move || verify_password(&password, &stored_hash)).await? {
        return Err(AppError::password_incorrect().into());
    }
    let pool = state.require_db()?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| database_error("could not start account deletion", error))?;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user.id)
        .execute(&mut *tx)
        .await
        .map_err(|error| database_error("could not delete account", error))?;
    tx.commit()
        .await
        .map_err(|error| database_error("could not commit account deletion", error))?;
    let mut response = StatusCode::NO_CONTENT.into_response();
    clear_refresh_cookie(&state, &mut response)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_and_password_rules_match_account_service() {
        assert_eq!(
            validate_email("  Ada@Example.COM ").unwrap(),
            "ada@example.com"
        );
        for invalid in ["", "nope", "a@b", "a b@c.de", "@example.com"] {
            assert!(validate_email(invalid).is_err(), "accepted {invalid:?}");
        }
        for (password, email) in [
            ("short", ""),
            (&"a".repeat(129), ""),
            ("password123", ""),
            ("1234567890", ""),
            ("aaaaaaaaaaaa", ""),
            ("ada.lovelace-1", "ada.lovelace@example.com"),
        ] {
            assert!(
                validate_password(password, email).is_err(),
                "accepted {password:?}"
            );
        }
        validate_password("correct horse battery staple", "ada@example.com").unwrap();
    }

    #[test]
    fn payload_length_validation_counts_unicode_characters_and_all_errors() {
        assert!(validate_lengths(&[("email", "é".repeat(320).as_str(), 320)]).is_ok());
        let email = "é".repeat(321);
        let password = "x".repeat(257);
        let result = validate_lengths(&[("email", &email, 320), ("password", &password, 256)]);
        assert!(matches!(result, Err(AuthFailure::Validation(errors)) if errors.len() == 2));
    }

    #[test]
    fn cookie_extraction_uses_the_configured_cookie_and_exact_header_value() {
        let headers = HeaderMap::from_iter([(
            header::COOKIE,
            HeaderValue::from_static("other=value; openhunt_refresh=abc-def_123"),
        )]);
        assert_eq!(
            cookie_value(&headers, REFRESH_COOKIE_NAME).as_deref(),
            Some("abc-def_123")
        );
        assert!(require_client_header(&headers).is_err());
        let mut headers = headers;
        headers.insert(CLIENT_HEADER, HeaderValue::from_static("web "));
        assert!(require_client_header(&headers).is_err());
        headers.insert(CLIENT_HEADER, HeaderValue::from_static("web"));
        assert!(require_client_header(&headers).is_ok());
    }
}
