//! Configuration — Rust port of `api/app/core/config.py` (SPEC_INFRA §2).
//!
//! Parity notes:
//! * Env var name = field name uppercased (`pydantic-settings BaseSettings`).
//! * `SECRET_KEY` and `DATABASE_URL` are required — a missing value aborts boot.
//! * A missing `.env` file is fine (Render injects env vars, no file).
//! * There is exactly one module-level instance, loaded once ([`load_or_panic`]).
//!
//! Rust equivalent of the pydantic production validator:
//! `len(secret_key) >= 32` **and** `"replace"` not in `secret_key.lower()`, else the
//! boot error `"production SECRET_KEY must be a strong random value"`.

use std::collections::HashSet;
use std::fmt;
use std::sync::OnceLock;

/// Fallback used when `USER_AGENT` is absent (verbatim default, §2.2).
pub const DEFAULT_USER_AGENT: &str = "openHunt/0.1 (+https://example.com; contact@example.com)";
/// Default frontend origin list (§2.2 / SPEC_API §0).
pub const DEFAULT_CORS_ORIGIN: &str = "http://localhost:3000";

/// `SECRET_KEY` production validator message (verbatim).
pub const WEAK_PRODUCTION_SECRET_KEY: &str = "production SECRET_KEY must be a strong random value";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("missing required environment variable {0}")]
    Missing(&'static str),

    #[error("invalid value for {name}: {value:?} (expected {expected})")]
    Invalid {
        name: &'static str,
        value: String,
        expected: &'static str,
    },

    /// Production-only check. The `Display` text is the exact Python boot error.
    #[error("{WEAK_PRODUCTION_SECRET_KEY}")]
    WeakProductionSecretKey,
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// The full §2.2 env-var table.
///
/// Numeric types mirror the consumers already present in the app shell:
/// `api_timeout_seconds: u64`, `cv_max_bytes: usize`, `access_token_expire_minutes: i64`,
/// `refresh_token_days: i64`. The rest stay `i64` like pydantic `int`.
#[derive(Clone)]
pub struct Settings {
    /// `SECRET_KEY` (required) — JWT HS256 key + Fernet key material.
    pub secret_key: String,
    /// `DATABASE_URL` (required) — normalized to a `postgresql://` URL sqlx accepts.
    pub database_url: String,

    /// `APP_NAME` — default `openHunt`.
    pub app_name: String,
    /// `APP_ENV` — default `development`; `"production"` (case-insensitive) flips
    /// [`cookie_secure`](Self::cookie_secure) and enables the SECRET_KEY validator.
    pub app_env: String,
    /// `API_HOST` — default `0.0.0.0` (uvicorn bind host in Python).
    pub api_host: String,
    /// `API_PORT` — default `8000` (uvicorn port when Render's `PORT` is unset).
    pub api_port: u16,
    /// `CORS_ORIGINS` — default `["http://localhost:3000"]`; JSON array in env.
    pub cors_origins: Vec<String>,

    /// `ACCESS_TOKEN_EXPIRE_MINUTES` — default `15` (900 s JWT TTL).
    pub access_token_expire_minutes: i64,
    /// `JOB_FETCH_INTERVAL_MINUTES` — default `30`.
    pub job_fetch_interval_minutes: i64,
    /// `MAX_JOBS_PER_RUN` — default `50`.
    pub max_jobs_per_run: i64,
    /// `REQUEST_TIMEOUT_SECONDS` — default `20` (robots.txt + board HTML).
    pub request_timeout_seconds: u64,
    /// `REQUESTS_PER_MINUTE` — default `20` (global outbound limiter).
    pub requests_per_minute: i64,
    /// `USER_AGENT` — default [`DEFAULT_USER_AGENT`].
    pub user_agent: String,
    /// `API_TIMEOUT_SECONDS` — default `20` (ATS/CDX/search/AI/Gmail/Telegram).
    pub api_timeout_seconds: u64,

    /// `REFRESH_TOKEN_DAYS` — default `30` (cookie max-age + DB expiry).
    pub refresh_token_days: i64,
    /// `REFRESH_COOKIE_NAME` — default `openhunt_refresh`.
    pub refresh_cookie_name: String,
    /// `MAX_FAILED_LOGINS` — default `5`.
    pub max_failed_logins: i64,
    /// `LOCKOUT_MINUTES` — default `15`.
    pub lockout_minutes: i64,
    /// `SIGNUP_ENABLED` — default `true`.
    pub signup_enabled: bool,
    /// `ALLOWED_SIGNUP_EMAILS` — raw comma-separated string, default `""`.
    pub allowed_signup_emails: String,
    /// Derived §2.3: comma-split, trimmed, empties dropped, casefolded.
    pub allowed_signup_email_set: HashSet<String>,
    /// Derived §2.3: `app_env.lower() == "production"` (refresh cookie `Secure`).
    pub cookie_secure: bool,

    /// `CV_MAX_BYTES` — default `3_000_000`.
    pub cv_max_bytes: usize,
    /// `DISCOVERY_MAX_QUERIES_PER_RUN` — default `4`.
    pub discovery_max_queries_per_run: i64,
    /// `DISCOVERY_MAX_VALIDATIONS_PER_RUN` — default `15`.
    pub discovery_max_validations_per_run: i64,

    /// `SERPAPI_API_KEY` — default `""` (source disabled when empty).
    pub serpapi_api_key: String,
    /// `SERPAPI_MONTHLY_CAP` — default `250`.
    pub serpapi_monthly_cap: i64,
    /// `SERPER_API_KEY` — default `""`.
    pub serper_api_key: String,
    /// `SERPER_DAILY_CAP` — default `20`.
    pub serper_daily_cap: i64,
    /// `SERPER_TOTAL_CAP` — default `2000`.
    pub serper_total_cap: i64,
    /// `COMMONCRAWL_ENABLED` — default `true`.
    pub commoncrawl_enabled: bool,
    /// `COMMONCRAWL_MAX_URLS_PER_HOST` — default `500`.
    pub commoncrawl_max_urls_per_host: i64,

    /// `GMAIL_CLIENT_ID` — default `""`.
    pub gmail_client_id: String,
    /// `GMAIL_CLIENT_SECRET` — default `""`.
    pub gmail_client_secret: String,
    /// `GMAIL_REDIRECT_URI` — default `""`.
    pub gmail_redirect_uri: String,
    /// `WEB_APP_URL` — default `http://localhost:3000`.
    pub web_app_url: String,
    /// `GMAIL_POLL_INTERVAL_MINUTES` — default `10`.
    pub gmail_poll_interval_minutes: i64,

    /// `TELEGRAM_BOT_TOKEN` — default `""`.
    pub telegram_bot_token: String,
    /// `TELEGRAM_CHAT_ID` — default `""`.
    pub telegram_chat_id: String,

    /// `AI_REQUESTS_PER_MINUTE` — default `10` (per-provider limiter).
    pub ai_requests_per_minute: i64,
    /// `GROQ_API_KEY` — default `""`.
    pub groq_api_key: String,
    /// `GROQ_MODEL` — default `openai/gpt-oss-120b`.
    pub groq_model: String,
    /// `GROQ_DAILY_CAP` — default `200`.
    pub groq_daily_cap: i64,
    /// `GEMINI_API_KEY` — default `""`.
    pub gemini_api_key: String,
    /// `GEMINI_MODEL` — default `gemini-2.5-flash-lite`.
    pub gemini_model: String,
    /// `GEMINI_DAILY_CAP` — default `100`.
    pub gemini_daily_cap: i64,
    /// `CLOUDFLARE_API_TOKEN` — default `""` (also needs `CLOUDFLARE_ACCOUNT_ID`).
    pub cloudflare_api_token: String,
    /// `CLOUDFLARE_ACCOUNT_ID` — default `""`.
    pub cloudflare_account_id: String,
    /// `CLOUDFLARE_MODEL` — default `@cf/meta/llama-3.3-70b-instruct-fp8-fast`.
    pub cloudflare_model: String,
    /// `CLOUDFLARE_DAILY_CAP` — default `100`.
    pub cloudflare_daily_cap: i64,
}

impl Settings {
    /// Load from the process environment (plus a best-effort `.env` when a variable is
    /// still absent). This is the only constructor that can fail on missing values.
    pub fn from_env() -> Result<Self, ConfigError> {
        load_dotenv();
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Pure, testable constructor. `lookup` returns the raw env value for a name.
    ///
    /// Values use pydantic-settings semantics: a *present but empty* value is a value
    /// (so `SECRET_KEY=""` is not "missing"), while a missing key takes the default.
    pub fn from_lookup<F>(lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let secret_key = required(&lookup, "SECRET_KEY")?;
        // §2.2: accept plain Neon URLs; sqlx wants a standard `postgresql://` URL.
        let database_url = normalize_database_url(&required(&lookup, "DATABASE_URL")?);

        let app_env = string_or(&lookup, "APP_ENV", "development");
        let allowed_signup_emails = string_or(&lookup, "ALLOWED_SIGNUP_EMAILS", "");
        let allowed_signup_email_set = parse_signup_allowlist(&allowed_signup_emails);

        let settings = Self {
            secret_key,
            database_url,

            app_name: string_or(&lookup, "APP_NAME", "openHunt"),
            cookie_secure: app_env.eq_ignore_ascii_case("production"),
            app_env,
            api_host: string_or(&lookup, "API_HOST", "0.0.0.0"),
            api_port: uint_or(&lookup, "API_PORT", 8000)?,
            cors_origins: parse_cors_origins(lookup("CORS_ORIGINS"))?,

            access_token_expire_minutes: int_or(&lookup, "ACCESS_TOKEN_EXPIRE_MINUTES", 15)?,
            job_fetch_interval_minutes: int_or(&lookup, "JOB_FETCH_INTERVAL_MINUTES", 30)?,
            max_jobs_per_run: int_or(&lookup, "MAX_JOBS_PER_RUN", 50)?,
            request_timeout_seconds: uint_or(&lookup, "REQUEST_TIMEOUT_SECONDS", 20)?,
            requests_per_minute: int_or(&lookup, "REQUESTS_PER_MINUTE", 20)?,
            user_agent: string_or(&lookup, "USER_AGENT", DEFAULT_USER_AGENT),
            api_timeout_seconds: uint_or(&lookup, "API_TIMEOUT_SECONDS", 20)?,

            refresh_token_days: int_or(&lookup, "REFRESH_TOKEN_DAYS", 30)?,
            refresh_cookie_name: string_or(&lookup, "REFRESH_COOKIE_NAME", "openhunt_refresh"),
            max_failed_logins: int_or(&lookup, "MAX_FAILED_LOGINS", 5)?,
            lockout_minutes: int_or(&lookup, "LOCKOUT_MINUTES", 15)?,
            signup_enabled: bool_or(&lookup, "SIGNUP_ENABLED", true)?,
            allowed_signup_emails,
            allowed_signup_email_set,

            cv_max_bytes: uint_or(&lookup, "CV_MAX_BYTES", 3_000_000)?,
            discovery_max_queries_per_run: int_or(&lookup, "DISCOVERY_MAX_QUERIES_PER_RUN", 4)?,
            discovery_max_validations_per_run: int_or(
                &lookup,
                "DISCOVERY_MAX_VALIDATIONS_PER_RUN",
                15,
            )?,

            serpapi_api_key: string_or(&lookup, "SERPAPI_API_KEY", ""),
            serpapi_monthly_cap: int_or(&lookup, "SERPAPI_MONTHLY_CAP", 250)?,
            serper_api_key: string_or(&lookup, "SERPER_API_KEY", ""),
            serper_daily_cap: int_or(&lookup, "SERPER_DAILY_CAP", 20)?,
            serper_total_cap: int_or(&lookup, "SERPER_TOTAL_CAP", 2000)?,
            commoncrawl_enabled: bool_or(&lookup, "COMMONCRAWL_ENABLED", true)?,
            commoncrawl_max_urls_per_host: int_or(&lookup, "COMMONCRAWL_MAX_URLS_PER_HOST", 500)?,

            gmail_client_id: string_or(&lookup, "GMAIL_CLIENT_ID", ""),
            gmail_client_secret: string_or(&lookup, "GMAIL_CLIENT_SECRET", ""),
            gmail_redirect_uri: string_or(&lookup, "GMAIL_REDIRECT_URI", ""),
            web_app_url: string_or(&lookup, "WEB_APP_URL", "http://localhost:3000"),
            gmail_poll_interval_minutes: int_or(&lookup, "GMAIL_POLL_INTERVAL_MINUTES", 10)?,

            telegram_bot_token: string_or(&lookup, "TELEGRAM_BOT_TOKEN", ""),
            telegram_chat_id: string_or(&lookup, "TELEGRAM_CHAT_ID", ""),

            ai_requests_per_minute: int_or(&lookup, "AI_REQUESTS_PER_MINUTE", 10)?,
            groq_api_key: string_or(&lookup, "GROQ_API_KEY", ""),
            groq_model: string_or(&lookup, "GROQ_MODEL", "openai/gpt-oss-120b"),
            groq_daily_cap: int_or(&lookup, "GROQ_DAILY_CAP", 200)?,
            gemini_api_key: string_or(&lookup, "GEMINI_API_KEY", ""),
            gemini_model: string_or(&lookup, "GEMINI_MODEL", "gemini-2.5-flash-lite"),
            gemini_daily_cap: int_or(&lookup, "GEMINI_DAILY_CAP", 100)?,
            cloudflare_api_token: string_or(&lookup, "CLOUDFLARE_API_TOKEN", ""),
            cloudflare_account_id: string_or(&lookup, "CLOUDFLARE_ACCOUNT_ID", ""),
            cloudflare_model: string_or(
                &lookup,
                "CLOUDFLARE_MODEL",
                "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
            ),
            cloudflare_daily_cap: int_or(&lookup, "CLOUDFLARE_DAILY_CAP", 100)?,
        };

        // §2.3: the only production-gated validation.
        settings.validate()?;
        Ok(settings)
    }

    /// §2.3 production-only SECRET_KEY check (exact Python predicate + message).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.is_production() {
            let weak_length = self.secret_key.chars().count() < 32;
            let placeholder = self.secret_key.to_lowercase().contains("replace");
            if weak_length || placeholder {
                return Err(ConfigError::WeakProductionSecretKey);
            }
        }
        Ok(())
    }

    /// `cookie_secure` is stored as a field for cheap access; this is the derivation
    /// rule (§2.3).
    pub fn is_production(&self) -> bool {
        self.app_env.eq_ignore_ascii_case("production")
    }

    /// §1.1: access-token TTL in seconds (`ACCESS_TOKEN_EXPIRE_MINUTES * 60`).
    pub fn access_token_ttl_seconds(&self) -> i64 {
        self.access_token_expire_minutes * 60
    }

    /// §1.2: refresh cookie `max_age` (`REFRESH_TOKEN_DAYS * 24 * 3600`).
    pub fn refresh_cookie_max_age_seconds(&self) -> i64 {
        self.refresh_token_days * 24 * 3600
    }

    /// §7.6: Telegram enabled iff both values are non-empty.
    pub fn telegram_configured(&self) -> bool {
        !self.telegram_bot_token.is_empty() && !self.telegram_chat_id.is_empty()
    }

    /// §SPEC_API 6: Gmail OAuth configured iff all three values are non-empty.
    pub fn gmail_oauth_configured(&self) -> bool {
        !self.gmail_client_id.is_empty()
            && !self.gmail_client_secret.is_empty()
            && !self.gmail_redirect_uri.is_empty()
    }

    /// §1.4 signup gate: closed when disabled; when an allowlist exists the normalized
    /// (casefolded, trimmed) email must be in it. Duplicate-email/`409` handling is a DB
    /// concern, not config.
    pub fn signup_allowed(&self, email: &str) -> bool {
        if !self.signup_enabled {
            return false;
        }
        if self.allowed_signup_email_set.is_empty() {
            return true;
        }
        self.allowed_signup_email_set
            .contains(&casefold(email.trim()))
    }

    /// One-line masked summary for startup logs. Never contains `SECRET_KEY` or the DB
    /// password (userinfo is replaced with `***`).
    pub fn masked_summary(&self) -> String {
        format!(
            "app={} env={} addr={}:{} db={} secret_key=*** cors={:?} \
             access_ttl={}m refresh={}d signup={} allowlist={} logins={}/{}m",
            self.app_name,
            self.app_env,
            self.api_host,
            self.api_port,
            mask_database_url(&self.database_url),
            self.cors_origins,
            self.access_token_expire_minutes,
            self.refresh_token_days,
            self.signup_enabled,
            self.allowed_signup_email_set.len(),
            self.max_failed_logins,
            self.lockout_minutes,
        )
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("app_name", &self.app_name)
            .field("app_env", &self.app_env)
            .field("api_host", &self.api_host)
            .field("api_port", &self.api_port)
            .field("secret_key", &"***")
            .field("database_url", &mask_database_url(&self.database_url))
            .field("cors_origins", &self.cors_origins)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Global instance (§2.1: one module-level `settings`, constructed once)
// ---------------------------------------------------------------------------

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Load config once. Returns the already-loaded instance if called again.
pub fn try_load() -> Result<&'static Settings, ConfigError> {
    if let Some(settings) = SETTINGS.get() {
        return Ok(settings);
    }
    let loaded = Settings::from_env()?;
    // Concurrent first calls: one wins, everyone returns the winner.
    let _ = SETTINGS.set(loaded);
    Ok(SETTINGS.get().expect("settings initialized above"))
}

/// Startup entry point: load or abort the process with the config error.
pub fn load_or_panic() -> &'static Settings {
    try_load().unwrap_or_else(|err| panic!("invalid configuration: {err}"))
}

