//! Shared bearer authentication for protected API routes.

use axum::http::HeaderMap;

use crate::error::AppError;
use crate::models::User;
use crate::state::AppState;

/// Authenticate an HTTP Bearer access token and return its active user.
///
/// The token's user id and version are checked against the database on every call, so
/// incrementing `token_version` invalidates all previously issued access tokens.
pub async fn current_user(state: &AppState, headers: &HeaderMap) -> Result<User, AppError> {
    let unauthorized = AppError::valid_bearer_token_required();
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let Some((scheme, token)) = authorization.and_then(|value| value.split_once(' ')) else {
        return Err(unauthorized);
    };
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(unauthorized);
    }

    let claims = crate::security::decode_access_token(&state.settings.secret_key, token)
        .map_err(|_| AppError::valid_bearer_token_required())?;
    let Some(user_id) = claims.user_id().and_then(|id| i32::try_from(id).ok()) else {
        return Err(AppError::valid_bearer_token_required());
    };

    let pool = state.require_db()?;
    let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(|error| {
            AppError::internal(format!("could not authenticate bearer token: {error}"))
        })?;

    match user {
        Some(user) if user.is_active && i64::from(user.token_version) == claims.ver => Ok(user),
        _ => Err(AppError::valid_bearer_token_required()),
    }
}
