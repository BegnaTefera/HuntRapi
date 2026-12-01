# openHunt Data-Layer Specification (ground truth for the Rust/sqlx rewrite)

Source of truth: `api/app/models/*.py`, `api/alembic/versions/0001..0007`, `api/app/db/*`,
`api/alembic/env.py`, `api/alembic.ini`, `api/app/startup.py`, `api/app/core/config.py`,
plus DB-touching services (`usage`, `signals`, `notifications`, `gmail`, `accounts`, `discovery`,
collectors) and `api/tests/conftest.py`. Everything below is read from those files; where the ORM
model and a migration disagree, the **migration (final state)** wins and the mismatch is flagged.

Latest migration head: **`0007_job_signals`** (chain `0001_initial_schema` → … → `0007_job_signals`,
single linear chain, no branches, no `branch_labels`).

---

## 1. FINAL CONSOLIDATED DDL (state at head `0007_job_signals`)

15 application tables + 1 Alembic bookkeeping table + 1 native enum type.
All PKs are `integer` (SERIAL, i.e. `integer` + owned sequence `<table>_id_seq` with
`DEFAULT nextval(...)`). `created_at`-style defaults are `now()` (timestamptz).
No CHECK constraints survive at head (both single-row checks were dropped in 0005).
No triggers, no views, no extensions.

### 1.1 Enum type

```sql
CREATE TYPE application_status AS ENUM (
    'new', 'shortlisted', 'drafted', 'applied',
    'replied', 'interview', 'rejected', 'offer', 'skipped'
);
```

Created by migration 0001 (`checkfirst=True`), dropped by its downgrade. The SQLAlchemy model uses
`SAEnum(ApplicationStatus, name="application_status", values_callable=...)` → **native PG enum**,
and stores the lowercase **value** strings (not the Python attribute names). No `ALTER TYPE` exists
in any migration.

### 1.2 `users`

```sql
CREATE TABLE users (
    id                    INTEGER SERIAL PRIMARY KEY,          -- sequence: users_id_seq
    email                 VARCHAR(320)  NOT NULL,
    password_hash         VARCHAR(255)  NOT NULL,
    is_admin              BOOLEAN       NOT NULL DEFAULT false,
    is_active             BOOLEAN       NOT NULL DEFAULT true,
    onboarding_completed  BOOLEAN       NOT NULL DEFAULT false,
    token_version         INTEGER       NOT NULL DEFAULT 0,
    failed_login_attempts INTEGER       NOT NULL DEFAULT 0,
    locked_until          TIMESTAMPTZ,                          -- nullable
    created_at            TIMESTAMPTZ   NOT NULL DEFAULT now(),
    password_changed_at   TIMESTAMPTZ,                          -- nullable
    CONSTRAINT uq_users_email UNIQUE (email)
);
```

- Unique constraint `uq_users_email` was created by name in 0005 (`op.create_unique_constraint`) —
  keep that exact name for schema parity.
- History: 0001 created a single-user table (`username VARCHAR(64) NOT NULL UNIQUE` auto-named
  `users_username_key`, `CHECK (id = 1)` named `ck_users_single_row`); 0005 dropped the check,
  added the columns above with server defaults (backfilled `email = lower(username)` or
  `lower(username) || '@legacy.invalid'`, `is_admin=true`, `onboarding_completed=true`), then
  dropped `username`. The boolean/integer server defaults added by `op.add_column` were **never
  removed** — they are real DB defaults.
- 0005 also ran `SELECT setval(pg_get_serial_sequence('users','id'), GREATEST(COALESCE(MAX(id),1),1))`.

### 1.3 `companies`

```sql
CREATE TABLE companies (
    id         INTEGER SERIAL PRIMARY KEY,                    -- companies_id_seq
    name       VARCHAR(255)  NOT NULL,
    website    VARCHAR(2048),                                 -- nullable
    ats_type   VARCHAR(32)   NOT NULL,                        -- added in 0002
    ats_slug   VARCHAR(255)  NOT NULL,                        -- added in 0002
    created_at TIMESTAMPTZ   NOT NULL DEFAULT now(),
    CONSTRAINT companies_name_key UNIQUE (name),              -- inline UNIQUE auto-named
    CONSTRAINT uq_companies_ats_type_slug UNIQUE (ats_type, ats_slug)
);
```

- `ats_type`/`ats_slug` were added nullable in 0002, backfilled
  (`ats_type='unsupported'`, `ats_slug='legacy-' || id::text` for NULLs), then set NOT NULL.
  They have **no server default**.
- Model/DB mismatch: the model declares `created_at` without `DateTime(timezone=True)` (plain
  `DateTime()`); the DB column is `TIMESTAMPTZ` per migration. Use TIMESTAMPTZ.
- `ats_type` values in practice: `greenhouse`, `lever`, `ashby` (supported collectors), plus
  legacy `unsupported` and whatever admins insert (free-form VARCHAR(32), no CHECK).

### 1.4 `jobs`

```sql
CREATE TABLE jobs (
    id              INTEGER SERIAL PRIMARY KEY,               -- jobs_id_seq
    source          VARCHAR(100)  NOT NULL,
    external_id     VARCHAR(255)  NOT NULL,
    url             VARCHAR(2048) NOT NULL,
    title           VARCHAR(255)  NOT NULL,
    company_id      INTEGER,                                  -- nullable since 0003
    description     TEXT,                                     -- nullable
    location_text   VARCHAR(500),                             -- nullable
    remote_scope    VARCHAR(50),                              -- nullable
    employment_type VARCHAR(50),                              -- nullable
    seniority       VARCHAR(50),                              -- nullable
    salary_text     VARCHAR(500),                             -- nullable
    tags            TEXT[]        NOT NULL,                   -- 1-D TEXT array, NO DB default
    posted_at       TIMESTAMPTZ,                              -- nullable
    first_seen_at   TIMESTAMPTZ   NOT NULL DEFAULT now(),
    last_seen_at    TIMESTAMPTZ   NOT NULL DEFAULT now(),
    is_active       BOOLEAN       NOT NULL,                   -- NO DB default (ORM supplies True)
    score           INTEGER,                                  -- nullable (LEGACY, never written)
    score_reason    TEXT,                                     -- nullable (LEGACY, never written)
    raw_payload     JSONB         NOT NULL,                   -- NO DB default (ORM supplies {})
    signals         JSONB,                                    -- nullable (added 0007)
    CONSTRAINT jobs_url_key UNIQUE (url),                     -- inline UNIQUE auto-named
    CONSTRAINT jobs_company_id_fkey FOREIGN KEY (company_id)
        REFERENCES companies (id)                             -- NO ON DELETE => NO ACTION
);
CREATE INDEX ix_jobs_company_id ON jobs (company_id);
```