/// Access the loaded instance (panics with an actionable message if boot skipped it).
pub fn settings() -> &'static Settings {
    SETTINGS
        .get()
        .expect("config::load_or_panic() must run before config::settings()")
}

/// Non-panicking accessor for optional use sites and tests.
pub fn get() -> Option<&'static Settings> {
    SETTINGS.get()
}

// ---------------------------------------------------------------------------
// Parsing helpers
// ---------------------------------------------------------------------------

fn required<F>(lookup: &F, name: &'static str) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(name).ok_or(ConfigError::Missing(name))
}

fn string_or<F>(lookup: &F, name: &str, default: &str) -> String
where
    F: Fn(&str) -> Option<String>,
{
    lookup(name).unwrap_or_else(|| default.to_string())
}

fn int_or<F>(lookup: &F, name: &'static str, default: i64) -> Result<i64, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match lookup(name) {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| ConfigError::Invalid {
            name,
            value: raw,
            expected: "an integer",
        }),
    }
}

/// Non-negative integer for timeouts/limits/ports. Python would accept negatives, but
/// `Duration::from_secs`/body limits cannot represent them, so reject at boot.
fn uint_or<F, T>(lookup: &F, name: &'static str, default: T) -> Result<T, ConfigError>
where
    F: Fn(&str) -> Option<String>,
    T: TryFrom<u64>,
{
    match lookup(name) {
        None => Ok(default),
        Some(raw) => {
            let parsed = raw
                .trim()
                .parse::<u64>()
                .map_err(|_| ConfigError::Invalid {
                    name,
                    value: raw.clone(),
                    expected: "a non-negative integer",
                })?;
            T::try_from(parsed).map_err(|_| ConfigError::Invalid {
                name,
                value: raw,
                expected: "a non-negative integer in range",
            })
        }
    }
}

/// pydantic bool parsing (case-insensitive): true/1/yes/on/t/y, false/0/no/off/f/n.
fn bool_or<F>(lookup: &F, name: &'static str, default: bool) -> Result<bool, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    match lookup(name) {
        None => Ok(default),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "t" | "y" => Ok(true),
            "false" | "0" | "no" | "off" | "f" | "n" => Ok(false),
            _ => Err(ConfigError::Invalid {
                name,
                value: raw,
                expected: "a boolean (true/false)",
            }),
        },
    }
}

