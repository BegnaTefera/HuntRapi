-- Consolidated schema at Alembic head 0007_job_signals.
--
-- Parity contract: docs/specs/SPEC_DB.md §1.  This single file reproduces the
-- exact *final* DDL of the Python Alembic chain (0001_initial_schema ..
-- 0007_job_signals) so that an empty database ends up byte-for-byte
-- equivalent to `alembic upgrade head`:
--   * 15 application tables (plus the Alembic bookkeeping table),
--   * the native enum application_status with the 9 lowercase values,
--   * every sequence / server default / named constraint / index,
--   * the exact ON DELETE matrix (§4) and the "from" reserved column (§5.2).
--
-- Notes carried over from the migration history:
--   * No CHECK constraints survive at head (ck_users_single_row /
--     ck_profile_single_row were dropped in 0005).
--   * jobs.tags / jobs.is_active / jobs.raw_payload, profile.skills /
--     target_roles / preferences, documents.answers, events.details and
--     applications.status are NOT NULL without a server default; the ORM
--     (and the Rust layer) always supplies them client-side (§5.4).
--   * jobs.signals is nullable JSONB (added in 0007) and is allowed to be
--     SQL NULL; serialization shape lives in src/models.rs (Signals).
--   * alembic_version is inserted here so the startup gate recognises the
--     database as current on the next boot, exactly like `alembic upgrade
--     head` leaves it.