- History: 0001 created `jobs` with `company_id NOT NULL` and
  `UNIQUE (source, external_id)` named `uq_jobs_source_external_id`; 0002 dropped that unique
  constraint (jobs are deduped by `url` since then) and added `raw_payload JSONB NOT NULL`
  (added with temp server_default `'{}'::jsonb`, then removed by `alter_column server_default=None`);
  0003 made `company_id` nullable; 0007 added `signals JSONB` (nullable, no default).
- `tags` is NOT NULL **without** a server default: every INSERT must supply a value (ORM default is
  `[]` client-side). The Rust layer must always write `tags` (use `'{}'::text[]` for empty).
- `source` values seen in code: `greenhouse`, `lever`, `ashby`, `dynamitejobs`, `remotiko`,
  `trulyremotework`.
- `score` / `score_reason` exist only because of 0001; the app now computes the score at request
  time from `signals` + the user profile and never persists it. Keep the columns for data parity.

### 1.5 `applications`

```sql
CREATE TABLE applications (
    id         INTEGER SERIAL PRIMARY KEY,                    -- applications_id_seq
    user_id    INTEGER       NOT NULL,                        -- added 0005
    job_id     INTEGER       NOT NULL,
    status     application_status NOT NULL,                  -- native PG enum, NO DB default
    applied_at TIMESTAMPTZ,                                   -- nullable
    notes      TEXT,                                          -- nullable
    created_at TIMESTAMPTZ   NOT NULL DEFAULT now(),
    CONSTRAINT fk_applications_user_id FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE,
    CONSTRAINT applications_job_id_fkey FOREIGN KEY (job_id)
        REFERENCES jobs (id)                                  -- NO ON DELETE => NO ACTION
);
CREATE UNIQUE INDEX-free constraint: CONSTRAINT uq_applications_user_job UNIQUE (user_id, job_id);
CREATE INDEX ix_applications_user_id ON applications (user_id);
```

- 0001 had `job_id` UNIQUE (auto-named `applications_job_id_key`); 0005 dropped that and created
  `uq_applications_user_job` + `ix_applications_user_id`.
- `status` has no DB default; ORM supplies `new` client-side. Always INSERT an explicit status.

### 1.6 `documents` (per-application draft artifacts; NOT the CV)

```sql
CREATE TABLE documents (
    id             INTEGER SERIAL PRIMARY KEY,                -- documents_id_seq
    application_id INTEGER       NOT NULL,
    cover_letter   TEXT,                                       -- nullable
    answers        JSONB         NOT NULL,                    -- NO DB default (ORM supplies {})
    CONSTRAINT documents_application_id_key UNIQUE (application_id),  -- inline UNIQUE auto-named
    CONSTRAINT documents_application_id_fkey FOREIGN KEY (application_id)
        REFERENCES applications (id) ON DELETE CASCADE
);
```

### 1.7 `emails` (Gmail message index)

```sql
CREATE TABLE emails (
    id               INTEGER SERIAL PRIMARY KEY,              -- emails_id_seq
    gmail_message_id VARCHAR(255) NOT NULL,
    user_id          INTEGER,                                 -- nullable, added 0006
    gmail_thread_id  VARCHAR(255),                            -- nullable, added 0006
    application_id   INTEGER,                                 -- nullable
    "from"           VARCHAR(320) NOT NULL,                   -- mapped from Python attr `from_address`
    subject          VARCHAR(1000),                           -- nullable
    received_at      TIMESTAMPTZ  NOT NULL,                   -- no default
    classification   VARCHAR(50),                             -- nullable
    snippet          TEXT,                                    -- nullable
    CONSTRAINT fk_emails_user_id FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE,
    CONSTRAINT emails_application_id_fkey FOREIGN KEY (application_id)
        REFERENCES applications (id) ON DELETE SET NULL
);
CREATE UNIQUE INDEX-free constraint: CONSTRAINT uq_emails_user_gmail_message UNIQUE (user_id, gmail_message_id);
CREATE INDEX ix_emails_user_id ON emails (user_id);
```

- 0001 had `gmail_message_id` globally unique (auto-named `emails_gmail_message_id_key`); 0006
  dropped that and replaced it with the per-user pair.
- ⚠️ PG unique constraints are **NULLS DISTINCT** by default: multiple rows with
  `user_id IS NULL` and the same `gmail_message_id` are allowed by `uq_emails_user_gmail_message`.
  (`application_id` has no index.)

### 1.8 `events` (audit log; only "discovery run completed" is written today)

```sql
CREATE TABLE events (
    id          INTEGER SERIAL PRIMARY KEY,                   -- events_id_seq
    entity_type VARCHAR(100) NOT NULL,
    entity_id   INTEGER,                                      -- nullable (discovery writes NULL)
    action      VARCHAR(100) NOT NULL,
    details     JSONB        NOT NULL,                        -- NO DB default (ORM supplies {})
    occurred_at TIMESTAMPTZ  NOT NULL DEFAULT now()
);
```

Written by `discovery/service.py` as `entity_type='discovery'`, `action='run_completed'`,
`details = asdict(DiscoveryReport())` → keys: `urls_seen` (int), `already_known` (int),
`validated` (int), `added` (int), `rejected` (int), `deferred` (int), `sources` (map str→int),
`added_companies` (list[str]), `errors` (list[str]). Nothing reads this table in app code.

### 1.9 `profile` (singular table name; one row per user)