/// §2.2: `CORS_ORIGINS` is a JSON array in the environment
/// (`CORS_ORIGINS='["https://…"]'`). A comma-separated fallback is accepted because it
/// is unambiguous and harmless; valid JSON always wins.
fn parse_cors_origins(raw: Option<String>) -> Result<Vec<String>, ConfigError> {
    let Some(raw) = raw else {
        return Ok(vec![DEFAULT_CORS_ORIGIN.to_string()]);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        return serde_json::from_str::<Vec<String>>(trimmed).map_err(|_| ConfigError::Invalid {
            name: "CORS_ORIGINS",
            value: raw,
            expected: "a JSON array of strings",
        });
    }
    Ok(trimmed
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_string)
        .collect())
}

/// §2.3: split on `,`, strip whitespace, drop empties, casefold.
fn parse_signup_allowlist(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(casefold)
        .collect()
}

/// Python `str.casefold()` equivalent for the characters that can appear in an email
/// allowlist. `to_lowercase` handles Unicode; the German sharp-s mapping is included
/// because it is the common casefold-only difference (`ß` → `ss`).
pub fn casefold(value: &str) -> String {
    let mut folded = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            'ß' | 'ẞ' => folded.push_str("ss"),
            _ => folded.extend(ch.to_lowercase()),
        }
    }
    folded
}

