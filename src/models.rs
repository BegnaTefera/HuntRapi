//! Row structs and typed JSONB payloads for the schema at Alembic head
//! `0007_job_signals`.
//!
//! Parity contract: docs/specs/SPEC_DB.md §1 (columns/types), §5.1 (JSONB
//! shapes), §5.2 (enum + reserved words).  Every struct is `sqlx::FromRow`
//! and maps a `SELECT *` from its table one-to-one; `serde` is derived so the
//! same values can be handed to the HTTP layer without a second conversion.
//!
//! Timestamps are always `TIMESTAMPTZ`, decoded as `chrono::DateTime<Utc>`:
//! writers must pass aware-UTC values (§5.3).  `api_usage.day` is a `DATE`.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// §1.1 / §5.2 native enum: application_status
// ---------------------------------------------------------------------------

/// PostgreSQL native enum `application_status`.
///
/// The Python model stores the enum *values* (lowercase strings), not the
/// attribute names — `sqlx` and `serde` must therefore both use
/// `rename_all = "lowercase"`.  Enum declaration order matters: PostgreSQL
/// keeps it as `enumsortorder`, so `ORDER BY status` follows this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]
#[sqlx(type_name = "application_status", rename_all = "lowercase")]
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
    /// All nine values in PostgreSQL declaration order.
    pub const ALL: [ApplicationStatus; 9] = [
        ApplicationStatus::New,
        ApplicationStatus::Shortlisted,
        ApplicationStatus::Drafted,
        ApplicationStatus::Applied,
        ApplicationStatus::Replied,
        ApplicationStatus::Interview,
        ApplicationStatus::Rejected,
        ApplicationStatus::Offer,
        ApplicationStatus::Skipped,
    ];

    /// Lowercase wire/DB representation (also used in notification payloads).
    pub const fn as_str(self) -> &'static str {
        match self {
            ApplicationStatus::New => "new",
            ApplicationStatus::Shortlisted => "shortlisted",
            ApplicationStatus::Drafted => "drafted",
            ApplicationStatus::Applied => "applied",
            ApplicationStatus::Replied => "replied",
            ApplicationStatus::Interview => "interview",
            ApplicationStatus::Rejected => "rejected",
            ApplicationStatus::Offer => "offer",
            ApplicationStatus::Skipped => "skipped",
        }
    }

    /// Statuses considered "trackable" for Gmail thread matching (§SPEC_API
    /// §5.7) — kept next to the enum so no other module re-invents the list.
    pub const fn is_trackable(self) -> bool {
        matches!(
            self,
            ApplicationStatus::Applied
                | ApplicationStatus::Replied
                | ApplicationStatus::Interview
                | ApplicationStatus::Rejected
                | ApplicationStatus::Offer
        )
    }
}

impl Default for ApplicationStatus {
    /// The ORM's client-side default for `applications.status`.
    fn default() -> Self {
        ApplicationStatus::New
    }
}

impl fmt::Display for ApplicationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApplicationStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "new" => Ok(ApplicationStatus::New),
            "shortlisted" => Ok(ApplicationStatus::Shortlisted),
            "drafted" => Ok(ApplicationStatus::Drafted),
            "applied" => Ok(ApplicationStatus::Applied),
            "replied" => Ok(ApplicationStatus::Replied),
            "interview" => Ok(ApplicationStatus::Interview),
            "rejected" => Ok(ApplicationStatus::Rejected),
            "offer" => Ok(ApplicationStatus::Offer),
            "skipped" => Ok(ApplicationStatus::Skipped),
            other => Err(format!("invalid application status: {other}")),
        }
    }
}

// ---------------------------------------------------------------------------
// §5.1 typed JSONB payloads
// ---------------------------------------------------------------------------

/// Current stored job-signal shape; older blobs are recomputed by the dashboard.
pub const SIGNALS_VERSION: i32 = 2;

fn default_signals_version() -> i32 {
    1
}