```sql
CREATE TABLE profile (
    id           INTEGER SERIAL PRIMARY KEY,                  -- profile_id_seq
    user_id      INTEGER      NOT NULL,                       -- added 0005
    skills       TEXT[]       NOT NULL,                       -- NO DB default (ORM supplies {})
    target_roles TEXT[]       NOT NULL,                       -- NO DB default (ORM supplies {})
    seniority    VARCHAR(50),                                 -- nullable
    preferences  JSONB        NOT NULL,                       -- NO DB default (ORM supplies {})
    CONSTRAINT uq_profile_user_id UNIQUE (user_id),
    CONSTRAINT fk_profile_user_id FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);
```

- 0001 had `CHECK (id = 1)` named `ck_profile_single_row`; 0005 dropped it, added `user_id`
  (backfilled to `MIN(users.id)`, NULL rows deleted, then NOT NULL), FK by name, unique by name,
  and `setval(pg_get_serial_sequence('profile','id'), …)`.

### 1.10 `refresh_tokens` (rotating session tokens)

```sql
CREATE TABLE refresh_tokens (
    id         INTEGER SERIAL PRIMARY KEY,                    -- refresh_tokens_id_seq
    user_id    INTEGER       NOT NULL,
    token_hash VARCHAR(64)   NOT NULL,                       -- sha256 hex of the raw token
    family_id  VARCHAR(36)   NOT NULL,                       -- uuid4 string, one login family
    created_at TIMESTAMPTZ   NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ   NOT NULL,                       -- no default
    revoked_at TIMESTAMPTZ,                                  -- nullable
    CONSTRAINT refresh_tokens_token_hash_key UNIQUE (token_hash),  -- inline UNIQUE auto-named
    CONSTRAINT refresh_tokens_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);
CREATE INDEX ix_refresh_tokens_user_id   ON refresh_tokens (user_id);
CREATE INDEX ix_refresh_tokens_family_id ON refresh_tokens (family_id);
```

### 1.11 `cv_documents` (one CV per user, file bytes in Postgres)

```sql
CREATE TABLE cv_documents (
    id             INTEGER SERIAL PRIMARY KEY,                -- cv_documents_id_seq
    user_id        INTEGER      NOT NULL,
    filename       VARCHAR(255) NOT NULL,
    content_type   VARCHAR(100) NOT NULL,
    size_bytes     INTEGER      NOT NULL,
    data           BYTEA        NOT NULL,                     -- LargeBinary; no default
    extracted_text TEXT         NOT NULL DEFAULT '',          -- server_default '' (kept)
    uploaded_at    TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT cv_documents_user_id_key UNIQUE (user_id),     -- inline UNIQUE auto-named
    CONSTRAINT cv_documents_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);
```

### 1.12 `api_usage` (per-provider, per-day quota counters)

```sql
CREATE TABLE api_usage (
    id       INTEGER SERIAL PRIMARY KEY,                      -- api_usage_id_seq
    provider VARCHAR(50) NOT NULL,
    day      DATE        NOT NULL,
    count    INTEGER     NOT NULL DEFAULT 0,
    CONSTRAINT uq_api_usage_provider_day UNIQUE (provider, day)
);
```

- Access pattern (must be replicated): upsert via
  `INSERT … ON CONFLICT ON CONSTRAINT uq_api_usage_provider_day DO UPDATE SET count = api_usage.count + amount`,
  guarded (when reserving a request) by a transaction-scoped advisory lock:
  `SELECT pg_advisory_xact_lock(hashtext($provider))` — the lock + read + upsert + COMMIT is the
  atomicity unit.
- `provider` values used: `serpapi`, `serper`, `commoncrawl`, `ai:groq`, `ai:cloudflare`,
  `ai:gemini` (AI keys are `f"ai:{provider.name}"`).
- `day` is `DATE` computed from `datetime.now(timezone.utc).date()` (UTC day).

### 1.13 `discovery_candidates`

```sql
CREATE TABLE discovery_candidates (
    id         INTEGER SERIAL PRIMARY KEY,                    -- discovery_candidates_id_seq
    ats_type   VARCHAR(32)  NOT NULL,
    ats_slug   VARCHAR(255) NOT NULL,
    source     VARCHAR(50)  NOT NULL,                        -- serpapi | serper | commoncrawl
    status     VARCHAR(20)  NOT NULL,                        -- 'added' | 'rejected' (free-form)
    reason     TEXT,                                          -- nullable
    company_id INTEGER,                                       -- nullable
    found_at   TIMESTAMPTZ  NOT NULL DEFAULT now(),          -- overwritten client-side each revisit
    CONSTRAINT uq_discovery_candidates_ats_slug UNIQUE (ats_type, ats_slug),
    CONSTRAINT discovery_candidates_company_id_fkey FOREIGN KEY (company_id)
        REFERENCES companies (id) ON DELETE SET NULL
);
```

### 1.14 `gmail_connections` (one OAuth connection per user)

```sql
CREATE TABLE gmail_connections (
    id                     INTEGER SERIAL PRIMARY KEY,        -- gmail_connections_id_seq
    user_id                INTEGER      NOT NULL,
    gmail_address          VARCHAR(320) NOT NULL,             -- 'pending' placeholder pre-consent
    access_token_encrypted TEXT         NOT NULL,             -- Fernet ciphertext (TEXT, not bytea)
    refresh_token_encrypted TEXT        NOT NULL,             -- Fernet ciphertext
    access_token_expires_at TIMESTAMPTZ NOT NULL,            -- no default
    oauth_state_hash       VARCHAR(64),                       -- nullable, sha256 hex
    oauth_state_expires_at TIMESTAMPTZ,                       -- nullable
    updated_at             TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT gmail_connections_user_id_key UNIQUE (user_id),   -- inline UNIQUE auto-named
    CONSTRAINT gmail_connections_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);
```

- `updated_at` has DB default `now()`; the ORM additionally sets it client-side on every UPDATE
  (`onupdate=func.now()`). There is **no trigger** — the Rust layer must bump `updated_at` itself
  on updates.

### 1.15 `tracked_gmail_threads`