/// §2.2 `use_psycopg_driver` analogue.
///
/// Python rewrites `postgres://`/`postgresql://` to `postgresql+psycopg://`. sqlx wants
/// the opposite: a plain `postgresql://` URL with any driver suffix removed.
pub fn normalize_database_url(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return raw.to_string();
    };
    // Drop a `+driver` suffix (e.g. `postgresql+psycopg://`, `postgresql+asyncpg://`).
    let scheme = scheme.split('+').next().unwrap_or(scheme);
    let scheme = if scheme.eq_ignore_ascii_case("postgres") {
        "postgresql"
    } else {
        scheme
    };
    format!("{scheme}://{rest}")
}

/// Hide the password in a database URL for logs. Only userinfo credentials are masked;
/// Neon/Compose URLs put them there. Query-string passwords are not used by this app.
fn mask_database_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    if let Some((userinfo, host)) = rest.rsplit_once('@') {
        let user = userinfo.split(':').next().unwrap_or_default();
        let user = if user.is_empty() { "***" } else { user };
        format!("{scheme}://{user}:***@{host}")
    } else {
        url.to_string()
    }
}

// ---------------------------------------------------------------------------
// .env support (no dotenv crate — spec wants only a tiny loader)
// ---------------------------------------------------------------------------

/// Load the nearest `.env` from the cwd or up to 3 ancestors, without overwriting
/// already-set environment variables. Missing/unreadable files are ignored.
fn load_dotenv() {
    let Some(mut dir) = std::env::current_dir().ok() else {
        return;
    };
    for _ in 0..4 {
        let path = dir.join(".env");
        if path.is_file() {
            if let Ok(contents) = std::fs::read_to_string(&path) {
                for (key, value) in parse_dotenv(&contents) {
                    if std::env::var_os(&key).is_none() {
                        // SAFETY (edition 2021): this runs once during single-threaded
                        // startup, before the tokio runtime spins up request handlers.
                        std::env::set_var(key, value);
                    }
                }
            }
            return;
        }
        let Some(parent) = dir.parent() else {
            return;
        };
        dir = parent.to_path_buf();
    }
}