/// `jobs.signals` — user-independent text facts extracted from a description.
///
/// Exact stored shape includes extracted seniority and minimum experience requirements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signals {
    #[serde(default = "default_signals_version")]
    pub v: i32,
    /// Up to 30 clause strings, each <= 400 chars.
    #[serde(default)]
    pub country: Vec<String>,
    /// Up to 30 location/timezone clauses.
    #[serde(default)]
    pub tz: Vec<TimezoneSignal>,
    /// Up to 30 region strings, each <= 400 chars.
    #[serde(default)]
    pub auth: Vec<String>,
    /// Normalized (casefolded) skill vocabulary terms; deduped and sorted.
    #[serde(default)]
    pub terms: Vec<String>,
    /// Explicit seniority phrases found in the title or description.
    #[serde(default)]
    pub seniority: Vec<String>,
    /// Lowest stated years-of-experience threshold, when one is found.
    #[serde(default)]
    pub experience_years_required: Option<i32>,
}

impl Default for Signals {
    fn default() -> Self {
        Self {
            v: SIGNALS_VERSION,
            country: Vec::new(),
            tz: Vec::new(),
            auth: Vec::new(),
            terms: Vec::new(),
            seniority: Vec::new(),
            experience_years_required: None,
        }
    }
}

impl Signals {
    /// Whether the stored blob is at the current signals version.
    pub fn is_current(&self) -> bool {
        self.v == SIGNALS_VERSION
    }
}

/// One `tz` entry: `{"c": "<clause>", "z": ["<lowercase zone token>"]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimezoneSignal {
    #[serde(default)]
    pub c: String,
    #[serde(default)]
    pub z: Vec<String>,
}

/// `profile.preferences`.
///
/// Only `full_name` / `headline` / `summary` / `projects` are updated
/// conditionally by the API; the other keys are replaced wholesale on
/// `PUT /profile`.  Keep every key so a roundtrip does not drop data.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub timezones: Vec<String>,
    #[serde(default)]
    pub work_authorizations: Vec<String>,
    #[serde(default)]
    pub allowed_seniority: Vec<String>,
    /// <= 60 chars each, case-insensitively deduped.
    #[serde(default)]
    pub custom_title_keywords: Vec<String>,
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub headline: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub projects: Vec<ProfileProject>,
}

/// One item of `profile.preferences.projects`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileProject {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// `documents.answers`.
///
/// Readers use `.items` (Python: `stored.get("items") or {}`), so a missing or
/// legacy payload decodes to an empty map instead of failing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentAnswers {
    #[serde(default)]
    pub items: HashMap<String, String>,
    #[serde(default)]
    pub generated_by: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// `events.details` — `asdict(DiscoveryReport())`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventDetails {
    #[serde(default)]
    pub urls_seen: i64,
    #[serde(default)]
    pub already_known: i64,
    #[serde(default)]
    pub validated: i64,
    #[serde(default)]
    pub added: i64,
    #[serde(default)]
    pub rejected: i64,
    #[serde(default)]
    pub deferred: i64,
    /// Map of source name -> count.
    #[serde(default)]
    pub sources: HashMap<String, i64>,
    #[serde(default)]
    pub added_companies: Vec<String>,
    #[serde(default)]
    pub errors: Vec<String>,
}

// --- notification_outbox payloads (§5.1, keyed by event_type) --------------

pub const OUTBOX_EVENT_APPLICATION_STATUS: &str = "application_status";
pub const OUTBOX_EVENT_APPLICATION_REPLY: &str = "application_reply";
pub const OUTBOX_EVENT_NEW_MATCHING_JOB: &str = "new_matching_job";

/// Payload for `event_type = "application_status"`.
///
/// `old_status` is the enum value string or the literal `"not tracked"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationStatusPayload {
    pub title: String,
    pub company: String,
    pub url: String,
    pub old_status: String,
    pub new_status: String,
}

/// Payload for `event_type = "application_reply"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationReplyPayload {
    pub title: String,
    pub company: String,
    pub url: String,
}

