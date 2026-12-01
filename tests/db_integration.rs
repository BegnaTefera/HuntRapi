//! Real-PostgreSQL integration test for the data layer.
//!
//! Mirrors `api/tests/conftest.py` (§SPEC_DB §3.5, SPEC_TESTS §1.2):
//! the database is wiped with `DROP SCHEMA public CASCADE; CREATE SCHEMA
//! public`, then the embedded Rust migration is applied from scratch and the
//! resulting head state is asserted (15 application tables + enum + indexes +
//! FK delete matrix + JSONB roundtrips).
//!
//! Gated exactly like the Python suite: without `TEST_DATABASE_URL` the test
//! prints a warning and passes.  Never point this at a database you care about
//! — the test drops the `public` schema.
//!
//! Run with:
//! `$env:TEST_DATABASE_URL="postgresql://postgres:postgres@localhost:54329/openhunt"; cargo test`

use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;

use openhunt_api::db;
use openhunt_api::models::{
    Application, ApplicationStatus, Email, Signals, TimezoneSignal, SIGNALS_VERSION,
};

const TABLES: [&str; 16] = [
    "alembic_version",
    "api_usage",
    "applications",
    "companies",
    "cv_documents",
    "discovery_candidates",
    "documents",
    "emails",
    "events",
    "gmail_connections",
    "jobs",
    "notification_outbox",
    "profile",
    "refresh_tokens",
    "tracked_gmail_threads",
    "users",
];

/// Every named unique constraint + secondary index from SPEC_DB §1.18.
const NAMED_INDEXES: [&str; 22] = [
    // unique constraints
    "companies_name_key",
    "uq_companies_ats_type_slug",
    "jobs_url_key",
    "uq_applications_user_job",
    "documents_application_id_key",
    "uq_emails_user_gmail_message",
    "uq_profile_user_id",
    "refresh_tokens_token_hash_key",
    "cv_documents_user_id_key",
    "uq_api_usage_provider_day",
    "uq_discovery_candidates_ats_slug",
    "gmail_connections_user_id_key",
    "uq_tracked_gmail_user_thread",
    "uq_users_email",
    // CREATE INDEX
    "ix_jobs_company_id",
    "ix_refresh_tokens_user_id",
    "ix_refresh_tokens_family_id",
    "ix_applications_user_id",
    "ix_emails_user_id",
    "ix_tracked_gmail_threads_user_id",
    "ix_tracked_gmail_threads_application_id",
    "ix_notification_outbox_user_id",
];

fn test_database_url() -> Option<String> {
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            eprintln!(
                "warning: TEST_DATABASE_URL is not set; skipping Postgres integration test \
                 (set it to run the schema/JSONB roundtrip checks)"
            );
            None
        }
    }
}