```sql
CREATE TABLE tracked_gmail_threads (
    id                      INTEGER SERIAL PRIMARY KEY,       -- tracked_gmail_threads_id_seq
    user_id                 INTEGER      NOT NULL,
    application_id          INTEGER      NOT NULL,
    thread_id               VARCHAR(255) NOT NULL,            -- Gmail thread id
    last_seen_internal_date BIGINT       NOT NULL,            -- Gmail internalDate in ms (epoch)
    created_at              TIMESTAMPTZ  NOT NULL DEFAULT now(),
    CONSTRAINT uq_tracked_gmail_user_thread UNIQUE (user_id, thread_id),
    CONSTRAINT tracked_gmail_threads_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE,
    CONSTRAINT tracked_gmail_threads_application_id_fkey FOREIGN KEY (application_id)
        REFERENCES applications (id) ON DELETE CASCADE
);
CREATE INDEX ix_tracked_gmail_threads_user_id        ON tracked_gmail_threads (user_id);
CREATE INDEX ix_tracked_gmail_threads_application_id ON tracked_gmail_threads (application_id);
```

### 1.16 `notification_outbox` (Telegram delivery queue)

```sql
CREATE TABLE notification_outbox (
    id              INTEGER SERIAL PRIMARY KEY,               -- notification_outbox_id_seq
    user_id         INTEGER      NOT NULL,
    event_type      VARCHAR(50)  NOT NULL,                    -- see payload table below
    payload         JSONB        NOT NULL,                    -- no default
    attempt_count   INTEGER      NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ  NOT NULL DEFAULT now(),
    last_error      TEXT,                                     -- nullable
    created_at      TIMESTAMPTZ  NOT NULL DEFAULT now(),
    delivered_at    TIMESTAMPTZ,                              -- nullable
    CONSTRAINT notification_outbox_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users (id) ON DELETE CASCADE
);
CREATE INDEX ix_notification_outbox_user_id ON notification_outbox (user_id);
```

### 1.17 `alembic_version` (Alembic-managed)

```sql
CREATE TABLE alembic_version (
    version_num VARCHAR(32) NOT NULL,
    CONSTRAINT alembic_version_pkc PRIMARY KEY (version_num)
);
-- single row: '0007_job_signals' at head
```

The Rust rewrite must keep this table and its exact revision ids so an existing DB is recognized
and future migrations stay diffable (see §3.4).

### 1.18 Constraint / index name inventory (for diff parity)

| Object | Name | Definition |
|---|---|---|
| unique | `companies_name_key` | companies(name) |
| unique | `uq_companies_ats_type_slug` | companies(ats_type, ats_slug) |
| unique | `jobs_url_key` | jobs(url) |
| unique | `uq_applications_user_job` | applications(user_id, job_id) |
| unique | `documents_application_id_key` | documents(application_id) |
| unique | `uq_emails_user_gmail_message` | emails(user_id, gmail_message_id) |
| unique | `uq_profile_user_id` | profile(user_id) |
| unique | `refresh_tokens_token_hash_key` | refresh_tokens(token_hash) |
| unique | `cv_documents_user_id_key` | cv_documents(user_id) |
| unique | `uq_api_usage_provider_day` | api_usage(provider, day) |
| unique | `uq_discovery_candidates_ats_slug` | discovery_candidates(ats_type, ats_slug) |
| unique | `gmail_connections_user_id_key` | gmail_connections(user_id) |
| unique | `uq_tracked_gmail_user_thread` | tracked_gmail_threads(user_id, thread_id) |
| unique | `uq_users_email` | users(email) |
| index | `ix_jobs_company_id` | jobs(company_id) |
| index | `ix_refresh_tokens_user_id` | refresh_tokens(user_id) |
| index | `ix_refresh_tokens_family_id` | refresh_tokens(family_id) |
| index | `ix_applications_user_id` | applications(user_id) |
| index | `ix_emails_user_id` | emails(user_id) |
| index | `ix_tracked_gmail_threads_user_id` | tracked_gmail_threads(user_id) |
| index | `ix_tracked_gmail_threads_application_id` | tracked_gmail_threads(application_id) |
| index | `ix_notification_outbox_user_id` | notification_outbox(user_id) |

FK names: named in migrations → `fk_applications_user_id`, `fk_profile_user_id`, `fk_emails_user_id`;
everything else is unnamed (unlike the named ones, PG auto-names them
`<table>_<column>_fkey`, e.g. `jobs_company_id_fkey`, `applications_job_id_fkey`,
`documents_application_id_fkey`, `emails_application_id_fkey`, `refresh_tokens_user_id_fkey`,
`cv_documents_user_id_fkey`, `discovery_candidates_company_id_fkey`,
`gmail_connections_user_id_fkey`, `tracked_gmail_threads_user_id_fkey`,
`tracked_gmail_threads_application_id_fkey`, `notification_outbox_user_id_fkey`).
Note that FKs do **not** auto-create indexes in PG — the `ix_*` list above is complete.

---

## 2. Migration history (revisions, chain, what each does)

Linear chain, single head. `down_revision` values make an existing DB recognizable; a fresh DB is
created by `alembic upgrade head` which lands on `0007_job_signals`.