/// Payload for `event_type = "new_matching_job"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMatchingJobPayload {
    pub title: String,
    pub company: String,
    pub url: String,
}

/// `jobs.raw_payload` is the untouched source payload; the only key the
/// service layer reads back is `apply_url` (board scrapers), so it stays an
/// untyped `Value`.
pub type RawPayload = Value;

// ---------------------------------------------------------------------------
// §1 row structs (one per application table)
// ---------------------------------------------------------------------------

/// `users` (§1.2).  Email is stored exactly as supplied by the API layer;
/// normalization (trim + lowercase) happens before the lookup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct User {
    pub id: i32,
    pub email: String,
    pub password_hash: String,
    pub is_admin: bool,
    pub is_active: bool,
    pub onboarding_completed: bool,
    pub token_version: i32,
    pub failed_login_attempts: i32,
    pub locked_until: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub password_changed_at: Option<DateTime<Utc>>,
}

/// `companies` (§1.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Company {
    pub id: i32,
    pub name: String,
    pub website: Option<String>,
    pub ats_type: String,
    pub ats_slug: String,
    pub created_at: DateTime<Utc>,
}

/// `jobs` (§1.4).  `tags`, `is_active` and `raw_payload` have no DB default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Job {
    pub id: i32,
    pub source: String,
    pub external_id: String,
    pub url: String,
    pub title: String,
    pub company_id: Option<i32>,
    pub description: Option<String>,
    pub location_text: Option<String>,
    pub remote_scope: Option<String>,
    pub employment_type: Option<String>,
    pub seniority: Option<String>,
    pub salary_text: Option<String>,
    pub tags: Vec<String>,
    pub posted_at: Option<DateTime<Utc>>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub is_active: bool,
    /// Legacy columns from 0001; never written by the current app.
    pub score: Option<i32>,
    pub score_reason: Option<String>,
    pub raw_payload: RawPayload,
    /// Nullable JSONB added in 0007; `None` means "signals not computed yet".
    #[sqlx(json(nullable))]
    pub signals: Option<Signals>,
}

/// `applications` (§1.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Application {
    pub id: i32,
    pub user_id: i32,
    pub job_id: i32,
    pub status: ApplicationStatus,
    pub applied_at: Option<DateTime<Utc>>,
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// `documents` (§1.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Document {
    pub id: i32,
    pub application_id: i32,
    pub cover_letter: Option<String>,
    #[sqlx(json)]
    pub answers: DocumentAnswers,
}

/// `emails` (§1.7).
///
/// The DB column is the reserved word `"from"` (Python attribute
/// `from_address`); both `sqlx` and `serde` expose it as `from_address` while
/// the wire/SQL name stays `from`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Email {
    pub id: i32,
    pub gmail_message_id: String,
    pub user_id: Option<i32>,
    pub gmail_thread_id: Option<String>,
    pub application_id: Option<i32>,
    #[sqlx(rename = "from")]
    #[serde(rename = "from")]
    pub from_address: String,
    pub subject: Option<String>,
    pub received_at: DateTime<Utc>,
    pub classification: Option<String>,
    pub snippet: Option<String>,
}

/// `events` (§1.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Event {
    pub id: i32,
    pub entity_type: String,
    pub entity_id: Option<i32>,
    pub action: String,
    #[sqlx(json)]
    pub details: EventDetails,
    pub occurred_at: DateTime<Utc>,
}

/// `profile` (§1.9).  Singular table name, 1:1 with `users`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Profile {
    pub id: i32,
    pub user_id: i32,
    pub skills: Vec<String>,
    pub target_roles: Vec<String>,
    pub seniority: Option<String>,
    #[sqlx(json)]
    pub preferences: Preferences,
}