#[tokio::test]
async fn schema_matches_spec_and_jsonb_roundtrips() {
    let Some(url) = test_database_url() else {
        return;
    };
    let url = db::normalize_database_url(&url);

    // --- fresh database, like conftest.py's engine fixture -----------------
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(20))
        .connect(&url)
        .await
        .expect("connect to TEST_DATABASE_URL");
    sqlx::query("DROP SCHEMA IF EXISTS public CASCADE")
        .execute(&admin)
        .await
        .expect("drop schema public");
    sqlx::query("CREATE SCHEMA public")
        .execute(&admin)
        .await
        .expect("create schema public");
    admin.close().await;

    // --- gate: fresh DB must migrate, then be recognised as current --------
    let pool = db::build_pool(&url).expect("build lazily-connected pool");
    db::ensure_schema(&pool).await.expect("ensure_schema on fresh DB");

    assert_eq!(
        db::current_revision(&pool).await.as_deref(),
        Some(db::HEAD_REVISION),
        "alembic_version must hold the exact Alembic head"
    );
    let head_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM alembic_version")
        .fetch_one(&pool)
        .await
        .expect("count alembic_version rows");
    assert_eq!(head_rows, 1, "alembic_version has exactly one row");

    // Second call hits the skip branch; it must be a no-op (no new migration).
    db::ensure_schema(&pool).await.expect("ensure_schema is idempotent");
    let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .expect("count _sqlx_migrations rows");
    assert_eq!(applied, 1, "exactly one embedded migration is applied");

    // --- all 15 application tables + alembic_version exist -----------------
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename",
    )
    .fetch_all(&pool)
    .await
    .expect("list tables");
    for table in TABLES {
        assert!(
            tables.iter().any(|t| t == table),
            "missing table {table}; found {tables:?}"
        );
    }

    // --- enum: exact 9 lowercase values in declaration order ---------------
    let enum_values: Vec<String> = sqlx::query_scalar(
        "SELECT e.enumlabel \
         FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid \
         WHERE t.typname = 'application_status' \
         ORDER BY e.enumsortorder",
    )
    .fetch_all(&pool)
    .await
    .expect("read application_status enum labels");
    assert_eq!(
        enum_values,
        [
            "new",
            "shortlisted",
            "drafted",
            "applied",
            "replied",
            "interview",
            "rejected",
            "offer",
            "skipped",
        ]
    );

    // --- every named unique constraint / index exists ----------------------
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT indexname FROM pg_indexes WHERE schemaname = 'public' ORDER BY indexname",
    )
    .fetch_all(&pool)
    .await
    .expect("list indexes");
    for index in NAMED_INDEXES {
        assert!(
            indexes.iter().any(|i| i == index),
            "missing index/constraint {index}; found {indexes:?}"
        );
    }

    // --- FK ON DELETE matrix (§4): c = CASCADE, n = SET NULL, a = NO ACTION
    let fks: Vec<(String, String)> = sqlx::query_as(
        "SELECT conname, confdeltype::text \
         FROM pg_constraint WHERE contype = 'f' ORDER BY conname",
    )
    .fetch_all(&pool)
    .await
    .expect("list foreign keys");
    for (name, action) in [
        ("applications_job_id_fkey", "a"),
        ("cv_documents_user_id_fkey", "c"),
        ("discovery_candidates_company_id_fkey", "n"),
        ("documents_application_id_fkey", "c"),
        ("emails_application_id_fkey", "n"),
        ("fk_applications_user_id", "c"),
        ("fk_emails_user_id", "c"),
        ("fk_profile_user_id", "c"),
        ("gmail_connections_user_id_fkey", "c"),
        ("jobs_company_id_fkey", "a"),
        ("notification_outbox_user_id_fkey", "c"),
        ("refresh_tokens_user_id_fkey", "c"),
        ("tracked_gmail_threads_application_id_fkey", "c"),
        ("tracked_gmail_threads_user_id_fkey", "c"),
    ] {
        let actual = fks
            .iter()
            .find(|(fk_name, _)| fk_name == name)
            .unwrap_or_else(|| panic!("missing foreign key {name}; found {fks:?}"));
        assert_eq!(actual.1, action, "wrong ON DELETE action for {name}");
    }

    // --- reserved-word column + JSONB nullability --------------------------
    let from_column: Option<(String, String)> = sqlx::query_as(
        "SELECT data_type, is_nullable FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'emails' AND column_name = 'from'",
    )
    .fetch_optional(&pool)
    .await
    .expect("inspect emails.\"from\"");
    let (data_type, nullable) = from_column.expect("emails.\"from\" column must exist");
    assert_eq!(data_type, "character varying");
    assert_eq!(nullable, "NO");

    let signals_column: Option<(String, String)> = sqlx::query_as(
        "SELECT data_type, is_nullable FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'jobs' AND column_name = 'signals'",
    )
    .fetch_optional(&pool)
    .await
    .expect("inspect jobs.signals");
    let (data_type, nullable) = signals_column.expect("jobs.signals column must exist");
    assert_eq!(data_type, "jsonb");
    assert_eq!(nullable, "YES");

    // --- JSONB roundtrip through the typed model ---------------------------
    let user_id: i32 = sqlx::query_scalar(
        "INSERT INTO users (email, password_hash) VALUES ($1, $2) RETURNING id",
    )
    .bind("roundtrip@example.com")
    .bind("argon2-placeholder")
    .fetch_one(&pool)
    .await
    .expect("insert user");

    let company_id: i32 = sqlx::query_scalar(
        "INSERT INTO companies (name, ats_type, ats_slug) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind("Acme")
    .bind("greenhouse")
    .bind("acme")
    .fetch_one(&pool)
    .await
    .expect("insert company");

    let signals = Signals {
        v: SIGNALS_VERSION,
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

    let job_id: i32 = sqlx::query_scalar(
        "INSERT INTO jobs \
             (source, external_id, url, title, company_id, tags, is_active, raw_payload, signals) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
    )
    .bind("greenhouse")
    .bind("ext-1")
    .bind("https://example.com/jobs/1")
    .bind("Backend Engineer")
    .bind(company_id)
    // jobs.tags is NOT NULL with no server default: always write it.
    .bind(vec!["rust".to_string(), "postgres".to_string()])
    .bind(true)
    .bind(json!({"apply_url": "https://boards.greenhouse.io/acme/1"}))
    .bind(serde_json::to_value(&signals).expect("serialize signals"))
    .fetch_one(&pool)
    .await
    .expect("insert job");

    let job = db::get_job_by_id(&pool, job_id)
        .await
        .expect("get_job_by_id")
        .expect("job exists");
    assert_eq!(job.title, "Backend Engineer");
    assert_eq!(job.tags, vec!["rust", "postgres"]);
    assert_eq!(job.signals.as_ref(), Some(&signals));
    assert_eq!(job.raw_payload["apply_url"], json!("https://boards.greenhouse.io/acme/1"));

    // The SQL backfill predicate must see the current signal version.
    let current: bool =
        sqlx::query_scalar("SELECT coalesce(signals->>'v', '') = '2' FROM jobs WHERE id = $1")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .expect("check signals version predicate");
    assert!(current, "signals->>'v' must be '2'");

    // --- native enum roundtrip through the typed model ---------------------
    let application_id: i32 = sqlx::query_scalar(
        "INSERT INTO applications (user_id, job_id, status) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(user_id)
    .bind(job_id)
    .bind(ApplicationStatus::Shortlisted)
    .fetch_one(&pool)
    .await
    .expect("insert application");

    let application: Application = sqlx::query_as("SELECT * FROM applications WHERE id = $1")
        .bind(application_id)
        .fetch_one(&pool)
        .await
        .expect("read application");
    assert_eq!(application.status, ApplicationStatus::Shortlisted);
    assert_eq!(application.status.as_str(), "shortlisted");

    // --- reserved word "from" decodes into from_address --------------------
    let email_id: i32 = sqlx::query_scalar(
        "INSERT INTO emails (gmail_message_id, user_id, application_id, \"from\", received_at) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind("gmail-msg-1")
    .bind(user_id)
    .bind(application_id)
    .bind("recruiter@example.com")
    .bind(Utc::now())
    .fetch_one(&pool)
    .await
    .expect("insert email");

    let email: Email = sqlx::query_as("SELECT * FROM emails WHERE id = $1")
        .bind(email_id)
        .fetch_one(&pool)
        .await
        .expect("read email");
    assert_eq!(email.from_address, "recruiter@example.com");

    // --- refresh token insert / get / revoke family -----------------------
    let token_hash = "a".repeat(64);
    let family_id = "00000000-0000-4000-8000-000000000001";
    let expires_at = Utc::now() + ChronoDuration::days(30);

    let token = db::insert_refresh_token(&pool, user_id, &token_hash, family_id, expires_at)
        .await
        .expect("insert refresh token");
    assert_eq!(token.user_id, user_id);
    assert!(token.revoked_at.is_none());

    let fetched = db::get_refresh_token_by_hash(&pool, &token_hash)
        .await
        .expect("get refresh token")
        .expect("refresh token exists");
    assert_eq!(fetched.id, token.id);
    assert_eq!(fetched.family_id, family_id);

    assert!(
        db::revoke_refresh_token(&pool, token.id)
            .await
            .expect("revoke refresh token"),
        "live token must be revoked"
    );
    assert!(
        !db::revoke_refresh_token(&pool, token.id)
            .await
            .expect("re-revoke is a no-op"),
        "already-revoked token must not update again"
    );

    let second = db::insert_refresh_token(
        &pool,
        user_id,
        &"b".repeat(64),
        family_id,
        expires_at,
    )
    .await
    .expect("insert second family token");
    assert_eq!(
        db::revoke_refresh_family(&pool, family_id)
            .await
            .expect("revoke family"),
        1,
        "only the live token of the family is revoked"
    );
    let second = db::get_refresh_token_by_hash(&pool, &second.token_hash)
        .await
        .expect("get second token")
        .expect("second token exists");
    assert!(second.revoked_at.is_some());

    // --- existing Alembic database upgrade from 0006 ----------------------
    sqlx::query("ALTER TABLE jobs DROP COLUMN signals")
        .execute(&pool)
        .await
        .expect("remove 0007 column");
    sqlx::query("UPDATE alembic_version SET version_num = '0006_gmail_tracking'")
        .execute(&pool)
        .await
        .expect("rewind Alembic revision");
    sqlx::query("DROP TABLE _sqlx_migrations")
        .execute(&pool)
        .await
        .expect("remove SQLx migration bookkeeping");

    db::ensure_schema(&pool)
        .await
        .expect("upgrade existing Alembic database from 0006");
    assert_eq!(
        db::current_revision(&pool).await.as_deref(),
        Some(db::HEAD_REVISION)
    );
    let signals_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'jobs' AND column_name = 'signals' \
         )",
    )
    .fetch_one(&pool)
    .await
    .expect("check migrated jobs.signals");
    assert!(signals_exists);
    let sqlx_migrations_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
            .fetch_one(&pool)
            .await
            .expect("check SQLx migration bookkeeping");
    assert!(
        !sqlx_migrations_exists,
        "legacy upgrade must not run fresh-schema SQLx migration"
    );

    pool.close().await;
}
