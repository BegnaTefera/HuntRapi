//! Error type for the whole API.
//!
//! Wire contract (docs/specs/SPEC_API.md):
//! * §0 — `HTTPException(status, detail)` -> `{"detail": "<detail>"}` with the given status.
//! * §0 — no custom exception handlers in FastAPI, so an *unhandled* 500 is Starlette's
//!   plain-text `500 Internal Server Error` (NOT JSON). [`AppError::internal`] reproduces that.
//! * §11 — every `(status, detail)` pair below is copied VERBATIM from the catalog.
//! * §13 — `WWW-Authenticate: Bearer` accompanies every 401 raised by the bearer dependency.
//!
//! Constructors only; handlers return `Result<_, AppError>` and axum runs [`IntoResponse`].

use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

/// An HTTP error with a FastAPI-compatible `{"detail": ...}` body.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{status}: {detail}")]
pub struct AppError {
    pub status: StatusCode,
    pub detail: String,
    /// §13: `WWW-Authenticate: Bearer` (only the bearer-dependency 401 sets this).
    pub www_authenticate: bool,
}

impl AppError {
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
            www_authenticate: false,
        }
    }

    /// Add `WWW-Authenticate: Bearer` (§13).
    pub fn with_www_authenticate(mut self) -> Self {
        self.www_authenticate = true;
        self
    }

    // ---------------------------------------------------------------------
    // 401 — §11
    // ---------------------------------------------------------------------

    /// `401` `Valid bearer token required` + `WWW-Authenticate: Bearer` — `get_current_user`.
    pub fn valid_bearer_token_required() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "Valid bearer token required").with_www_authenticate()
    }

    /// `401` `Invalid email or password, or the account is temporarily locked.` — `POST /auth/login`.
    pub fn invalid_credentials() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "Invalid email or password, or the account is temporarily locked.",
        )
    }

    /// `401` `Not signed in` — `POST /auth/refresh` with no cookie.
    pub fn not_signed_in() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "Not signed in")
    }

    /// `401` `Your session has expired. Please sign in again.` — refresh token unusable.
    pub fn session_expired() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "Your session has expired. Please sign in again.",
        )
    }

    // ---------------------------------------------------------------------
    // 403 — §11
    // ---------------------------------------------------------------------

    /// `403` `Missing client header` — refresh/logout when `X-OpenHunt-Client != web`.
    pub fn missing_client_header() -> Self {
        Self::new(StatusCode::FORBIDDEN, "Missing client header")
    }

    /// `403` `Sign-ups are closed on this server.` — `POST /auth/signup`.
    pub fn signups_closed() -> Self {
        Self::new(StatusCode::FORBIDDEN, "Sign-ups are closed on this server.")
    }

    /// `403` `This email address is not on the invite list.` — `POST /auth/signup`.
    pub fn email_not_invited() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "This email address is not on the invite list.",
        )
    }

    /// `403` `Your current password is not correct.` — `POST /auth/change-password`.
    pub fn current_password_incorrect() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "Your current password is not correct.",
        )
    }

    /// `403` `Your password is not correct.` — `DELETE /auth/account` (different string on purpose, §13.5).
    pub fn password_incorrect() -> Self {
        Self::new(StatusCode::FORBIDDEN, "Your password is not correct.")
    }

    /// `403` `Admin access required` — `require_admin` (`POST /companies`).
    pub fn admin_required() -> Self {
        Self::new(StatusCode::FORBIDDEN, "Admin access required")
    }

    // ---------------------------------------------------------------------
    // 404 — §11 (+ framework defaults from §0)
    // ---------------------------------------------------------------------

    /// `404` `Job not found` — job detail/status/draft endpoints.
    pub fn job_not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "Job not found")
    }

    /// `404` `No draft yet for this job` — `GET /jobs/{job_id}/draft`.
    pub fn no_draft() -> Self {
        Self::new(StatusCode::NOT_FOUND, "No draft yet for this job")
    }

    /// `404` `No CV uploaded` — `GET /profile/cv/download`.
    pub fn no_cv_uploaded() -> Self {
        Self::new(StatusCode::NOT_FOUND, "No CV uploaded")
    }

    /// `404` `Tracked Gmail thread not found.` — `DELETE /integrations/gmail/threads/{id}`.
    pub fn tracked_thread_not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "Tracked Gmail thread not found.")
    }

    /// `404` `Not Found` — FastAPI's default body for an unknown path (§0).
    pub fn route_not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "Not Found")
    }

    /// `405` `Method Not Allowed` — FastAPI's default body for a wrong method (§0).
    pub fn method_not_allowed() -> Self {
        Self::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
    }

    // ---------------------------------------------------------------------
    // 409 — §11
    // ---------------------------------------------------------------------

    /// `409` `An account with this email already exists.` — `POST /auth/signup`.
    pub fn email_already_registered() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "An account with this email already exists.",
        )
    }

    /// `409` `A company with this name or ATS board slug already exists` — `POST /companies`
    /// (note: no trailing period).
    pub fn company_already_exists() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "A company with this name or ATS board slug already exists",
        )
    }

    /// `409` `Connect a Gmail account first.` — Gmail threads / track endpoints.
    pub fn gmail_not_connected() -> Self {
        Self::new(StatusCode::CONFLICT, "Connect a Gmail account first.")
    }

    // ---------------------------------------------------------------------
    // 413 — §11
    // ---------------------------------------------------------------------

    /// `413` `The file is too large.` — `PUT /profile/cv` (CV_MAX_BYTES).
    pub fn file_too_large() -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "The file is too large.")
    }

    // ---------------------------------------------------------------------
    // 422 — §11
    // ---------------------------------------------------------------------

    /// `422` `Enter a valid email address.`
    pub fn invalid_email() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Enter a valid email address.",
        )
    }

    /// `422` `Use a password with at least 10 characters.` (§13: MIN_PASSWORD_LENGTH = 10).
    pub fn password_too_short() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use a password with at least 10 characters.",
        )
    }

    /// `422` `Use a password with at most 128 characters.` (§13: MAX_PASSWORD_LENGTH = 128).
    pub fn password_too_long() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use a password with at most 128 characters.",
        )
    }

    /// `422` `That password is too common. Pick something less guessable.`
    pub fn password_too_common() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "That password is too common. Pick something less guessable.",
        )
    }

    /// `422` `The password should not contain your email name.`
    pub fn password_contains_email_name() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The password should not contain your email name.",
        )
    }

    /// `422` `Choose a password you have not used for this account just now.`
    pub fn password_reused() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Choose a password you have not used for this account just now.",
        )
    }

    /// `422` `The file is empty.` — `PUT /profile/cv`.
    pub fn cv_file_empty() -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "The file is empty.")
    }

    /// `422` `Upload a PDF, a Word (.docx) file, or a plain text file.`
    pub fn cv_unsupported_type() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Upload a PDF, a Word (.docx) file, or a plain text file.",
        )
    }

    /// `422` `This PDF is password protected. Remove the password and upload it again.`
    pub fn cv_pdf_password_protected() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This PDF is password protected. Remove the password and upload it again.",
        )
    }

    /// `422` `Could not read this PDF. Try exporting it again or upload a .docx.`
    pub fn cv_pdf_unreadable() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Could not read this PDF. Try exporting it again or upload a .docx.",
        )
    }

    /// `422` `This Word file is too large to read.`
    pub fn cv_docx_too_large() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This Word file is too large to read.",
        )
    }

    /// `422` `This does not look like a Word (.docx) document.`
    pub fn cv_docx_invalid() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This does not look like a Word (.docx) document.",
        )
    }

    /// `422` `Could not read this Word file.`
    pub fn cv_docx_unreadable() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Could not read this Word file.",
        )
    }

    /// `422` `No readable text was found. Scanned images are not supported; upload a text-based PDF or a .docx.`
    pub fn cv_no_readable_text() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "No readable text was found. Scanned images are not supported; upload a text-based PDF or a .docx.",
        )
    }

    /// `422` `<GmailValidationError>`: `Application not found for this account.`
    pub fn gmail_application_not_found() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Application not found for this account.",
        )
    }

    /// `422` `<GmailValidationError>`: `Only a thread containing mail sent from this Gmail account can be tracked.`
    pub fn gmail_thread_not_sent_by_user() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Only a thread containing mail sent from this Gmail account can be tracked.",
        )
    }

    // ---------------------------------------------------------------------
    // 502 / 503 — §11 (dynamic GmailError messages; §7.4 lists the known set)
    // ---------------------------------------------------------------------

    /// `502` `{"detail": "<GmailError message>"}` — Gmail threads / track endpoints.
    pub fn gmail_bad_gateway(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, detail)
    }

    /// `503` `{"detail": "<GmailError message>"}` — `GET /integrations/gmail/connect`.
    pub fn gmail_service_unavailable(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, detail)
    }

    /// `503` `Gmail OAuth is not configured on this server.` — Gmail connect, unconfigured.
    pub fn gmail_oauth_not_configured() -> Self {
        Self::gmail_service_unavailable("Gmail OAuth is not configured on this server.")
    }

    // ---------------------------------------------------------------------
    // 500 — §0 (unhandled exception => Starlette plain-text 500)
    // ---------------------------------------------------------------------

    /// `500` — logs `detail`, responds with Starlette's plain-text `Internal Server Error`.
    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, detail)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        // §0: FastAPI installs no custom exception handler, so a 500 is NOT JSON.
        // Starlette's ServerErrorMiddleware returns `text/plain; charset=utf-8` with the
        // literal body `Internal Server Error`; the original detail only reaches the logs.
        if self.status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(detail = %self.detail, "internal server error");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "Internal Server Error",
            )
                .into_response();
        }

        let mut response = (self.status, Json(json!({ "detail": self.detail }))).into_response();
        if self.www_authenticate {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

// -------------------------------------------------------------------------
// §7.4 / §11 — verbatim GmailError messages, ready for the integrations handlers.
// -------------------------------------------------------------------------

/// `502` `"Gmail API request failed."`
pub const GMAIL_API_REQUEST_FAILED: &str = "Gmail API request failed.";
/// `502` `"Gmail returned a thread without messages."`
pub const GMAIL_THREAD_WITHOUT_MESSAGES: &str = "Gmail returned a thread without messages.";
/// `502` `"Gmail authorization expired; reconnect the account."`
pub const GMAIL_AUTHORIZATION_EXPIRED: &str = "Gmail authorization expired; reconnect the account.";
/// `502` `"Stored Gmail credentials cannot be decrypted; check SECRET_KEY."`
pub const GMAIL_CREDENTIALS_UNDECRYPTABLE: &str =
    "Stored Gmail credentials cannot be decrypted; check SECRET_KEY.";
/// `502` `"Google OAuth request failed."`
pub const GOOGLE_OAUTH_REQUEST_FAILED: &str = "Google OAuth request failed.";
/// `502` `"Google OAuth returned an invalid token response."`
pub const GOOGLE_OAUTH_INVALID_TOKEN_RESPONSE: &str =
    "Google OAuth returned an invalid token response.";
/// `502` `"Google did not return a refreshed access token."`
pub const GOOGLE_NO_REFRESHED_ACCESS_TOKEN: &str =
    "Google did not return a refreshed access token.";
/// `502` `"Gmail API returned an invalid response."`
pub const GMAIL_API_INVALID_RESPONSE: &str = "Gmail API returned an invalid response.";
/// `502` `"Google did not verify the connected Gmail address."`
pub const GOOGLE_ADDRESS_NOT_VERIFIED: &str = "Google did not verify the connected Gmail address.";
/// `502` `"Could not verify the connected Google account."`
pub const GOOGLE_ACCOUNT_UNVERIFIABLE: &str = "Could not verify the connected Google account.";

/// `502` `"Gmail API returned HTTP <code>."` — the code is interpolated at runtime.
pub fn gmail_api_http_status(code: u16) -> AppError {
    AppError::gmail_bad_gateway(format!("Gmail API returned HTTP {code}."))
}

/// `502` `"Gmail API returned an invalid response."`
pub fn gmail_api_invalid_response() -> AppError {
    AppError::gmail_bad_gateway(GMAIL_API_INVALID_RESPONSE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body_of(err: AppError) -> (StatusCode, serde_json::Value) {
        let response = err.into_response();
        let status = response.status();
        let bytes = futures_body_to_bytes(response.into_body());
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// Tiny sync drain so the catalog tests do not need a runtime.
    fn futures_body_to_bytes(body: axum::body::Body) -> Vec<u8> {
        // `Body::into_data_stream` needs a runtime; these bodies are small and fully buffered,
        // so a current-thread runtime is enough.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap()
                .to_vec()
        })
    }

    /// §11 rows (every non-dynamic catalog entry). Each asserts status + verbatim detail.
    #[test]
    fn catalog_status_and_detail_are_verbatim() {
        let cases: &[(AppError, u16, &str)] = &[
            (
                AppError::valid_bearer_token_required(),
                401,
                "Valid bearer token required",
            ),
            (
                AppError::invalid_credentials(),
                401,
                "Invalid email or password, or the account is temporarily locked.",
            ),
            (AppError::not_signed_in(), 401, "Not signed in"),
            (
                AppError::session_expired(),
                401,
                "Your session has expired. Please sign in again.",
            ),
            (
                AppError::missing_client_header(),
                403,
                "Missing client header",
            ),
            (
                AppError::signups_closed(),
                403,
                "Sign-ups are closed on this server.",
            ),
            (
                AppError::email_not_invited(),
                403,
                "This email address is not on the invite list.",
            ),
            (
                AppError::current_password_incorrect(),
                403,
                "Your current password is not correct.",
            ),
            (
                AppError::password_incorrect(),
                403,
                "Your password is not correct.",
            ),
            (AppError::admin_required(), 403, "Admin access required"),
            (AppError::job_not_found(), 404, "Job not found"),
            (
                AppError::no_draft(),
                404,
                "No draft yet for this job",
            ),
            (AppError::no_cv_uploaded(), 404, "No CV uploaded"),
            (
                AppError::tracked_thread_not_found(),
                404,
                "Tracked Gmail thread not found.",
            ),
            (
                AppError::email_already_registered(),
                409,
                "An account with this email already exists.",
            ),
            (
                AppError::company_already_exists(),
                409,
                "A company with this name or ATS board slug already exists",
            ),
            (
                AppError::gmail_not_connected(),
                409,
                "Connect a Gmail account first.",
            ),
            (
                AppError::file_too_large(),
                413,
                "The file is too large.",
            ),
            (
                AppError::invalid_email(),
                422,
                "Enter a valid email address.",
            ),
            (
                AppError::password_too_short(),
                422,
                "Use a password with at least 10 characters.",
            ),
            (
                AppError::password_too_long(),
                422,
                "Use a password with at most 128 characters.",
            ),
            (
                AppError::password_too_common(),
                422,
                "That password is too common. Pick something less guessable.",
            ),
            (
                AppError::password_contains_email_name(),
                422,
                "The password should not contain your email name.",
            ),
            (
                AppError::password_reused(),
                422,
                "Choose a password you have not used for this account just now.",
            ),
            (AppError::cv_file_empty(), 422, "The file is empty."),
            (
                AppError::cv_unsupported_type(),
                422,
                "Upload a PDF, a Word (.docx) file, or a plain text file.",
            ),
            (
                AppError::cv_pdf_password_protected(),
                422,
                "This PDF is password protected. Remove the password and upload it again.",
            ),
            (
                AppError::cv_pdf_unreadable(),
                422,
                "Could not read this PDF. Try exporting it again or upload a .docx.",
            ),
            (
                AppError::cv_docx_too_large(),
                422,
                "This Word file is too large to read.",
            ),
            (
                AppError::cv_docx_invalid(),
                422,
                "This does not look like a Word (.docx) document.",
            ),
            (
                AppError::cv_docx_unreadable(),
                422,
                "Could not read this Word file.",
            ),
            (
                AppError::cv_no_readable_text(),
                422,
                "No readable text was found. Scanned images are not supported; upload a text-based PDF or a .docx.",
            ),
            (
                AppError::gmail_application_not_found(),
                422,
                "Application not found for this account.",
            ),
            (
                AppError::gmail_thread_not_sent_by_user(),
                422,
                "Only a thread containing mail sent from this Gmail account can be tracked.",
            ),
            (
                AppError::gmail_oauth_not_configured(),
                503,
                "Gmail OAuth is not configured on this server.",
            ),
        ];

        assert!(
            cases.len() >= 12,
            "spec asks for at least a third of the catalog"
        );

        for (err, status, detail) in cases {
            let (got_status, body) = body_of(err.clone());
            assert_eq!(got_status.as_u16(), *status, "status for {detail:?}");
            assert_eq!(
                body,
                serde_json::json!({ "detail": detail }),
                "body for {detail:?}"
            );
        }
    }

    #[test]
    fn bearer_401_sets_www_authenticate() {
        let response = AppError::valid_bearer_token_required().into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer"
        );
    }

    #[test]
    fn non_bearer_errors_have_no_www_authenticate() {
        let response = AppError::invalid_credentials().into_response();
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
    }

    #[test]
    fn gmail_502_keeps_dynamic_message() {
        let (status, body) = body_of(gmail_api_http_status(429));
        assert_eq!(status.as_u16(), 502);
        assert_eq!(
            body,
            serde_json::json!({ "detail": "Gmail API returned HTTP 429." })
        );
    }

    #[test]
    fn internal_500_is_plain_text_per_spec_0() {
        let response = AppError::internal("secret db url").into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        let bytes = futures_body_to_bytes(response.into_body());
        assert_eq!(bytes, b"Internal Server Error");
    }

    #[test]
    fn framework_defaults_are_json() {
        let (status, body) = body_of(AppError::route_not_found());
        assert_eq!(status.as_u16(), 404);
        assert_eq!(body, serde_json::json!({ "detail": "Not Found" }));

        let (status, body) = body_of(AppError::method_not_allowed());
        assert_eq!(status.as_u16(), 405);
        assert_eq!(body, serde_json::json!({ "detail": "Method Not Allowed" }));
    }
}