/// `refresh_tokens` (§1.10).  `token_hash` is sha256 hex of the raw token;
/// `family_id` is a client-generated UUID v4 string.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct RefreshToken {
    pub id: i32,
    pub user_id: i32,
    pub token_hash: String,
    pub family_id: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// `cv_documents` (§1.11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct CvDocument {
    pub id: i32,
    pub user_id: i32,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: i32,
    pub data: Vec<u8>,
    pub extracted_text: String,
    pub uploaded_at: DateTime<Utc>,
}

/// `api_usage` (§1.12).  `day` is a UTC `DATE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ApiUsage {
    pub id: i32,
    pub provider: String,
    pub day: NaiveDate,
    pub count: i32,
}

/// `discovery_candidates` (§1.13).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct DiscoveryCandidate {
    pub id: i32,
    pub ats_type: String,
    pub ats_slug: String,
    pub source: String,
    pub status: String,
    pub reason: Option<String>,
    pub company_id: Option<i32>,
    pub found_at: DateTime<Utc>,
}

/// `gmail_connections` (§1.14).  Token columns are Fernet ciphertext (TEXT).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct GmailConnection {
    pub id: i32,
    pub user_id: i32,
    pub gmail_address: String,
    pub access_token_encrypted: String,
    pub refresh_token_encrypted: String,
    pub access_token_expires_at: DateTime<Utc>,
    pub oauth_state_hash: Option<String>,
    pub oauth_state_expires_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

/// `tracked_gmail_threads` (§1.15).  `last_seen_internal_date` is Gmail
/// `internalDate` in **epoch milliseconds** (BIGINT), not seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct TrackedGmailThread {
    pub id: i32,
    pub user_id: i32,
    pub application_id: i32,
    pub thread_id: String,
    pub last_seen_internal_date: i64,
    pub created_at: DateTime<Utc>,
}

/// `notification_outbox` (§1.16).
///
/// `payload` stays a `Value` because its shape is selected by `event_type`;
/// the typed structs above are the valid shapes and the helper methods decode
/// them without losing unknown keys on the way in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct NotificationOutbox {
    pub id: i32,
    pub user_id: i32,
    pub event_type: String,
    pub payload: Value,
    pub attempt_count: i32,
    pub next_attempt_at: DateTime<Utc>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
}

impl NotificationOutbox {
    /// Decode the payload as the `application_status` shape.
    pub fn application_status_payload(
        &self,
    ) -> Result<ApplicationStatusPayload, serde_json::Error> {
        serde_json::from_value(self.payload.clone())
    }

    /// Decode the payload as the `application_reply` shape.
    pub fn application_reply_payload(&self) -> Result<ApplicationReplyPayload, serde_json::Error> {
        serde_json::from_value(self.payload.clone())
    }

    /// Decode the payload as the `new_matching_job` shape.
    pub fn new_matching_job_payload(&self) -> Result<NewMatchingJobPayload, serde_json::Error> {
        serde_json::from_value(self.payload.clone())
    }
}