| # | revision id | file | down_revision | What it does |
|---|---|---|---|---|
| 1 | `0001_initial_schema` | `0001_initial_schema.py` | `None` | Creates enum `application_status` (explicit `.create(checkfirst=True)`) and tables `companies`, `jobs`, `applications`, `documents`, `emails`, `events`, `profile`, `users`. Single-user era: `users(username UNIQUE, password_hash)` + `CHECK (id=1)` named `ck_users_single_row`; `profile` + `CHECK (id=1)` named `ck_profile_single_row`; `jobs.company_id NOT NULL`; `jobs UNIQUE (source, external_id)` = `uq_jobs_source_external_id`; `applications.job_id UNIQUE` = `applications_job_id_key`; `emails.gmail_message_id UNIQUE` = `emails_gmail_message_id_key`; `documents.application_id UNIQUE`. Downgrade drops tables + enum. |
| 2 | `0002_ats_collectors` | `0002_ats_collectors.py` | `0001_initial_schema` | Adds `companies.ats_type`/`ats_slug` (nullable → **data backfill** `ats_type='unsupported'`, `ats_slug='legacy-'||id::text` → NOT NULL), creates `uq_companies_ats_type_slug`; creates `ix_jobs_company_id`; **drops** `uq_jobs_source_external_id`; adds `jobs.raw_payload JSONB` with temporary server_default `'{}'::jsonb` then removes the default (`alter_column … server_default=None`). |
| 3 | `0003_unmatched_board_jobs` | `0003_unmatched_board_jobs.py` | `0002_ats_collectors` | `ALTER TABLE jobs ALTER COLUMN company_id DROP NOT NULL` (public-board jobs may have no company). Downgrade refuses to run if any `jobs.company_id IS NULL` exists (raises RuntimeError). |
| 4 | `0004_discovery_and_usage` | `0004_discovery_and_usage.py` | `0003_unmatched_board_jobs` | Creates `api_usage` (count has server_default `'0'`) and `discovery_candidates`. |
| 5 | `0005_accounts_and_cv` | `0005_accounts_and_cv.py` | `0004_discovery_and_usage` | The big multi-user migration. `users`: drops `ck_users_single_row`, adds `email VARCHAR(320)`, `is_admin BOOLEAN DEFAULT false`, `is_active BOOLEAN DEFAULT true`, `onboarding_completed BOOLEAN DEFAULT false`, `token_version INTEGER DEFAULT '0'`, `failed_login_attempts INTEGER DEFAULT '0'`, `locked_until TIMESTAMPTZ`, `created_at TIMESTAMPTZ DEFAULT now()`, `password_changed_at TIMESTAMPTZ`; **data backfill** (`email = lower(username)` or `lower(username)||'@legacy.invalid'`, `is_admin=true`, `onboarding_completed=true`); sets `email NOT NULL`; creates `uq_users_email`; **drops column `username`**; `setval` on `users_id_seq`. Creates `refresh_tokens` (+ `ix_refresh_tokens_user_id`, `ix_refresh_tokens_family_id`). `profile`: drops `ck_profile_single_row`, adds `user_id` (backfill `= MIN(users.id)`, delete NULL rows, NOT NULL), named FK `fk_profile_user_id` ON DELETE CASCADE, `uq_profile_user_id`, `setval`. `applications`: adds `user_id` (same backfill/NOT NULL), named FK `fk_applications_user_id` CASCADE, drops `applications_job_id_key`, creates `uq_applications_user_job`, `ix_applications_user_id`. Creates `cv_documents`. |
| 6 | `0006_gmail_tracking` | `0006_gmail_tracking_and_notifications.py` | `0005_accounts_and_cv` | `emails`: drops `emails_gmail_message_id_key`, adds `user_id INTEGER` (nullable), `gmail_thread_id VARCHAR(255)`, named FK `fk_emails_user_id` CASCADE, `ix_emails_user_id`, `uq_emails_user_gmail_message`. Creates `gmail_connections`, `tracked_gmail_threads` (+ its two indexes), `notification_outbox` (+ `ix_notification_outbox_user_id`). |
| 7 | `0007_job_signals` | `0007_job_signals.py` | `0006_gmail_tracking` | `ALTER TABLE jobs ADD COLUMN signals JSONB` (nullable, no default). Existing rows are backfilled lazily: by the collector run, by `GET /jobs/{id}` (compute-and-keep), or by CLI `python -m app.cli backfill-signals` — see §5.2. |

Notes on chain recognition:
- The revision ids embedded in the files are `revision = "0001_initial_schema"` …
  `"0007_job_signals"`; `0006`'s **docstring header** says `Revision ID: 0006_gmail_tracking` and
  that is also the value assigned to `revision`. Downgrade of 0005 raises if `count(users) > 1`.
- No `CREATE INDEX CONCURRENTLY`, no `ALTER TYPE`, no data-format migrations beyond the backfills
  listed above.

---

## 3. How the app connects

### 3.1 URL and driver

- Env var: **`DATABASE_URL`** (pydantic-settings, case-insensitive; also read from a `.env` at the
  repo root: `Path(config.py).parents[3]/.env`; undeclared vars in that file are ignored,
  `extra="ignore"`). No default — the app refuses to start without it (also `SECRET_KEY` required).
- `settings.database_url` normalizes plain provider URLs: a leading `postgres://` or
  `postgresql://` is rewritten to **`postgresql+psycopg://`** (psycopg 3 driver).
- Alembic (`env.py`) injects the same URL into `config.set_main_option("sqlalchemy.url", …)`
  (with `%` escaped to `%%`); `alembic.ini` has `sqlalchemy.url =` empty and
  `script_location = %(here)s/alembic`.
- `app/startup.py` strips the driver prefix back (`postgresql+psycopg://` → `postgresql://`) to
  connect with raw `psycopg.connect(..., connect_timeout=30)`.

### 3.2 Engine / pool

`api/app/db/session.py`:

```python
engine = create_engine(
    settings.database_url,
    pool_pre_ping=True,     # revives connections a server dropped while idle (Neon scale-to-zero)
    pool_size=3,
    max_overflow=2,         # max 5 concurrent connections
    pool_recycle=300,       # seconds; retire before idle server closes them
    connect_args={"connect_timeout": 20},
)
SessionLocal = sessionmaker(autocommit=False, autoflush=False, bind=engine)
```

- **No statement timeouts** are configured anywhere (no `statement_timeout`,
  no `SET LOCAL`, no `options=-c statement_timeout`).
- Alembic online mode uses `engine_from_config` with `poolclass=pool.NullPool`, and
  `compare_type=True` in both offline and online configure calls.
- `Base` is a bare `sqlalchemy.orm.DeclarativeBase` subclass (`api/app/db/base.py`) — no
  naming convention, no metadata customizations, no mixin columns.

### 3.3 Session lifecycle and transaction patterns

- One session per request: FastAPI dependency `get_db()` (in `api/app/db/dependencies.py`) does
  `with SessionLocal() as db: yield db` — the session (and its connection) is closed when the
  request ends; an uncommitted transaction is discarded by the pool's reset-on-return.
- **No auto-commit and no commit-on-close.** Every write path commits explicitly:
  `db.commit()` at the end of the unit of work in each route/service step, `db.flush()` where an
  generated `id` is needed before continuing (`create_user`, drafts, collector syncs, usage
  upserts), and `db.rollback()` to recover from `IntegrityError` (unique violation → HTTP 409) or
  Gmail polling errors. Examples of the granularity: `update_job_status` commits once per PATCH;
  `dispatch_telegram_notifications` commits once per outbox item; the Gmail poller commits per
  tracked thread and rolls back on failure; collector `sync_company_jobs`/`sync_board_jobs` only
  `flush()` (the caller commits).