/// Minimal `.env` parser: `KEY=VALUE`, optional `export `, `#` comments, matching
/// single/double quotes. Values are taken literally (no escape processing).
fn parse_dotenv(contents: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for raw_line in contents.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            || key.starts_with(|ch: char| ch.is_ascii_digit())
        {
            continue;
        }

        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value[1..value.len() - 1].to_string()
        } else {
            // Strip an inline comment: `VALUE # comment`.
            match value.find(" #") {
                Some(idx) => value[..idx].trim_end().to_string(),
                None => value.to_string(),
            }
        };
        entries.push((key.to_string(), value));
    }
    entries
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::Path;

    const STRONG_SECRET: &str = "0123456789abcdef0123456789abcdef";
    const TEST_DB: &str = "postgresql://user:pass@db.example.com:5432/openhunt";

    fn base_env() -> HashMap<String, String> {
        HashMap::from([
            ("SECRET_KEY".to_string(), STRONG_SECRET.to_string()),
            ("DATABASE_URL".to_string(), TEST_DB.to_string()),
        ])
    }

    fn load(env: &HashMap<String, String>) -> Result<Settings, ConfigError> {
        Settings::from_lookup(|name| env.get(name).cloned())
    }

    fn load_ok(env: &HashMap<String, String>) -> Settings {
        load(env).expect("settings should parse")
    }

    #[test]
    fn defaults_match_the_spec_table() {
        let s = load_ok(&base_env());

        assert_eq!(s.app_name, "openHunt");
        assert_eq!(s.app_env, "development");
        assert!(!s.cookie_secure);
        assert_eq!(s.api_host, "0.0.0.0");
        assert_eq!(s.api_port, 8000);
        assert_eq!(s.cors_origins, vec!["http://localhost:3000"]);

        assert_eq!(s.access_token_expire_minutes, 15);
        assert_eq!(s.access_token_ttl_seconds(), 900);
        assert_eq!(s.job_fetch_interval_minutes, 30);
        assert_eq!(s.max_jobs_per_run, 50);
        assert_eq!(s.request_timeout_seconds, 20);
        assert_eq!(s.requests_per_minute, 20);
        assert_eq!(s.user_agent, DEFAULT_USER_AGENT);
        assert_eq!(s.api_timeout_seconds, 20);

        assert_eq!(s.refresh_token_days, 30);
        assert_eq!(s.refresh_cookie_max_age_seconds(), 2_592_000);
        assert_eq!(s.refresh_cookie_name, "openhunt_refresh");
        assert_eq!(s.max_failed_logins, 5);
        assert_eq!(s.lockout_minutes, 15);
        assert!(s.signup_enabled);
        assert_eq!(s.allowed_signup_emails, "");
        assert!(s.allowed_signup_email_set.is_empty());

        assert_eq!(s.cv_max_bytes, 3_000_000);
        assert_eq!(s.discovery_max_queries_per_run, 4);
        assert_eq!(s.discovery_max_validations_per_run, 15);

        assert_eq!(s.serpapi_api_key, "");
        assert_eq!(s.serpapi_monthly_cap, 250);
        assert_eq!(s.serper_api_key, "");
        assert_eq!(s.serper_daily_cap, 20);
        assert_eq!(s.serper_total_cap, 2000);
        assert!(s.commoncrawl_enabled);
        assert_eq!(s.commoncrawl_max_urls_per_host, 500);

        assert_eq!(s.gmail_client_id, "");
        assert_eq!(s.gmail_client_secret, "");
        assert_eq!(s.gmail_redirect_uri, "");
        assert_eq!(s.web_app_url, "http://localhost:3000");
        assert_eq!(s.gmail_poll_interval_minutes, 10);

        assert_eq!(s.telegram_bot_token, "");
        assert_eq!(s.telegram_chat_id, "");

        assert_eq!(s.ai_requests_per_minute, 10);
        assert_eq!(s.groq_api_key, "");
        assert_eq!(s.groq_model, "openai/gpt-oss-120b");
        assert_eq!(s.groq_daily_cap, 200);
        assert_eq!(s.gemini_api_key, "");
        assert_eq!(s.gemini_model, "gemini-2.5-flash-lite");
        assert_eq!(s.gemini_daily_cap, 100);
        assert_eq!(s.cloudflare_api_token, "");
        assert_eq!(s.cloudflare_account_id, "");
        assert_eq!(
            s.cloudflare_model,
            "@cf/meta/llama-3.3-70b-instruct-fp8-fast"
        );
        assert_eq!(s.cloudflare_daily_cap, 100);

        assert_eq!(s.database_url, TEST_DB);
        assert_eq!(s.secret_key, STRONG_SECRET);
    }

    #[test]
    fn required_variables_fail_fast() {
        assert!(matches!(
            Settings::from_lookup(|_| None),
            Err(ConfigError::Missing("SECRET_KEY"))
        ));

        let env = HashMap::from([("SECRET_KEY".to_string(), STRONG_SECRET.to_string())]);
        assert!(matches!(
            load(&env),
            Err(ConfigError::Missing("DATABASE_URL"))
        ));
    }

    #[test]
    fn database_url_is_normalized_for_sqlx() {
        assert_eq!(
            normalize_database_url("postgres://u:p@h/db"),
            "postgresql://u:p@h/db"
        );
        assert_eq!(
            normalize_database_url("postgresql+psycopg://u:p@h/db?sslmode=require"),
            "postgresql://u:p@h/db?sslmode=require"
        );
        assert_eq!(
            normalize_database_url("postgresql://u:p@h/db"),
            "postgresql://u:p@h/db"
        );
        // Everything after the scheme is untouched (host, port, params).
        assert_eq!(
            normalize_database_url("postgresql+asyncpg://u:p@h:6543/db?x=1&y=2"),
            "postgresql://u:p@h:6543/db?x=1&y=2"
        );
        assert_eq!(normalize_database_url("not-a-url"), "not-a-url");
    }

    #[test]
    fn production_flips_cookie_secure_case_insensitively() {
        for app_env in ["production", "PRODUCTION", "Production"] {
            let mut env = base_env();
            env.insert("APP_ENV".into(), app_env.into());
            let s = load_ok(&env);
            assert!(s.cookie_secure);
            assert!(s.is_production());
        }

        let mut env = base_env();
        env.insert("APP_ENV".into(), "staging".into());
        assert!(!load_ok(&env).cookie_secure);
    }

    #[test]
    fn production_secret_key_validator() {
        let mut env = base_env();
        env.insert("APP_ENV".into(), "production".into());
        env.insert("SECRET_KEY".into(), "short".into());
        assert!(matches!(
            load(&env),
            Err(ConfigError::WeakProductionSecretKey)
        ));
        assert_eq!(
            ConfigError::WeakProductionSecretKey.to_string(),
            "production SECRET_KEY must be a strong random value"
        );

        // 32+ chars but a placeholder value is still rejected.
        env.insert(
            "SECRET_KEY".into(),
            "please-replace-this-secret-key-value".into(),
        );
        assert!(matches!(
            load(&env),
            Err(ConfigError::WeakProductionSecretKey)
        ));

        // 31 chars is below the threshold, 32 is accepted.
        env.insert("SECRET_KEY".into(), "a".repeat(31));
        assert!(matches!(
            load(&env),
            Err(ConfigError::WeakProductionSecretKey)
        ));
        env.insert("SECRET_KEY".into(), "a".repeat(32));
        assert!(load(&env).is_ok());

        // In development the weak value is allowed (not production-gated).
        assert!(load(&base_env()).is_ok());
    }

    #[test]
    fn signup_allowlist_is_trimmed_and_casefolded() {
        let mut env = base_env();
        env.insert(
            "ALLOWED_SIGNUP_EMAILS".into(),
            "  Alice@Example.COM, ,bob@example.com, ".into(),
        );
        let s = load_ok(&env);
        assert_eq!(s.allowed_signup_email_set.len(), 2);
        assert!(s.allowed_signup_email_set.contains("alice@example.com"));
        assert!(s.allowed_signup_email_set.contains("bob@example.com"));

        assert!(s.signup_allowed("ALICE@example.com"));
        assert!(s.signup_allowed(" Bob@Example.com "));
        assert!(!s.signup_allowed("carol@example.com"));

        // Empty allowlist + enabled => open signup.
        let open = load_ok(&base_env());
        assert!(open.signup_allowed("anyone@example.com"));

        // Disabled => closed even if allowlisted.
        let mut closed_env = base_env();
        closed_env.insert("SIGNUP_ENABLED".into(), "false".into());
        closed_env.insert("ALLOWED_SIGNUP_EMAILS".into(), "alice@example.com".into());
        let closed = load_ok(&closed_env);
        assert!(!closed.signup_enabled);
        assert!(!closed.signup_allowed("alice@example.com"));
    }

    #[test]
    fn cors_origins_accepts_json_array_and_csv_fallback() {
        let mut env = base_env();
        env.insert(
            "CORS_ORIGINS".into(),
            r#"["https://openhunt.example","http://localhost:3000"]"#.into(),
        );
        assert_eq!(
            load_ok(&env).cors_origins,
            vec!["https://openhunt.example", "http://localhost:3000"]
        );

        env.insert(
            "CORS_ORIGINS".into(),
            "https://a.example, https://b.example".into(),
        );
        assert_eq!(
            load_ok(&env).cors_origins,
            vec!["https://a.example", "https://b.example"]
        );

        env.insert("CORS_ORIGINS".into(), "[not json".into());
        assert!(matches!(load(&env), Err(ConfigError::Invalid { .. })));
    }

    #[test]
    fn scalar_parsing_matches_pydantic_semantics() {
        let mut env = base_env();
        env.insert("SIGNUP_ENABLED".into(), "YES".into());
        env.insert("COMMONCRAWL_ENABLED".into(), "0".into());
        env.insert("API_PORT".into(), " 9000 ".into());
        env.insert("CV_MAX_BYTES".into(), "1000".into());
        env.insert("ACCESS_TOKEN_EXPIRE_MINUTES".into(), "20".into());

        let s = load_ok(&env);
        assert!(s.signup_enabled);
        assert!(!s.commoncrawl_enabled);
        assert_eq!(s.api_port, 9000);
        assert_eq!(s.cv_max_bytes, 1000);
        assert_eq!(s.access_token_expire_minutes, 20);

        env.insert("API_TIMEOUT_SECONDS".into(), "abc".into());
        assert!(matches!(load(&env), Err(ConfigError::Invalid { .. })));

        env.insert("API_TIMEOUT_SECONDS".into(), "-5".into());
        assert!(matches!(load(&env), Err(ConfigError::Invalid { .. })));

        env.insert("API_PORT".into(), "70000".into());
        assert!(matches!(load(&env), Err(ConfigError::Invalid { .. })));
    }

    #[test]
    fn masked_summary_never_leaks_secrets() {
        let s = load_ok(&base_env());
        let summary = s.masked_summary();
        assert!(summary.contains("env=development"));
        assert!(summary.contains("secret_key=***"));
        assert!(!summary.contains(STRONG_SECRET));
        assert!(!summary.contains("pass@"));
        assert!(summary.contains("user:***@db.example.com"));

        // Debug is masked too (a log of AppState must be safe).
        let debug = format!("{s:?}");
        assert!(!debug.contains(STRONG_SECRET));
        assert!(!debug.contains(":pass@"));
        assert!(debug.contains("***"));
    }

    #[test]
    fn dotenv_parser_handles_the_common_syntax() {
        let parsed = parse_dotenv(
            "\u{feff}# comment\n\
             SECRET_KEY=\"quoted value\"\n\
             export DATABASE_URL='postgres://u:p@h/db'\n\
             PLAIN=value # trailing comment\n\
             EMPTY=\n\
             INVALID LINE\n\
             1BAD=x\n\
             NUM=123\n",
        );
        let map: HashMap<_, _> = parsed.into_iter().collect();
        assert_eq!(map["SECRET_KEY"], "quoted value");
        assert_eq!(map["DATABASE_URL"], "postgres://u:p@h/db");
        assert_eq!(map["PLAIN"], "value");
        assert_eq!(map["EMPTY"], "");
        assert_eq!(map["NUM"], "123");
        assert!(!map.contains_key("INVALID LINE"));
        assert!(!map.contains_key("1BAD"));
    }

    #[test]
    fn dotenv_path_is_optional() {
        // Just exercise the walker: no assertion beyond "does not panic".
        assert!(!Path::new("this-file-does-not-exist").is_file());
        load_dotenv();
    }
}