-- NOTE: no explicit BEGIN/COMMIT here.  sqlx runs each migration inside its
-- own DDL transaction (like Alembic's transaction-per-migration); an explicit
-- COMMIT would escape that transaction and break the bookkeeping INSERT.

-- §1.1 Native enum (0001, checkfirst=True; values are the lowercase
-- ApplicationStatus *values*, not the Python attribute names).
CREATE TYPE application_status AS ENUM (
    'new',
    'shortlisted',
    'drafted',
    'applied',
    'replied',
    'interview',
    'rejected',
    'offer',
    'skipped'
);

-- §1.2 users.  SERIAL gives the exact integer + users_id_seq +
-- DEFAULT nextval('users_id_seq') ownership Alembic produced.
CREATE TABLE users (
    id                    SERIAL PRIMARY KEY,
    email                 VARCHAR(320) NOT NULL,
    password_hash         VARCHAR(255) NOT NULL,
    is_admin              BOOLEAN      NOT NULL DEFAULT false,
    is_active             BOOLEAN      NOT NULL DEFAULT true,
    onboarding_completed  BOOLEAN      NOT NULL DEFAULT false,
    token_version         INTEGER      NOT NULL DEFAULT 0,
    failed_login_attempts INTEGER      NOT NULL DEFAULT 0,
    locked_until          TIMESTAMPTZ,
    created_at            TIMESTAMPTZ  NOT NULL DEFAULT now(),
    password_changed_at   TIMESTAMPTZ,
    -- 0005 created this one by name; keep the name for ON CONFLICT / parity.
    CONSTRAINT uq_users_email UNIQUE (email)
);

-- §1.3 companies.  ats_type/ats_slug were added in 0002 and have no server
-- default (callers must supply them).
CREATE TABLE companies (
    id         SERIAL PRIMARY KEY,
    name       VARCHAR(255) NOT NULL,
    website    VARCHAR(2048),
    ats_type   VARCHAR(32)  NOT NULL,
    ats_slug   VARCHAR(255) NOT NULL,
    created_at TIMESTAMPTZ  NOT NULL DEFAULT now(),
    -- PG auto-named inline UNIQUE from 0001.
    CONSTRAINT companies_name_key UNIQUE (name),
    CONSTRAINT uq_companies_ats_type_slug UNIQUE (ats_type, ats_slug)
);

-- §1.4 jobs.  company_id became nullable in 0003; url is globally unique
-- since 0002 (the collector relies on this for its safety check).
CREATE TABLE jobs (
    id              SERIAL PRIMARY KEY,
    source          VARCHAR(100)  NOT NULL,
    external_id     VARCHAR(255)  NOT NULL,
    url             VARCHAR(2048) NOT NULL,
    title           VARCHAR(255)  NOT NULL,
    company_id      INTEGER,
    description     TEXT,
    location_text   VARCHAR(500),
    remote_scope    VARCHAR(50),
    employment_type VARCHAR(50),
    seniority       VARCHAR(50),
    salary_text     VARCHAR(500),
    -- NOT NULL, no DB default: INSERT must always provide a value ('{}').
    tags            TEXT[]        NOT NULL,
    posted_at       TIMESTAMPTZ,
    first_seen_at   TIMESTAMPTZ   NOT NULL DEFAULT now(),
    last_seen_at    TIMESTAMPTZ   NOT NULL DEFAULT now(),
    is_active       BOOLEAN       NOT NULL,
    score           INTEGER,
    score_reason    TEXT,
    raw_payload     JSONB         NOT NULL,
    signals         JSONB,
    CONSTRAINT jobs_url_key UNIQUE (url),
    CONSTRAINT jobs_company_id_fkey FOREIGN KEY (company_id)
        REFERENCES companies (id)  -- no ON DELETE => NO ACTION
);

CREATE INDEX ix_jobs_company_id ON jobs (company_id);

-- §1.5 applications.  status is the native enum, no DB default; the ORM
-- supplies 'new' client-side.
CREATE TABLE applications (
    id         SERIAL PRIMARY KEY,
    user_id    INTEGER            NOT NULL,
    job_id     INTEGER            NOT NULL,
    status     application_status NOT NULL,
    applied_at TIMESTAMPTZ,
    notes      TEXT,
    created_at TIMESTAMPTZ        NOT NULL DEFAULT now(),
    CONSTRAINT fk_applications_user_id FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE,
    CONSTRAINT applications_job_id_fkey FOREIGN KEY (job_id)
        REFERENCES jobs (id),  -- no ON DELETE => NO ACTION
    CONSTRAINT uq_applications_user_job UNIQUE (user_id, job_id)
);

CREATE INDEX ix_applications_user_id ON applications (user_id);

-- §1.6 documents (per-application draft artifacts; 1:1 with applications).
CREATE TABLE documents (
    id             SERIAL PRIMARY KEY,
    application_id INTEGER NOT NULL,
    cover_letter   TEXT,
    answers        JSONB   NOT NULL,
    CONSTRAINT documents_application_id_key UNIQUE (application_id),
    CONSTRAINT documents_application_id_fkey FOREIGN KEY (application_id)
        REFERENCES applications (id) ON DELETE CASCADE
);

-- §1.7 emails.  "from" is a reserved word: always quote it.  user_id was
-- added nullable in 0006 and the global unique was replaced with the
-- per-user pair (NULLS DISTINCT, as in PG).
CREATE TABLE emails (
    id               SERIAL PRIMARY KEY,
    gmail_message_id VARCHAR(255) NOT NULL,
    user_id          INTEGER,
    gmail_thread_id  VARCHAR(255),
    application_id   INTEGER,
    "from"           VARCHAR(320) NOT NULL,
    subject          VARCHAR(1000),
    received_at      TIMESTAMPTZ  NOT NULL,
    classification   VARCHAR(50),
    snippet          TEXT,
    CONSTRAINT fk_emails_user_id FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE,
    CONSTRAINT emails_application_id_fkey FOREIGN KEY (application_id)
        REFERENCES applications (id) ON DELETE SET NULL,
    CONSTRAINT uq_emails_user_gmail_message UNIQUE (user_id, gmail_message_id)
);

CREATE INDEX ix_emails_user_id ON emails (user_id);

-- §1.8 events (audit log; discovery writes entity_id = NULL).
CREATE TABLE events (
    id          SERIAL PRIMARY KEY,
    entity_type VARCHAR(100) NOT NULL,
    entity_id   INTEGER,
    action      VARCHAR(100) NOT NULL,
    details     JSONB        NOT NULL,
    occurred_at TIMESTAMPTZ  NOT NULL DEFAULT now()
);

-- §1.9 profile (singular table name; one row per user).
CREATE TABLE profile (
    id           SERIAL PRIMARY KEY,
    user_id      INTEGER      NOT NULL,
    skills       TEXT[]       NOT NULL,
    target_roles TEXT[]       NOT NULL,
    seniority    VARCHAR(50),
    preferences  JSONB        NOT NULL,
    CONSTRAINT uq_profile_user_id UNIQUE (user_id),
    CONSTRAINT fk_profile_user_id FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);

-- §1.10 refresh_tokens (rotating families; token_hash = sha256 hex).
CREATE TABLE refresh_tokens (
    id         SERIAL PRIMARY KEY,
    user_id    INTEGER      NOT NULL,
    token_hash VARCHAR(64)  NOT NULL,
    family_id  VARCHAR(36)  NOT NULL,
    created_at TIMESTAMPTZ  NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ  NOT NULL,
    revoked_at TIMESTAMPTZ,
    CONSTRAINT refresh_tokens_token_hash_key UNIQUE (token_hash),
    CONSTRAINT refresh_tokens_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);

CREATE INDEX ix_refresh_tokens_user_id ON refresh_tokens (user_id);
CREATE INDEX ix_refresh_tokens_family_id ON refresh_tokens (family_id);

-- §1.11 cv_documents (one CV per user; bytes in Postgres).
CREATE TABLE cv_documents (
    id             SERIAL PRIMARY KEY,
    user_id        INTEGER      NOT NULL,
    filename       VARCHAR(255) NOT NULL,
    content_type   VARCHAR(100) NOT NULL,
    size_bytes     INTEGER      NOT NULL,
    data           BYTEA        NOT NULL,
    extracted_text TEXT         NOT NULL DEFAULT '',
    uploaded_at    TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT cv_documents_user_id_key UNIQUE (user_id),
    CONSTRAINT cv_documents_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);

-- §1.12 api_usage (UTC day; upsert target is uq_api_usage_provider_day).
CREATE TABLE api_usage (
    id       SERIAL PRIMARY KEY,
    provider VARCHAR(50) NOT NULL,
    day      DATE        NOT NULL,
    count    INTEGER     NOT NULL DEFAULT 0,
    CONSTRAINT uq_api_usage_provider_day UNIQUE (provider, day)
);

-- §1.13 discovery_candidates (revisit updates the row in place).
CREATE TABLE discovery_candidates (
    id         SERIAL PRIMARY KEY,
    ats_type   VARCHAR(32)  NOT NULL,
    ats_slug   VARCHAR(255) NOT NULL,
    source     VARCHAR(50)  NOT NULL,
    status     VARCHAR(20)  NOT NULL,
    reason     TEXT,
    company_id INTEGER,
    found_at   TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT uq_discovery_candidates_ats_slug UNIQUE (ats_type, ats_slug),
    CONSTRAINT discovery_candidates_company_id_fkey FOREIGN KEY (company_id)
        REFERENCES companies (id) ON DELETE SET NULL
);

-- §1.14 gmail_connections (1:1 with users; Fernet ciphertexts are TEXT).
-- updated_at has a DB default but no trigger: writers must bump it.
CREATE TABLE gmail_connections (
    id                      SERIAL PRIMARY KEY,
    user_id                 INTEGER      NOT NULL,
    gmail_address           VARCHAR(320) NOT NULL,
    access_token_encrypted  TEXT         NOT NULL,
    refresh_token_encrypted TEXT         NOT NULL,
    access_token_expires_at TIMESTAMPTZ  NOT NULL,
    oauth_state_hash        VARCHAR(64),
    oauth_state_expires_at  TIMESTAMPTZ,
    updated_at              TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT gmail_connections_user_id_key UNIQUE (user_id),
    CONSTRAINT gmail_connections_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);

-- §1.15 tracked_gmail_threads (internalDate is epoch **milliseconds**).
CREATE TABLE tracked_gmail_threads (
    id                      SERIAL PRIMARY KEY,
    user_id                 INTEGER      NOT NULL,
    application_id          INTEGER      NOT NULL,
    thread_id               VARCHAR(255) NOT NULL,
    last_seen_internal_date BIGINT       NOT NULL,
    created_at              TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT uq_tracked_gmail_user_thread UNIQUE (user_id, thread_id),
    CONSTRAINT tracked_gmail_threads_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE,
    CONSTRAINT tracked_gmail_threads_application_id_fkey FOREIGN KEY (application_id)
        REFERENCES applications (id) ON DELETE CASCADE
);

CREATE INDEX ix_tracked_gmail_threads_user_id ON tracked_gmail_threads (user_id);
CREATE INDEX ix_tracked_gmail_threads_application_id ON tracked_gmail_threads (application_id);

-- §1.16 notification_outbox (drained with FOR UPDATE SKIP LOCKED).
CREATE TABLE notification_outbox (
    id              SERIAL PRIMARY KEY,
    user_id         INTEGER     NOT NULL,
    event_type      VARCHAR(50) NOT NULL,
    payload         JSONB       NOT NULL,
    attempt_count   INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_error      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at    TIMESTAMPTZ,
    CONSTRAINT notification_outbox_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);

CREATE INDEX ix_notification_outbox_user_id ON notification_outbox (user_id);

-- §1.17 Alembic bookkeeping.  The startup gate (§3.4) compares this row
-- against HEAD_REVISION before deciding to run the embedded migrations.
CREATE TABLE alembic_version (
    version_num VARCHAR(32) NOT NULL,
    CONSTRAINT alembic_version_pkc PRIMARY KEY (version_num)
);

INSERT INTO alembic_version (version_num) VALUES ('0007_job_signals');

-- (end of migration; sqlx commits the surrounding DDL transaction)