- No ORM `relationship()` declarations exist on any model, therefore **no ORM-level cascades,
  no lazy/eager loading conventions, no `save-update`/`delete` cascade behavior**. All cross-table
  reads are explicit `select(...)`/joins; all cross-table deletes happen **in the database** via
  FK `ON DELETE` actions (§4). The Rust rewrite must delete child rows in the same places (DB FK
  actions) and must not gain implicit extra deletes.
- Row locking: `SELECT … FOR UPDATE SKIP LOCKED` is used in `dispatch_telegram_notifications`
  and the Gmail thread poller (with a preceding id-only query to narrow the lock set).
- Advisory locking: `SELECT pg_advisory_xact_lock(hashtext(provider))` wraps quota reservation
  (`reserve_request`) — read remaining → upsert `api_usage` → commit.
- There is no scheduler inside `app.main` (no lifespan jobs); collection/polling entry points
  (`sync_company_jobs`, `sync_board_jobs`, `backfill_signals`, `dispatch_telegram_notifications`,
  Gmail polling, discovery runs) are invoked by external triggers/CLI and create their own
  `SessionLocal()` sessions (`app/cli.py` shows the pattern).

### 3.4 Startup migration check (`app/startup.py`)

The container start-up avoids walking Alembic every cold boot:

1. The Dockerfile computes the head revision at build time and writes it to
   `api/HEAD_REVISION` (`ScriptDirectory.from_config(Config('alembic.ini')).get_current_head()`
   → currently `0007_job_signals`).
2. At boot, `read_head()` reads that file; `current_revision()` queries
   `SELECT version_num FROM alembic_version` directly with psycopg (table absent/DB asleep/any
   error ⇒ treat as `None` and proceed).
3. `needs_migration(current, head)` ⇒ `head is None or current != head` (plain string equality —
   there is no ancestor walk; the DB is "current" only if it sits exactly on the build-time head).
4. If a migration is needed: `python -m alembic upgrade head` (cwd = `api/`), subprocess, exit
   code propagated.

⇒ For the Rust rewrite: recognizing an existing DB means `SELECT version_num FROM alembic_version`
and comparing to the expected head string. A database at `0006_gmail_tracking` is upgraded
transactionally by adding nullable `jobs.signals JSONB` and advancing the recorded revision to
`0007_job_signals`; fresh databases use the consolidated embedded schema. Unknown existing
revisions are rejected instead of replaying the fresh schema over existing objects.

### 3.5 Tests (`api/tests/conftest.py`)

- `conftest` sets safe defaults so unit tests run without `.env`:
  `DATABASE_URL=postgresql+psycopg://openhunt:test@localhost:5432/openhunt_test`,
  `SECRET_KEY=test-secret-key-that-is-long-enough-for-checks`. Unit tests use plain
  `sessionmaker` sessions and `rollback()`; no schema is created for them.
- Real-Postgres fixtures (`*_postgres.py` tests) are skipped unless **`TEST_DATABASE_URL`** is
  set. The `engine` fixture (session scope) then: `DROP SCHEMA public CASCADE` +
  `CREATE SCHEMA public`, runs `alembic upgrade head` as a subprocess with
  `DATABASE_URL=TEST_DATABASE_URL`, and yields the engine.
- The per-test `db` fixture yields a `sessionmaker(bind=engine)()` session with `rollback()`,
  then truncates **all 15 tables** in one statement:
  `TRUNCATE api_usage, discovery_candidates, documents, emails, applications, jobs, companies,
  events, notification_outbox, tracked_gmail_threads, gmail_connections, profile, refresh_tokens,
  cv_documents, users RESTART IDENTITY CASCADE` (this also resets all `id` sequences — note it
  covers exactly the tables that exist at head, and that a future table must be added there).
- One migration-roundtrip test does `alembic downgrade 0003_unmatched_board_jobs` then
  `upgrade head` and asserts `api_usage`/`discovery_candidates` disappear/reappear.

---

## 4. Relationships and delete behavior (DB-level)

The ORM declares **no relationships**; every delete cascade below is enforced by the FK
`ON DELETE` clause in the DDL. "NO ACTION" FKs are the default (no `ON DELETE` clause) and mean
deletes of the parent row error out while children exist.

| Child | Parent | ON DELETE | Effect that must be replicated |
|---|---|---|---|
| `refresh_tokens.user_id` | `users.id` | CASCADE | Deleting a user removes all their sessions. |
| `profile.user_id` | `users.id` | CASCADE | Deleting a user removes their profile. |
| `cv_documents.user_id` | `users.id` | CASCADE | Deletes the stored CV bytes. |
| `gmail_connections.user_id` | `users.id` | CASCADE | Removes OAuth connection. |
| `tracked_gmail_threads.user_id` | `users.id` | CASCADE | Removes tracked threads. |
| `notification_outbox.user_id` | `users.id` | CASCADE | Removes queued notifications. |
| `applications.user_id` | `users.id` | CASCADE | Removes the user's applications. |
| `emails.user_id` | `users.id` | CASCADE | Removes the user's email index rows (nullable FK). |
| `emails.application_id` | `applications.id` | SET NULL | Deleting an application keeps emails but detaches them (note: `uq_emails_user_gmail_message` still holds with NULL). |
| `documents.application_id` | `applications.id` | CASCADE | Deleting an application deletes its draft/cover letter. |
| `tracked_gmail_threads.application_id` | `applications.id` | CASCADE | Deletes tracking of threads for that application. |
| `applications.job_id` | `jobs.id` | NO ACTION | **Nothing deletes jobs in app code**; a job with applications cannot be deleted. |
| `jobs.company_id` | `companies.id` | NO ACTION | A company with jobs cannot be deleted. |
| `discovery_candidates.company_id` | `companies.id` | SET NULL | Deleting a company keeps the candidate with a NULL company_id (retry logic treats it as not added). |

Call-outs the Rust layer must preserve:
- There is no code-level "delete user" flow, but the FKs above are the contract (e.g. a future
  account deletion must not orphan rows).
- The collector's job-assignment safety check relies on `jobs.url` being globally unique: a job
  URL found by another company/source raises `CollectorError` instead of moving the row.