// ---------------------------------------------------------------------------
// Unit tests (no database required)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn application_status_uses_lowercase_values_in_declaration_order() {
        let expected = [
            "new",
            "shortlisted",
            "drafted",
            "applied",
            "replied",
            "interview",
            "rejected",
            "offer",
            "skipped",
        ];
        for (status, value) in ApplicationStatus::ALL.iter().zip(expected) {
            assert_eq!(status.as_str(), value);
            assert_eq!(status.to_string(), value);
            assert_eq!(
                status.as_str().parse::<ApplicationStatus>().unwrap(),
                *status
            );
            assert_eq!(serde_json::to_value(status).unwrap(), json!(value));
        }
    }

    #[test]
    fn signals_shape_matches_the_stored_jsonb_contract() {
        let signals = Signals {
            v: 2,
            country: vec!["Germany".into()],
            tz: vec![TimezoneSignal {
                c: "Europe/Berlin".into(),
                z: vec!["gmt+1".into(), "utc".into()],
            }],
            auth: vec!["EU".into()],
            terms: vec!["c++".into(), "python".into()],
            seniority: vec!["senior".into()],
            experience_years_required: Some(5),
        };

        let value = serde_json::to_value(&signals).unwrap();
        assert_eq!(
            value,
            json!({
                "v": 2,
                "country": ["Germany"],
                "tz": [{"c": "Europe/Berlin", "z": ["gmt+1", "utc"]}],
                "auth": ["EU"],
                "terms": ["c++", "python"],
                "seniority": ["senior"],
                "experience_years_required": 5
            })
        );

        // Empty vectors stay present; optional experience stays null.
        assert_eq!(
            serde_json::to_value(Signals::default()).unwrap(),
            json!({
                "v": 2,
                "country": [],
                "tz": [],
                "auth": [],
                "terms": [],
                "seniority": [],
                "experience_years_required": null
            })
        );

        // Legacy blobs decode but remain stale so callers recompute them.
        let legacy: Signals = serde_json::from_value(json!({"terms": ["rust"]})).unwrap();
        assert_eq!(legacy.v, 1);
        assert!(!legacy.is_current());
        assert!(legacy.country.is_empty());
        assert_eq!(legacy.terms, vec!["rust"]);
    }

    #[test]
    fn preferences_roundtrip_keeps_every_documented_key() {
        let prefs = Preferences {
            country: Some("DE".into()),
            timezones: vec!["Europe/Berlin".into()],
            work_authorizations: vec!["EU".into()],
            allowed_seniority: vec!["senior".into()],
            custom_title_keywords: vec!["backend".into()],
            full_name: Some("Ada Lovelace".into()),
            headline: None,
            summary: Some("Engineer".into()),
            projects: vec![ProfileProject {
                name: Some("openHunt".into()),
                description: None,
                url: Some("https://example.com".into()),
            }],
        };

        let value = serde_json::to_value(&prefs).unwrap();
        let decoded: Preferences = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, prefs);

        // Unknown legacy keys are ignored rather than failing the read.
        let tolerant: Preferences =
            serde_json::from_value(json!({"country": "DE", "unknown": 1})).unwrap();
        assert_eq!(tolerant.country.as_deref(), Some("DE"));
    }

    #[test]
    fn document_answers_tolerates_legacy_payloads() {
        let answers: DocumentAnswers = serde_json::from_value(json!({})).unwrap();
        assert!(answers.items.is_empty());

        let answers: DocumentAnswers = serde_json::from_value(json!({
            "items": {"Why us?": "Because."},
            "generated_by": "groq",
            "warnings": ["truncated"]
        }))
        .unwrap();
        assert_eq!(answers.items.get("Why us?").unwrap(), "Because.");
        assert_eq!(answers.generated_by.as_deref(), Some("groq"));
    }

    #[test]
    fn outbox_payload_shapes_decode() {
        let status = serde_json::from_value::<ApplicationStatusPayload>(json!({
            "title": "Backend Engineer",
            "company": "Acme",
            "url": "https://example.com/jobs/1",
            "old_status": "not tracked",
            "new_status": "applied"
        }))
        .unwrap();
        assert_eq!(status.new_status, "applied");
        assert_eq!(status.old_status, "not tracked");

        let reply = serde_json::from_value::<ApplicationReplyPayload>(json!({
            "title": "Backend Engineer",
            "company": "Acme",
            "url": "https://example.com/jobs/1"
        }))
        .unwrap();
        assert_eq!(reply.company, "Acme");
    }

    #[test]
    fn email_serde_uses_the_reserved_from_key() {
        let email = Email {
            id: 1,
            gmail_message_id: "m1".into(),
            user_id: Some(1),
            gmail_thread_id: Some("t1".into()),
            application_id: None,
            from_address: "recruiter@example.com".into(),
            subject: Some("Hello".into()),
            received_at: Utc::now(),
            classification: Some("application_reply".into()),
            snippet: None,
        };

        let value = serde_json::to_value(&email).unwrap();
        assert_eq!(value["from"], json!("recruiter@example.com"));
        assert!(value.get("from_address").is_none());
    }
}