- `gmail_connections` is 1:1 with users (unique `user_id`); same for `profile`, `cv_documents`,
  and `documents.application_id` (1:1 with applications).

---

## 5. Serialization gotchas

### 5.1 JSONB payload schemas (exact keys stored)

- **`jobs.raw_payload`** — the untouched source payload per job:
  - ATS collectors (`greenhouse`, `lever`, `ashby`): the full job dict exactly as returned by the
    board API (e.g. Greenhouse: `id`, `title`, `absolute_url`, `content`, `location{name}`,
    `departments[]`, `updated_at`, …).
  - Board scrapers: small synthetic dicts, e.g. dynamitejobs `{category, job_url, company_slug,
    title, description[, apply_url]}`; remotiko `{listing_url, job_url, apply_url, title}`;
    trulyremotework passes the parsed listing payload.
  - `raw_payload.apply_url` is read back by `sync_board_jobs` to re-match jobs to companies via
    ATS URL detection — the Rust reader must keep the key name.
- **`jobs.signals`** — user-independent text facts, produced by `extract_signals()`
  (`app/services/job_scorer.py`); exact shape:
  ```json
  {
    "v": 1,                        // SIGNALS_VERSION = 1 (integer)
    "country": ["…"],              // up to 30 clause strings, each ≤ 400 chars
    "tz":     [{"c": "…", "z": ["utc", "gmt+2"]}],  // ≤ 30 items; c ≤ 400 chars; z = sorted lowercase zone tokens
    "auth":   ["…"],               // ≤ 30 region strings, ≤ 400 chars each
    "terms":  ["c++", "python"]    // normalized (casefolded, whitespace→single space) skill terms
                                   // found in the description; deduped and sorted; NOT length-capped
                                   // (bounded by the skill vocabulary)
  }
  ```
  "Current" signals are recognized by `signals.get("v") == 1`; the SQL backfill predicate is
  `coalesce(jobs.signals->>'v','') <> '1'` (matches SQL NULL, JSON `null`, and older versions).
- **`profile.preferences`** — keys written/read by the app: `country` (str|null),
  `timezones` (list[str]), `work_authorizations` (list[str]), `allowed_seniority` (list[str]),
  `custom_title_keywords` (list[str], ≤ 60 chars each, case-insensitive dedupe),
  `full_name`, `headline`, `summary` (str|null), `projects` (list of
  `{name, description, url}`). Only `full_name`/`headline`/`summary`/`projects` are updated
  conditionally (only when the client sends them); the rest are replaced wholesale on PUT
  /profile. `custom_title_keywords` is also read directly by the notification matcher.
- **`documents.answers`** — `{ "items": { "<question>": "<answer>" }, "generated_by": "<str>",
  "warnings": ["<str>"] }`. Reads use `stored.get("items") or {}` so a legacy/empty dict is safe.
- **`events.details`** — `asdict(DiscoveryReport())`: `urls_seen`, `already_known`, `validated`,
  `added`, `rejected`, `deferred` (ints), `sources` (map), `added_companies` (list[str]),
  `errors` (list[str]).
- **`notification_outbox.payload`** — keyed by `event_type`:
  - `application_status`: `{title, company, url, old_status, new_status}`
    (`old_status` is the enum **value** string or the literal `"not tracked"`).
  - `application_reply`: `{title, company, url}`
  - `new_matching_job`: `{title, company, url}`
  Dispatch raises on any other `event_type`.

### 5.2 Enum storage and special columns

- `application.status` is the only enum column: **native PG enum** `application_status`, values
  stored as lowercase strings (`new`, `shortlisted`, `drafted`, `applied`, `replied`, `interview`,
  `rejected`, `offer`, `skipped`). `ApplicationStatus` is a `str, Enum` so the values double as
  JSON strings in payloads/cookies (e.g. `old_status`/`new_status` in notification payloads).
  Everything else that looks enum-ish is plain VARCHAR with app-side vocabulary:
  `jobs.remote_scope` ∈ {`remote`,`hybrid`,`onsite`}, `discovery_candidates.status` ∈
  {`added`,`rejected`}, `jobs.source`/`companies.ats_type` (§1.4/§1.3 values),
  `emails.classification` (only value written: `application_reply`),
  `notification_outbox.event_type` (§5.1), `api_usage.provider` (§1.12).
- `emails` column name is the reserved word **`from`** (mapped from Python attribute
  `from_address`). Any raw SQL must quote it as `"from"`.
- `refresh_tokens.token_hash` = sha256 hex of the raw token (64 chars, unique);
  `family_id` = `str(uuid.uuid4())` generated **client-side** (Python) — replicate UUID v4
  formatting in Rust.
- `tracked_gmail_threads.last_seen_internal_date` is **Gmail internalDate in epoch
  milliseconds** stored as BIGINT — not seconds.
- `gmail_connections` tokens are Fernet ciphertexts (TEXT), the key being
  `base64(sha256(SECRET_KEY))`; `oauth_state_hash` = sha256 hex of the OAuth state.

### 5.3 Timezones

- Every timestamp column is **`TIMESTAMPTZ`** (`DateTime(timezone=True)`) — the single exception
  being a model-level omission on `companies.created_at` (model says `DateTime()` without
  tz, DB is `timestamptz` per migration 0001; the DB wins).
- Server defaults are `now()`; Python writers always use **timezone-aware UTC**:
  `datetime.now(timezone.utc)` (accounts `_now()`, gmail `_now()`, notifications, collectors'
  `seen_at`, `applied_at`, `expires_at`, `revoked_at`, `access_token_expires_at`,
  `oauth_state_expires_at`, `next_attempt_at`, `delivered_at`). Values parsed from sources are
  coerced to aware UTC as well (`parse_datetime` attaches `timezone.utc` to naive ISO strings;
  `received_at` = `datetime.fromtimestamp(internal_date/1000, tz=utc)`). ⇒ The Rust layer should
  write aware-UTC timestamps; expect aware datetimes back from timestamptz reads.
- `api_usage.day` is a **DATE**, computed in UTC (`datetime.now(timezone.utc).date()`).
- `posted_at` comes from ATS payloads (`updated_at` etc.) and may be any instant; `first_seen_at`
  / `last_seen_at` default to `now()` on INSERT but the collector **always** overwrites
  `last_seen_at` (and the whole row) on each sync with the run's `seen_at`.

### 5.4 Python-side vs server-side defaults (what an INSERT must supply)

Server defaults that really exist in the DDL (safe to omit on INSERT):
`users.is_admin/is_active/onboarding_completed/token_version/failed_login_attempts/created_at`,
`companies.created_at`, `jobs.first_seen_at/last_seen_at`, `applications.created_at`,
`events.occurred_at`, `refresh_tokens.created_at`, `cv_documents.extracted_text/uploaded_at`,
`api_usage.count`, `discovery_candidates.found_at`, `gmail_connections.updated_at`,
`tracked_gmail_threads.created_at`, `notification_outbox.attempt_count/next_attempt_at/created_at`.

NOT NULL columns with **no** server default (the ORM supplies them client-side — the Rust layer
must too): `users.email/password_hash`, `companies.name/ats_type/ats_slug`,
`jobs.source/external_id/url/title/tags/is_active/raw_payload`, `applications.user_id/job_id/status`,
`emails.gmail_message_id/"from"/received_at`, `events.entity_type/action/details`,
`profile.user_id/skills/target_roles/preferences`, `refresh_tokens.user_id/token_hash/family_id/expires_at`,
`cv_documents.user_id/filename/content_type/size_bytes/data`, `api_usage.provider/day`,
`discovery_candidates.ats_type/ats_slug/source/status`, `gmail_connections.user_id/gmail_address/
access_token_encrypted/refresh_token_encrypted/access_token_expires_at`,
`tracked_gmail_threads.user_id/application_id/thread_id/last_seen_internal_date`,
`notification_outbox.user_id/event_type/payload`.

Client-side defaults that exist **only** in the ORM (no DB default, but code always provides a
value): `users.is_admin=False`, `is_active=True`, `onboarding_completed=False`,
`token_version=0`, `failed_login_attempts=0`; `jobs.tags=[]`, `is_active=True`,
`raw_payload={}`; `profile.skills=[]`, `target_roles=[]`, `preferences={}`;
`documents.answers={}`; `events.details={}`; `application.status='new'`;
`api_usage.count=0`; `gmail_connections.updated_at=now()` on update (`onupdate`).
`jobs.signals` uses `JSONB(none_as_null=True)`: Python `None` becomes SQL NULL.
All INTEGER PKs are sequence-backed; raw SQL inserts with explicit `id` require a manual
`setval` afterwards (migration 0005 demonstrates the idiom).

### 5.5 Backfill/lazy-fill behaviors to replicate

- Missing/old `jobs.signals` are filled lazily in three places: collector sync (reuses stored
  signals when title/location/description are unchanged), `GET /jobs/{id}` (compute + `db.commit()`
  so the row keeps them), and CLI `backfill-signals` (batches of 200, oldest `id` first, commits
  per batch, `WHERE coalesce(signals->>'v','') <> '1'`).
- `jobs.is_active` is a per-collector snapshot flag: rows of that company/source not seen in the
  snapshot get `is_active=False` (only when the snapshot is "complete" for board scrapers).
- `discovery_candidates` retry windows: `reason='no matching tech roles'` retried after 30 days,
  any other rejection after 90 days; `added` rows never retried; on revisit the row is updated in
  place (status/reason/source/company_id/found_at=now).

---

## 6. Triggers / extensions

**None.** No `CREATE EXTENSION` (no pg_trgm, citext, uuid-ossp, pgcrypto…), no triggers, no
functions, no views, no materialized views, no partitions, no foreign tables anywhere in
migrations or code. `updated_at` maintenance is done by the app (`onupdate=func.now()`), not the
database. `alembic_version` is the only non-application table.

---

## 7. Migration actions outside plain table creation

- **0001**: explicit native-enum creation (`application_status.create(checkfirst=True)`) and its
  drop in downgrade; unnamed inline UNIQUE constraints (PG auto-naming — see §1.18).
- **0002**: data backfill (`UPDATE companies SET ats_type='unsupported', ats_slug='legacy-'||id::text
  WHERE … IS NULL`) before NOT NULL; constraint drop/create swap; temporary server_default on
  `raw_payload` removed right after.
- **0003**: nullable change only; guarded downgrade.
- **0005**: large data migration (email derivation, admin promotion, per-row user_id backfills,
  row deletions, two `setval(pg_get_serial_sequence(...))` calls, constraint drops/creations with
  exact names, column drops). Downgrade refuses when more than one user exists.
- **0006**: constraint swap on `emails` (global unique → composite per-user unique).
- **0007**: additive nullable column only (backfill deferred to app/CLI, §5.5).
- Nothing uses `CREATE INDEX CONCURRENTLY`, `ALTER TYPE`, `CREATE/DROP EXTENSION`, or runs inside
  explicit transaction-control statements; all migrations run in Alembic's default
  transaction-per-migration over a NullPool connection.

---

## 8. Quick parity checklist for the Rust implementation

1. 15 tables + enum `application_status` + `alembic_version`, exact names/cols/types per §1.
2. All `TIMESTAMPTZ` + aware-UTC writes; `api_usage.day` is `DATE` in UTC.
3. `jobs.tags`, `profile.skills`, `profile.target_roles` are `TEXT[]` NOT NULL **without** DB
   defaults — always supply on INSERT.
4. FK ON DELETE actions exactly as §4 (this is the only cascade mechanism in the system).
5. Unique constraints/indexes with the names in §1.18 (esp. `uq_*` names referenced by ON CONFLICT
   and by tests).
6. `api_usage` upsert + `pg_advisory_xact_lock(hashtext(provider))` reservation semantics.
7. Explicit commit-per-unit-of-work (no ambient transaction spanning requests); `FOR UPDATE SKIP
   LOCKED` for outbox dispatch and Gmail polling.
8. Startup recognition: `SELECT version_num FROM alembic_version` == `0007_job_signals`; else run
   migrations to head.
9. JSONB payloads byte-compatible with §5.1 (`v: 1` signals version sentinel; `apply_url` key
   inside `raw_payload`; outbox payload keys per event type).
10. Native PG enum for `applications.status` with lowercase value strings; reserved-word column
    `"from"` in `emails`.
