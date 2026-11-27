# SPEC_TESTS — Behavioral contract pinned by the openHunt Python test suite

Source of truth: `api/tests/**` (19 test files + `conftest.py` + `reference_scorer.py` oracle + `fixtures/`).
This document is written for the Rust rewrite: it lists every test, the exact assertions it pins
(status codes, JSON keys, numbers, orderings, idempotency), the test infrastructure a Rust harness
must replicate, and the gaps where intent must be inferred from source.

Response JSON is **snake_case everywhere** (Pydantic models without aliasing):
`score`, `score_reasons`, `first_seen_at`, `target_roles`, `custom_title_keywords`, `expires_in`,
`onboarding_completed`, `added_total`, etc. No camelCase keys appear anywhere in tests.

---

## 1. Test infrastructure (conftest.py + per-file harness)

### 1.1 Environment bootstrap (`conftest.py`)
- `os.environ.setdefault("DATABASE_URL", "postgresql+psycopg://openhunt:test@localhost:5432/openhunt_test")`
- `os.environ.setdefault("SECRET_KEY", "test-secret-key-that-is-long-enough-for-checks")`
  (33 chars, satisfies the production secret-strength rule)
- `TEST_DATABASE_URL` env var gates **all real-Postgres tests**. Without it they are *skipped*, never failed:
  - `engine` fixture: `pytest.skip("set TEST_DATABASE_URL to run the Postgres tests")`
  - the three `*_postgres.py` files: module-level `pytest.mark.skipif(not os.environ.get("TEST_DATABASE_URL"), ...)`.

### 1.2 Real Postgres harness (session-scoped `engine`, function-scoped `db`)
- `engine`: if no `TEST_DATABASE_URL` → skip. Otherwise `DROP SCHEMA public CASCADE; CREATE SCHEMA public`,
  then run **`alembic upgrade head` as a subprocess** (`python -m alembic upgrade head`, cwd = `api/`,
  env `DATABASE_URL = TEST_URL`). A Rust harness needs an equivalent "migrate from scratch" step.
- `db`: a plain SQLAlchemy `Session`. After each test: `session.rollback()`, then
  `TRUNCATE api_usage, discovery_candidates, documents, emails, applications, jobs, companies, events,
  notification_outbox, tracked_gmail_threads, gmail_connections, profile, refresh_tokens, cv_documents,
  users RESTART IDENTITY CASCADE`. (The table list itself documents the schema surface.)
- `alembic_cmd` fixture: callable `alembic("downgrade"/"upgrade", revision)` used by migration tests.

### 1.3 Which tests are Postgres-only
| File | DB needed? |
|---|---|
| `test_integration_postgres.py` (10 tests) | **Yes** — drops/recreates schema |
| `test_accounts_postgres.py` (26 tests) | **Yes** |
| `test_performance_postgres.py` (10 tests) | **Yes** |
| all other 13 files | **No** — pure unit tests with fakes/monkeypatches; never open a DB connection |

### 1.4 HTTP client usage
- `fastapi.testclient.TestClient(app)` everywhere HTTP is exercised.
- Dependency overrides via `app.dependency_overrides[get_db] = lambda: db`; cleared after each test.
  - `test_integration_postgres.py` `client` fixture: overrides `get_db` **and** `get_current_user`
    (auto-authenticated as a user created by `create_user(db, "ada@example.com", "a-long-test-password",
    check_signup_rules=False)`). Note: `check_signup_rules=False` bypasses signup-enabled/allowlist checks.
  - `test_performance_postgres.py` `client`: overrides **only** `get_db`; real auth is used — tests sign up via
    `POST /auth/signup` and pass `Authorization: Bearer <access_token>`. Also clears `dashboard._SCORE_CACHE`
    before each test.
  - `test_accounts_postgres.py` `raw_client`: overrides **only** `get_db` — the real auth flow (cookies,
    rotation, lockout) is exercised end-to-end.
- Unauthenticated checks in `test_companies_api.py` run against `TestClient(app)` with only `get_db`
  overridden by a `FakeSession` (in-memory list), plus `get_current_user`/`require_admin` overridden with an
  admin `User` object for the authenticated part.

### 1.5 Fixture factories a Rust harness must replicate
| Helper | Defined in | What it does |
|---|---|---|
| `signup(client, email="ada@example.com", password=PASSWORD)` | accounts/perf tests | `POST /auth/signup {"email","password"}`; PASSWORD = `"a-long-test-password"` |
| `bearer(response)` | accounts/perf tests | `{"Authorization": f"Bearer {response.json()['access_token']}"}` |
| `make_job(db, title="Backend Engineer", slug="acme", ext="1")` | accounts tests | `Company(name=slug.title(), ats_type="greenhouse", ats_slug=slug)` + `Job(source="greenhouse", external_id=ext, url=f"https://boards.greenhouse.io/{slug}/jobs/{ext}", title, company_id, description="<p>Build things.</p>", tags=[], raw_payload={})` |
| `add_jobs(db, titles, description="<p>Build things.</p>", signals=None)` | perf tests | one company `Acme`/`greenhouse`/`acme`; jobs with `first_seen_at = now(utc) - i minutes` (index i = position in list ⇒ **later list entries are older**), `tags=[]`, `raw_payload={}`, returns job ids |
| `make_docx(text)` | accounts + cv tests | minimal DOCX: zip containing only `word/document.xml`, one `<w:p><w:r><w:t>LINE</w:t></w:r></w:p>` per line, root `<w:document xmlns:w="x"><w:body>…</w:body></w:document>` |
| `make_pdf(text)` | test_cv | hand-crafted single-page PDF (objects 1–5, Helvetica, `BT … Tj T* … ET` text stream, `%PDF-1.4`, xref, `%%EOF`) |
| `CV` constant | accounts tests | `"Jane Example\nBackend engineer with Python, FastAPI, PostgreSQL and Docker experience.\njane@example.com\n"` |
| `use_cookie(client, value)` | accounts tests | clears cookies, then sets cookie **`openhunt_refresh`** on `domain="testserver.local"`, `path="/"` (simulates another tab / token theft) |
| `CLIENT` | accounts tests | `{"X-OpenHunt-Client": "web"}` — required header for refresh/logout |
| `FakeSource(name, urls)` | integration tests | discovery source with `fetch_urls(db) -> urls`, `errors: list[str]` |
| `FakeSession`/`FakeResult`/`FakeDB` | collectors/companies/auth/accounts_rules/ai | minimal duck-typed DB fakes |

---

## 2. File-by-file test contracts

### 2.1 `test_startup.py` (no DB)
| Test | Pinned behavior & assertions |
|---|---|
| `test_migrations_are_skipped_only_when_the_database_is_at_the_recorded_head` | `startup.needs_migration(current, head)` truth table: `("0007_job_signals","0007_job_signals") → False`; `("0006_gmail_tracking","0007_job_signals") → True`; `(None, head) → True` (fresh DB migrates); `(current, None) → True` (unknown head ⇒ migrate, fail safe) |
| `test_head_file_is_read_and_missing_files_mean_unknown` | `read_head` strips trailing newline/whitespace (`"0007_job_signals\n"` → `"0007_job_signals"`); missing file → `None`; whitespace-only file → `None` |

### 2.2 `test_security.py` (no DB)
| Test | Pinned behavior & assertions |
|---|---|
| `test_passwords_use_argon2id_and_verify` | `hash_password` output starts with `$argon2id$`; verify correct True / wrong False; `password_needs_rehash(hashed)` False for fresh hashes |
| `test_legacy_scrypt_hashes_still_verify_and_ask_for_an_upgrade` | Legacy format `scrypt$<salt-hex>$<digest-hex>` (scrypt n=2**14, r=8, p=1, 16-byte salt) verifies the right password, rejects others, and `password_needs_rehash` → True |
| `test_garbage_hashes_never_verify` | `verify_password("x","not-a-hash")` and `verify_password("x","scrypt$zz$zz")` return **False** (must not raise) |
| `test_access_tokens_carry_subject_version_and_type` | JWT HS256 claims: `sub == "7"` (string user id), `ver == 3` (token_version), `typ == "access"`, non-empty `jti` |
| `test_expired_and_foreign_tokens_are_rejected` | Token created with `expires_delta=timedelta(seconds=-5)` raises `jwt.InvalidTokenError`; token signed with a different 32+ char secret raises; token with `typ="refresh"` signed with the **correct** secret also raises (typ is enforced) |
| `test_refresh_tokens_are_random_and_stored_hashed` | Two `new_refresh_token()` calls give different raws, raw length ≥ 60; `hash_token(raw)` ≠ raw and is what gets stored |
| `test_new_hashes_use_the_light_argon2_settings_and_old_hashes_are_upgraded` | New hashes contain the parameter string `m=19456,t=2,p=1`; a hash produced with **library-default** (heavy) Argon2 params still verifies but `password_needs_rehash` → True (transparent upgrade on login) |

### 2.3 `test_auth.py` (no DB; `FakeDB` returns a fixed `User` from `.get`)
`make_user` defaults: `id=5, email="ada@example.com", password_hash="x", is_admin=False, is_active=True,
onboarding_completed=True, token_version=2`.
| Test | Pinned behavior & assertions |
|---|---|
| `test_valid_token_returns_the_user` | `get_current_user` with `Bearer` token `create_access_token("5", token_version=2)` returns the exact user object |
| `test_bad_tokens_and_inactive_users_are_rejected` (5 cases) | All → `HTTPException` **401**: missing credentials (None); `"garbage"` token; token with `token_version=1` vs user's `ver=2` (password changed since); token valid but `is_active=False`; token valid but user row missing |
| `test_admin_only_dependency` | `require_admin` passes through an admin; non-admin → `HTTPException` **403** |

### 2.4 `test_accounts_rules.py` (no DB; FakeDB stub)
| Test | Pinned behavior & assertions |
|---|---|
| `test_signup_allowlisted_email_does_not_grant_admin_privileges` | With `signup_enabled=True` and `allowed_signup_emails="admin@example.com"`, creating `admin@example.com` yields `user.is_admin is False` — **the allowlist never confers admin** |
| `test_emails_are_trimmed_lowercased_and_checked` | `validate_email("  Ada@Example.COM ") == "ada@example.com"`; `normalize_email("A@B.co") == "a@b.co"`; invalid: `""`, `"nope"`, `"a@b"`, `"a b@c.de"`, `"@example.com"` → `AuthError` with `status_code == 422` |
| `test_weak_passwords_are_rejected` (6 params) | Rejected: `"short"` (too short), `"a"*129` (too long ⇒ max 128), `"password123"` (common list), `"1234567890"` (common list), `"aaaaaaaaaaaa"` (fewer than 4 distinct chars), `"ada.lovelace-1"` (contains the email local part) |
| `test_reasonable_passphrases_are_accepted` | `"correct horse battery staple"` and `"Tr0ub4dor&3-and-more"` pass validation (empty email ok) |

Source-derived rules behind these (not asserted directly, but the exact contract the Rust port must keep):
min length 10, max 128, ≥ 4 distinct casefolded chars, password must not contain the email local part when
that local part is ≥ 4 chars, case-insensitive common-password blocklist
(`password, password1, password12, password123, passw0rd123, 1234567890, 12345678910, 123456789012,
qwertyuiop, qwerty123456, iloveyou123, letmein1234, welcome1234, admin12345, administrator, changeme123,
abcdefghij, 0123456789, 1q2w3e4r5t, openhunt123`). Email regex: `^[^@\s]+@[^@\s]+\.[^@\s]+$`, max 254.

### 2.5 `test_config.py` (no DB)
| Test | Pinned behavior & assertions |
|---|---|
| `test_settings_load_from_env_example_even_with_compose_and_frontend_keys` | Regression: unknown keys in repo-level `.env` must be **ignored**, not crash. Loading `ROOT/.env.example` gives: `app_name == "openHunt"`, `api_port == 8000`, `serpapi_api_key == ""`, `serpapi_monthly_cap == 250`, `groq_model == "openai/gpt-oss-120b"` |
| `test_plain_postgres_urls_are_converted_to_the_psycopg_driver` | `postgresql://u:p@host/db?sslmode=require` and `postgres://u:p@host/db` both become `postgresql+psycopg://u:p@host/db…` (prefix rewrite, query string preserved) |
| `test_non_secret_settings_have_defaults_for_small_entry_points` | `requests_per_minute == 20`, `access_token_expire_minutes == 15`, `signup_enabled is True` |
| `test_production_requires_a_strong_secret_key` | `app_env="production"` + `secret_key="short"` → `ValueError` matching `SECRET_KEY` (source message: `production SECRET_KEY must be a strong random value`; rule: ≥ 32 chars, must not contain "replace") |
| `test_signup_allowlist_is_parsed_and_normalized` | `" Ben@Example.com, other@example.com ,"` → `allowed_signup_email_set == {"ben@example.com","other@example.com"}` (trim, casefold, skip empties) |

Other defaults the tests rely on: `refresh_token_days=30`, `refresh_cookie_name="openhunt_refresh"`,
`max_failed_logins=5`, `lockout_minutes=15`, `cv_max_bytes=3_000_000`, `discovery_max_validations_per_run=15`,
`serper_daily_cap=20`, `serper_total_cap=2000`, `commoncrawl_enabled=True`, `ai_requests_per_minute=10`,
`groq_daily_cap=200`, `gemini_model="gemini-2.5-flash-lite"`, `cors_origins=["http://localhost:3000"]`.

### 2.6 `test_job_parser.py` (no DB)
| Test | Pinned behavior & assertions |
|---|---|
| `test_parse_job_description_extracts_details` | From raw text with labeled lines (`Title:`, `Company:`, `Location:`) → `parse_job_description(raw, source="greenhouse", url=…)`: title contains `"Senior Full-Stack Engineer"`; `company == "Northstar Labs"`; `location == "Remote"`; `remote is True`; `"python"` and `"postgresql"` in `job.skills` (lowercase skill names) |

### 2.7 `test_job_scorer.py` (no DB; scorer on parser objects / dicts)
| Test | Pinned behavior & assertions |
|---|---|
| `test_score_job_returns_high_score_for_profile_match` | Senior Backend Engineer, Remote, FastAPI/PostgreSQL/SQLAlchemy/TypeScript text + profile(backend,full-stack; tech_stack python/fastapi/postgresql/typescript/react; remote_only; allowed_seniority={senior}) → `score >= 70`, reasons non-empty |
| `test_score_job_returns_lower_score_for_mismatch` | iOS Engineer, On-site, Swift/Apple text + backend profile → `score < 50` |
| `test_stage_one_excludes_titles_outside_target_roles` | `Frontend Engineer` + default profile (preferred_roles=[backend,full-stack]) → `score == 0` and reasons contain exactly `"excluded: title does not match your selected role types"` |
| `test_every_tech_role_counts_when_no_role_types_are_selected` | `preferred_roles=[]` ⇒ Frontend > 0, DevOps > 0, **Account Executive == 0** (empty selection = every *tech* role, still not sales) |
| `test_custom_title_keywords_extend_the_match` | `Technical Recruiter` scores 0 with `preferred_roles=[]` alone; > 0 with `custom_title_keywords=["recruiter"]` |
| `test_skill_mentions_in_the_description_raise_the_score` | Profile `tech_stack={"rust","kafka"}`: description mentioning "Rust and Kafka" scores strictly higher than a plain description (the +2-per-mentioned-skill bonus, max +10) |
| `test_stage_one_excludes_seniority_unless_profile_allows_it` | `Staff Backend Engineer` + default profile → score 0, some reason contains `"seniority not allowed"`; with `allowed_seniority={"staff"}` → score > 0 |
| `test_stage_one_checks_country_timezone_and_work_authorization` | Job text: US-only + EST hours + US work auth; profile(country=Kenya, timezones={EAT}, work_authorizations={Kenya}) → score 0 with **all three** exact reason strings present: `"excluded: country restriction does not include your country"`, `"excluded: timezone restriction does not match your timezones"`, `"excluded: work-authorization requirement is not in your profile"` |
| `test_stage_one_detects_country_work_authorization_requirement` | Text `"US work authorization required."` + work_authorizations={Kenya} → score 0 with the work-authorization reason |
| `test_stage_one_keeps_region_requirements_matching_profile` | Kenya-only + EAT + Kenya auth text with matching profile → score > 0 and **no** reason starts with `"excluded:"` |
| `test_scoring_accepts_the_dictionaries_the_dashboard_builds` | Regression: dict jobs (keys `title/description/location_text/seniority/skills`) must not score 0; `Backend Engineer` + "Build FastAPI services" + skills=["python"] + tech_stack={python,fastapi} → `score >= 60`, `"role match"` in reasons |

### 2.8 `test_roles.py` (no DB)
| Test | Pinned behavior & assertions |
|---|---|
| `test_tech_titles_are_recognised` (21 params) | Exact family mapping: `Senior Backend Engineer→backend`, `Front-End Developer→frontend`, `Full Stack Engineer→full-stack`, `Software Engineer, Payments→software-engineer`, `Python Developer→software-engineer`, `iOS Engineer→mobile`, `Site Reliability Engineer→devops`, `Platform Engineer→devops`, `Data Analyst→data`, `Machine Learning Engineer→ml-ai`, `AI Engineer→ml-ai`, `Senior Product Designer→design`, `Technical Program Manager→product`, `QA Automation Engineer→qa`, `Application Security Engineer→security`, `Technical Writer→devrel-docs`, `Solutions Engineer→support`, `Engineering Manager→engineering-management`, `Firmware Engineer→embedded`, `Gameplay Programmer→game`, `Solidity Developer→web3`; all `is_tech_title` True |
| `test_non_tech_titles_are_not_tech` (9 params) | NOT tech: `Account Executive, Sales Manager, Marketing Manager, Recruiter, Business Developer, AI Sales Manager, Designer, Office Manager, ""` |
| `test_matches_roles_uses_selected_families_only` | `matches_roles("Backend Engineer", ["backend","full-stack"])` True; `matches_roles("DevOps Engineer", ["backend","full-stack"])` False; with `["devops"]` True |
| `test_empty_selection_means_every_tech_role_but_not_other_jobs` | `matches_roles("Data Engineer", [])` True; `matches_roles("QA Engineer", None)` True; `matches_roles("Account Executive", [])` False |
| `test_custom_keywords_and_legacy_free_text` | `matches_roles("Technical Recruiter", [], ["recruiter"])` True; `matches_roles("Backend Engineer", [], ["recruiter"])` **False** (custom words *replace* "all tech"); `matches_roles("Cloud Wizard", ["wizard"])` True (legacy free-text role kept as keyword) |
| `test_split_role_values_separates_keys_from_free_text` | `split_role_values(["Backend","full-stack","  ","wizard","backend"]) == (["backend","full-stack"], ["wizard"])` — casefold to known keys, dedupe, drop blanks, unknown words → free text |
| `test_search_phrases_and_catalog` | `search_phrases_for(["backend"]) == ["backend engineer", "backend developer"]`; `search_phrases_for([])` > 20 phrases; `[item["key"] for item in catalog()] == list(ALL_FAMILY_KEYS)` (stable order) |

### 2.9 `test_collectors.py` (no DB; ATS collectors + board parsers + sync)
| Test | Pinned behavior & assertions |
|---|---|
| `test_collectors_normalize_saved_response_fixtures` (3 params: greenhouse/lever/ashby) | With `fetch_json` monkeypatched to return the saved fixture: collector produces **exactly 1** `NormalizedJob`; `source == ats_type`; `external_id` truthy; `title` truthy; `url.startswith("https://")`; `raw_payload == records[0]` (the original API record, dict-equal). Fixture root: greenhouse/ashby use `fixture["jobs"]`, lever is a bare list |
| `test_detect_ats_from_apply_url` (6 params) | `https://boards.greenhouse.io/acme/jobs/42 → (greenhouse, acme)`; `https://jobs.lever.co/acme/abc123/apply → (lever, acme)`; `https://jobs.eu.lever.co/acme/abc123 → (lever, acme)`; `https://jobs.ashbyhq.com/acme/role/apply → (ashby, acme)`; `https://apply.workable.com/acme/j/abc123 → (workable, acme)`; `https://example.org/jobs/42 → (None, None)` |
| `test_workable_collector_is_explicitly_unavailable` | `get_collector("workable")` raises `CollectorUnavailableError` matching `"No public collector"` |
| `test_sync_dedupes_urls_persists_raw_payload_and_deactivates_missing_jobs` | Company sync where the feed contains the same URL twice and one pre-existing job's URL: result `inserted == 0`; the matched job is **updated in place** (`external_id → "new-id"`, `raw_payload == {"id":"new-id"}`, stays active); the pre-existing job NOT in the feed is deactivated (`is_active False`) |
| `test_snapshot_dedupes_repeated_url` | `dedupe_snapshot([job, job]) == [job]` (URL-keyed) |
| `test_fetch_json_checks_robots_rate_limit_and_user_agent` | `fetch_json` calls robots check (`can_fetch_url` → True), rate limiter `acquire()`, sends a non-empty `User-Agent` header and a positive timeout; returns parsed JSON |
| `test_fetch_text_caches_response_after_robots_check` | Second `fetch_text` of the same URL hits the cache: 2 robots checks, **1** HTTP call |
| `test_rate_limiter_enforces_two_second_spacing` | `RateLimiter(requests_per_minute=30, min_interval_seconds=2.0)`: two back-to-back `acquire()` calls sleep exactly `[2.0]` once (min spacing enforced) |
| `test_public_board_parsers_read_saved_fixtures` | Exact parser outputs (see §4 fixture details): remotiko listing → `[("/job/backend-engineer/", "Backend Engineer")]` + `has_next_page is True`; remotiko job → `("Backend Engineer", "https://boards.greenhouse.io/acme/jobs/42", "Build backend services.")`; TRW corpus → only the tech job URL `https://trulyremotework.com/jobs/backend-engineer-acme` (Marketing Manager filtered out); TRW job → `apply_url == "https://jobs.ashbyhq.com/acme/42"`, `title == "Backend Engineer"`; dynamite sitemap → `["https://dynamitejobs.com/company/acme/remote-job/backend-engineer"]`; dynamite detail → title `"Backend Engineer"`, description `"Build backend services."` |
| `test_sync_board_jobs_matches_apply_url_and_only_deactivates_complete_snapshots` | Board sync: a `NormalizedJob` whose `raw_payload["apply_url"]` equals an existing company's board URL gets that `company_id` attached; with `complete_snapshot=False` jobs missing from the feed stay active; with `complete_snapshot=True` the missing job is deactivated |

### 2.10 `test_discovery.py` (no DB; query building, candidates, providers, board validation)
| Test | Pinned behavior & assertions |
|---|---|
| `test_queries_use_site_operators_and_rotate` | `build_search_queries(["backend","full-stack"])` contains `site:jobs.lever.co "backend engineer" remote` and `site:boards.greenhouse.io "full stack developer" junior remote`; no "devops" queries leak when not selected; queries are unique; empty roles ⇒ every-tech queries (contains "site reliability engineer", "data analyst"; more queries than the 2-role case). `rotate(queries, cursor=len-1, count=2) == [queries[-1], queries[0]]` (wrap-around); `rotate([], 0, 3) == []` |
| `test_extract_candidates_handles_each_ats_and_skips_noise` | From 8 URLs → exactly `{("lever","acme-labs"), ("greenhouse","widgetco"), ("greenhouse","gadget-inc"), ("ashby","orbit")}`. Greenhouse embed URL `…/embed/job_board?for=WidgetCo` yields slug **`widgetco`** (lowercased) with display name preserved separately (`"WidgetCo"`); `embed/job_app` (no `for=`) skipped; `job-boards.greenhouse.io/Gadget-Inc/…` → `("greenhouse","gadget-inc")`; workable and non-ATS URLs skipped |
| `test_display_name_from_slug` | `display_name("acme-labs") == "Acme Labs"`; `display_name("big_co.io") == "Big Co Io"` |
| `test_search_result_parsers` | `parse_serpapi_results({"organic_results":[{"link":…},{"title":"no link"}]}) == ["https://jobs.lever.co/a"]` (entries without `link` dropped); `parse_serper_results({"organic":[…]})` same shape; `parse_serpapi_results({}) == []`; `parse_serper_results(None) == []` |
| `test_serpapi_search_uses_google_engine_and_parses_results` | `SerpApiSearchProvider("test-key").search(q)` does an HTTP GET with exactly `params == {"engine":"google","q":q,"api_key":"test-key","num":20}`; returns the parsed link list; rate limiter is acquired |
| `test_configured_search_providers_include_serpapi_and_keep_optional_serper` | With both keys set: provider names order `["serpapi","serper"]`; serpapi budget `.monthly == 250` and `.daily is None` |
| `test_common_crawl_parsers_use_saved_fixtures` | `parse_collinfo(collinfo_json) == "https://index.commoncrawl.org/CC-MAIN-2026-30-index"` (picks the newest/first collection); `parse_collinfo([])` raises `DiscoveryError`; `parse_cdx_lines(ndjson)` returns **7 URLs** (skips blank line, non-JSON line, JSON without `url`); candidate set from those URLs == the 5 (ats, slug) pairs listed in §4 |
| `test_validate_board_outcomes` (8 params) | `validate_board("lever","acme").outcome`: `["Senior Backend Engineer","Designer"] → "ok"`; `["Full-Stack Developer"] → "ok"`; `["Senior Data Engineer","Sales Manager"] → "ok"`; `["Account Executive","Marketing Manager"] → "no_match"`; `[] → "no_match"`; HTTPStatusError 404 → `"dead"`; plain `CollectorError("timeout") → "transient"`; 503 → `"transient"` |
| `test_validate_board_reports_unsupported_ats` | `validate_board("workable","acme").outcome == "unsupported"` |
| `test_board_check_dataclass` | `BoardCheck("ok","x").detail == "x"` |

### 2.11 `test_ai.py` (no DB; usage/sleep monkeypatched; `_limiters` cleared)
| Test | Pinned behavior & assertions |
|---|---|
| `test_complete_falls_back_when_the_first_provider_is_rate_limited` | groq answers HTTP 429 → next provider (gemini) used: `result.text == "hello from gemini"`, `result.provider == "gemini"`, exactly **2** HTTP calls |
| `test_sensitive_requests_never_reach_providers_that_may_train` | `sensitive=True` + provider with `no_training=False` → `AIUnavailableError` matching `"no-training"`; **no HTTP call at all** |
| `test_no_configured_provider_raises_so_callers_can_use_templates` | `providers=[]` → `AIUnavailableError` |
| `test_server_errors_are_retried_once_then_fall_through` | HTTP 503 every time: exactly **2 attempts** (one retry per provider), then `AIUnavailableError` |
| `test_daily_cap_skips_a_provider` | `remaining()==0` → provider skipped, no HTTP call, `AIUnavailableError` matching `"cap"` |
| `test_parse_json_object_accepts_fences_and_surrounding_prose` | `'```json\n{"a": 1}\n```' → {"a":1}`; `'Sure! Here it is: {"a": 2} Hope that helps.' → {"a":2}`; `"no json here"` → `ValueError` |
| `test_complete_json_retries_once_on_malformed_output` | First answer `"not json"`, second valid → parsed into the Pydantic shape (`unsupported_claims == ["10 years of Go"]`) |
| `test_complete_json_gives_up_after_two_bad_answers` | Always `{"wrong": true}` (valid JSON, wrong shape) → `AIUnavailableError` matching `"valid JSON"` |
| `test_strip_html_gives_plain_text` | Tags removed, text content kept (`Python`, `Docker` present); `strip_html(None) == ""` |
| `test_template_draft_only_uses_profile_facts` | `template_draft("Backend Engineer","Acme",DESCRIPTION,PROFILE)`: `generated_by == "template"`; cover letter contains `"Backend Engineer role at Acme"`, `"Python, FastAPI, PostgreSQL"` (only skills present in the job text, joined `", "`), `"Shop Sys"` and `"https://example.com/shop"` (project name + URL); `"Rust"` absent (profile skill not in job text); letter `rstrip().endswith("Ada Example")`; answers contains `"relevant_experience"`; `warnings == []` |
| `test_template_draft_warns_about_missing_profile_facts_and_does_not_invent` | Empty profile + no company/description: letter starts `"Dear Hiring Team,"`; word `years` absent (never invents experience); **exactly 3** warnings; `answers == {}` |
| `test_generate_draft_uses_the_template_when_ai_is_unavailable` | `complete` raises `AIUnavailableError` → draft still produced with `generated_by == "template"` |
| `test_generate_draft_flags_unsupported_claims_from_ai` | AI text + validator reporting `unsupported_claims=["10 years of Go"]` → `generated_by == "groq:m"` (format `"{provider}:{model}"`); a warning contains `"10 years of Go"`; answers still come from the template (`relevant_experience` present) |

### 2.12 `test_cv.py` (no DB)
CV_TEXT used:
```
JANE EXAMPLE
Backend engineer
jane@example.com | +1 (555) 123-4567

Skills: Python, FastAPI, PostgreSQL, Docker, React, C++, Node.js and Kubernetes.
Built a Next.js dashboard and a Rust CLI. Worked with AWS and Terraform.
```
| Test | Pinned behavior & assertions |
|---|---|
| `test_file_kind_comes_from_content_not_the_name` | `detect_kind(b"%PDF-1.7 …") → "pdf"`; docx zip → `"docx"`; `"plain words"` → `"text"`; PNG magic bytes → `CvError` |
| `test_text_files_are_decoded` | UTF-8 decode (`"Résumé of Jane"`) |
| `test_docx_text_is_extracted_with_line_breaks` | Text contains `Backend engineer` and `Kubernetes`; no `<w:` XML remains |
| `test_broken_docx_files_give_a_clear_error` | Zip without `word/document.xml` → `CvError` matching `"Word"`; `b"PK\x03\x04 not really a zip"` → `CvError` |
| `test_pdf_text_is_extracted` | Handcrafted PDF yields `Backend engineer` and `FastAPI` |
| `test_garbage_pdfs_give_a_clear_error` | `%PDF-1.4 this is not a real pdf at all` → `CvError` |
| `test_suggestions_find_name_and_skills` | `suggest_profile(CV_TEXT).full_name == "Jane Example"`; skills include **Python, FastAPI, PostgreSQL, Docker, React, C++, Node.js, Kubernetes, Next.js, Rust, AWS, Terraform**; `"Java"` NOT in skills (no partial match where "JavaScript" absent); `"Go"` NOT in skills (whole-word matching) |
| `test_name_guess_ignores_headings_and_lines_with_numbers` | `"Curriculum Vitae\nAda Lovelace\nEngineer"` → `"Ada Lovelace"`; `"RESUME\n2020-2024 Experience\nsome text"` → `None` |
| `test_contact_details_are_redacted_before_sharing` | `redact_contact_details`: email gone → `"[email]"`; phone gone (no `"555"`) → `"[phone]"`; skill words like `FastAPI` survive |

### 2.13 `test_integrations.py` (no DB)
| Test | Pinned behavior & assertions |
|---|---|
| `test_gmail_metadata_helpers_read_headers_without_message_bodies` | From a Gmail `metadata`-format message: `_headers(msg)["subject"] == "Application received"`; `_sender(msg) == "recruiter@example.com"` (display name stripped, lowercased); `_internal_date(msg) == 1793800000000` (ms epoch passthrough); `_sent_by_user({"messages":[msg]}, "recruiter@example.com")` True, other address False; `"body" not in _headers(msg)` (metadata-only, never fetches bodies) |
| `test_telegram_alert_formats_only_application_metadata` | `NotificationOutbox(event_type="application_reply", payload={title, company, url})` → `_message` contains `"New Gmail reply for Backend Engineer at Acme"` and the URL; **no `"Subject:"`** (metadata only) |
| `test_gmail_tokens_are_encrypted_and_secret_key_scoped` | `_encrypt("refresh-token")` ≠ plaintext; `_decrypt(encrypted) == "refresh-token"`; encryption bound to `settings.secret_key` |

### 2.14 `test_companies_api.py` (no DB; FakeSession + overrides)
| Test | Pinned behavior & assertions |
|---|---|
| `test_company_setup_requires_login_and_supports_add_and_list` | `GET /companies` unauthenticated → **401**; with admin overrides: `POST /companies {"name":"Acme","ats_type":"greenhouse","ats_slug":"acme","website":"https://acme.example"}` → **201**, body `ats_slug == "acme"`; `GET /companies` → **200**, first item `name == "Acme"` |

---

## 3. Scorer equivalence contract (`test_scorer_equivalence.py` + `reference_scorer.py`)

### 3.1 What is asserted
The fast, signals-based scorer (`app.services.job_scorer`) must produce the **same `(score, reasons)` tuple**
as the frozen regex-over-full-description oracle (`reference_scorer.score_job`) for randomized inputs.
`reasons` lists must be element-wise equal (tuple equality ⇒ same order, same strings).

The oracle is *behavioral*, not a data table: the Rust port must implement the algorithm below and can
then generate its own randomized vectors. (The Python test uses `random.Random(seed)` for seeds 0..5,
120 job+profile pairs each; replicating Python's Mersenne-Twister stream in Rust is **not** required —
what matters is that both implementations agree on arbitrary pairs. The phrase/title/location/skill
pools below are the domain the equivalence was checked over.)

Seeded generation procedure (for reproducibility):
- `rng = random.Random(seed)`, seeds `range(6)`; per seed 120 iterations of:
  `job = random_job(rng)`, save `rng.getstate()`, build slow-profile, restore state, build fast-profile
  (⇒ the two profiles are always identical).
- 2 equivalent calls per pair:
  1. **full text**: `fast.score_job(job, profile) == slow.score_job(job, profile)`
  2. **stored signals**: `signals = json.loads(json.dumps(fast.extract_signals(title, location_text, description)))`
     (round-tripped through JSON like the DB does); score `{**job_minus_description, "signals": signals}`
     and assert the same `(score, reasons)`.

### 3.2 Vector pools (verbatim)
```python
PHRASES = [
    "We are a remote-first company.",
    "Only applicants located in the United States will be considered.",
    "Candidates must be based in Germany.",
    "This role is Europe only.",
    "Kenya only.",
    "Must be authorized to work in the United States.",
    "UK work authorization is required.",
    "Right to work in Canada.",
    "Please overlap with Pacific time zones (PST).",
    "Working hours: 9-5 CET.",
    "Timezone: UTC+3 preferred.",
    "We value EAT working hours and async work.",
    "Business hours overlap with GMT+1.",
    "You will build services in Python, Docker and Kubernetes on AWS.",
    "Experience with PostgreSQL and FastAPI is a plus.",
    "Our stack: Rust, Kafka, React Native and Node.js.",
    "Great benefits and a distributed team.",
]
TITLES = ["Backend Engineer", "Senior Backend Engineer", "Full-Stack Developer", "Frontend Engineer",
          "DevOps Engineer", "Staff Software Engineer", "Account Executive", "Data Analyst",
          "Lead QA Engineer", "Product Designer"]
LOCATIONS = ["Remote", "Remote - US", "Worldwide", "", "Berlin", "Anywhere"]
SKILL_POOL = ["python", "docker", "kubernetes", "postgresql", "fastapi", "aws", "rust", "kafka",
              "node.js", "react native"]

# random_job(rng):
description = "<p>" + " ".join(rng.sample(PHRASES, rng.randint(0, 6))) + "</p>"
{"title": choice(TITLES), "description": description, "location_text": choice(LOCATIONS),
 "seniority": choice([None, None, "senior", "mid"]),
 "skills": sample(["python","react","aws","docker","sql","go"], randint(0, 3))}

# random_profile(rng, module):
Profile(preferred_roles=choice([[], ["backend","full-stack"], ["devops"], ["backend","qa","data"]]),
        custom_title_keywords=choice([[], [], ["designer"]]),
        tech_stack=set(sample(SKILL_POOL, randint(0, 5))),
        allowed_seniority=set(sample(["senior","staff","lead"], randint(0, 3))),
        country=choice([None, "Kenya", "United States", "Germany"]),
        timezones=set(sample(["EAT","UTC+3","CET","PST"], randint(0, 2))),
        work_authorizations=set(sample(["Kenya","United States","Canada","UK"], randint(0, 2))))
```

### 3.3 The oracle algorithm (`reference_scorer.py`, frozen pre-signals scorer)
Profiles (both modules must agree on these fields & defaults):
`preferred_roles=["backend","full-stack"]`, `custom_title_keywords=[]`,
`tech_stack={"python","fastapi","postgresql","typescript","react"}`, `years_experience=4`,
`remote_only=True`, `allowed_seniority=set()`, `country=None`, `timezones=set()`, `work_authorizations=set()`.

Text under test = `f"{title}\n{location}\n{description}"` where
`location = job.location or job.location_text or ""` (dict jobs carry `location_text`; parser objects `location`).
Field access works on both Mappings and objects.

**Stage one — eligibility.** Any triggered reason ⇒ `(0, reasons)` and stage two is skipped.

1. **Role match**: `matches_roles(title, preferred_roles, custom_title_keywords)` (from `app.services.roles`,
   the catalog pinned by test_roles.py). Failure ⇒ reason
   `"excluded: title does not match your selected role types"`.
2. **Seniority**: title levels = casefolded `\b(senior|staff|principal|lead)\b` matches; add
   `job.seniority` if it casefolds to one of `senior|staff|principal|lead`. Normalize sets
   (whitespace-collapse + casefold). Disallowed = title_levels − allowed_seniority; if non-empty ⇒ reason
   `"excluded: seniority not allowed (" + ", ".join(sorted(disallowed_levels)) + ")"`.
3. **Country** (only when `profile.country` set): collect capture groups from
   `_COUNTRY_LIMIT_RE` and `_COUNTRY_SUFFIX_RE` over the combined text. If any clause found and
   `profile.country` is not contained in the joined clauses (word-bounded, case-insensitive, whitespace-normalized
   `(?<!\w)value(?!\w)` match) ⇒ reason
   `"excluded: country restriction does not include your country"`.
   - `_COUNTRY_LIMIT_RE` (case-insensitive) matches:
     `only (applicants|candidates|employees|residents) [located|based|residing] [in|from] <clause>`
     `(applicants|candidates|employees) [must be] [located|based|resident|residing] in <clause>`
     `[must be] [located|based|resident|reside] in <clause>` — clause = `[^.;\n]+`
   - `_COUNTRY_SUFFIX_RE` matches `<X> only` where X is `[A-Z]{2,3}` (case-sensitive 2–3 uppercase) or one of:
     `United States, United Kingdom, South Africa, New Zealand, European Union, Europe, Canada, Australia,
     India, Ireland, Nigeria, Kenya, Singapore, Japan, Brazil, Mexico, France, Germany, Spain, Portugal,
     Netherlands`.
4. **Timezone** (only when `profile.timezones` set): for each `_TIMEZONE_LIMIT_RE` clause
   (`time[zones?|timezone|working hours|business hours|overlap with]`-led, followed by `[^.;\n]{0,50}`):
   mentioned = casefolded `_TIMEZONE_RE` matches (`UTC|GMT [+-] digits` patterns and abbreviations
   PST PDT MST MDT CST CDT EST EDT AKST AKDT HST GMT UTC BST CET CEST EET EEST IST JST WAT CAT EAT SAST
   AEST AEDT NZST NZDT) **plus** any configured zone found word-bounded in the clause (case-insensitive).
   If mentioned ∩ configured == ∅ ⇒ reason
   `"excluded: timezone restriction does not match your timezones"` and stop at the first bad clause.
5. **Work authorization** (only when `profile.work_authorizations` set): for each `_AUTH_LIMIT_RE` match —
   `authorized to work in <clause>`, `work authorization for|in <clause>`, `right to work in <clause>`, or
   `<Country> work authorization|work eligibility is|is required|needed|mandatory` (countries as in the list
   above plus USA/US/UK) — take the first non-empty group; if it doesn't word-boundedly match any configured
   value ⇒ reason `"excluded: work-authorization requirement is not in your profile"`, stop at first.

**Stage two — score** (only if eligible):
- `title`, `description`, `location` lowercased; `remote = bool(job.remote)`; `skills = {s.lower() for s in job.skills}`.
- role match ⇒ `+35`, reason `"role match"`.
- `overlap = sorted(profile.tech_stack & skills)`; if non-empty ⇒ `+ min(30, 10 * len(overlap))`, reason
  `f"tech overlap: {', '.join(overlap)}"`.
- `remote_only` and (`remote` or `"remote" in location`) ⇒ `+15`, reason `"remote-friendly"`.
- every sorted profile skill mentioned as a substring of the description ⇒ `+ min(10, 2 * count)` (no reason).
- clamp to `[0, 100]`.

### 3.4 The fast scorer's additional pinned contracts (same file)
| Test | Assertion |
|---|---|
| `test_jobs_without_signals_or_text_are_scored_on_title_rules_only` | Row `{title:"Backend Engineer", description:None, location_text:"Remote", seniority:None, skills:[], signals:None}` with a profile that has country/timezones/work_authorizations set → `score > 0` and `"role match"` in reasons (stage-one geo checks are silently skipped when neither text nor signals exist; title/role/seniority rules still apply) |
| `test_outdated_signals_are_ignored_and_recomputed_from_the_text` | `signals={"v": 0, "country": []}` (version older than current) must be ignored; description `"Only applicants located in Germany."` + profile(country="Kenya") → score **0** (recomputed from text) |
| `test_signals_are_small_and_json_safe` | For a description containing all 17 phrases ×5: `len(json.dumps(signals)) < 6000` bytes; `signals["v"] == SIGNALS_VERSION` (== 1); `"python" in signals["terms"]`. Signal dict keys exercised: `v`, `country`, `tz`, `auth`, `terms` (see perf test §7 which writes `{"v": 1, "country": [], "tz": [], "auth": [], "terms": []}`) |
| `test_profile_fingerprint_changes_only_when_scoring_inputs_change` | `Profile(country="Kenya", tech_stack={"python"}).fingerprint()`: equal for an identical profile; different when `country` changes; different when `tech_stack` changes (used as the score-cache key) |

---

## 4. Fixtures (`api/tests/fixtures/`) — site, structure, consumer

| Fixture | Site / provider | Structure & pinned markers | Consumed by |
|---|---|---|---|
| `greenhouse_jobs.json` | Greenhouse ATS API | Root `{"jobs": [...], "meta": {"total": 1}}`. Record keys: `id` (int 481203), `title` ("Backend Engineer"), `updated_at` ISO, `location.name` ("Remote - United States"), `absolute_url` (`https://boards.greenhouse.io/acme/jobs/481203`), `content` (HTML `<p>Build services with Python.</p>`), `departments[].name`, `offices[]` | `test_collectors_normalize_saved_response_fixtures` (GreenhouseCollector) |
| `lever_jobs.json` | Lever ATS API | Bare JSON **list**. Record keys: `id` ("lever-posting-123"), `text` (title "Full Stack Developer"), `categories.commitment/department/location/team`, `hostedUrl`, `applyUrl` (`…/apply`), `description` (HTML), `descriptionPlain`, `createdAt` (epoch **ms**) | same (LeverCollector) |
| `ashby_jobs.json` | Ashby ATS API | Root `{"jobs": [...]}`. Record keys: `id` ("ashby-posting-456"), `title` ("Senior Backend Engineer"), `location` ("Remote - North America"), `secondaryLocations`, `department`, `team`, `employmentType` ("FullTime"), `isRemote` (true), `descriptionHtml`, `descriptionPlain`, `publishedAt` ISO, `jobUrl`, `applyUrl` (`…/application`), `compensation.compensationTierSummary` ("$120K - $160K") | same (AshbyCollector) |
| `commoncrawl_collinfo.json` | Common Crawl index list | List of 2 collections: `CC-MAIN-2026-30` (July 2026, first entry) and `CC-MAIN-2026-26`; each `{id, name, "cdx-api": URL}` | `test_common_crawl_parsers_use_saved_fixtures` → `parse_collinfo` returns the **2026-30** cdx URL; empty list raises `DiscoveryError` |
| `commoncrawl_cdx.ndjson` | Common Crawl CDX API | 10 NDJSON lines: 7 `{"url": …}` job-board URLs (3 lever incl. `/apply` variant, blank line, 2 greenhouse embed URLs, 1 `job-boards.greenhouse.io/Gadget-Inc`, 1 ashby), plus one non-JSON line and one JSON line without `url` — parsers must skip them | same test → `parse_cdx_lines` == 7 URLs; `extract_candidates` == the 5 (ats, slug) pairs |
| `remotiko_listing.html` | Remotiko (aggregator) | `<div class="job-listing"><h3><a href="/job/backend-engineer/">Backend Engineer</a></h3>` + pagination markers `<a href="/job-listings/?remotiko_region=africa_inclusive&amp;paged=2">2</a>` and `… >Next →</a>` | `test_public_board_parsers_read_saved_fixtures` → `parse_remotiko_listing` == `[("/job/backend-engineer/", "Backend Engineer")]`, `has_next_page is True`. Uses the **`africa_inclusive`** region filter and `paged=N` pagination |
| `remotiko_job.html` | Remotiko detail page | `<title>`, `<meta name="description" content="Build backend services.">`, `<h1>Backend Engineer</h1>`, **two** "Apply now" links: `https://jobs.lever.co/other/related-role` (noise) and `https://boards.greenhouse.io/acme/jobs/42` (ATS) | same → `parse_remotiko_job` returns title + the **ATS** apply URL (greenhouse wins over the unrelated lever link) + description from meta |
| `trulyremotework_corpus.md` | TrulyRemoteWork corpus listing | Markdown: `## Backend Engineer at Acme` with `- Category: Engineering`, `- Location: Worldwide (no restrictions)`, `- URL: …` — plus a **Marketing Manager** entry that must be filtered out (non-tech) | same → `parse_trulyremotework_corpus` yields only the backend-engineer URL |
| `trulyremotework_job.md` | TrulyRemoteWork detail | Markdown with labeled fields: `# Backend Engineer`; `**Company:** [Acme](…)`, `**Location:** Worldwide (Fully Remote)`, `**Type:** Full-time`, `**Category:**`, `**Posted:**`, `**Page:**`, **`**Apply:** https://jobs.ashbyhq.com/acme/42`** (Ashby apply link), `**Tags:** Python, TypeScript, Engineering`, `## Summary`, `## Description` | same → `parse_trulyremotework_job`: `apply_url == "https://jobs.ashbyhq.com/acme/42"`, `title == "Backend Engineer"` |
| `dynamitejobs_development.xml` | Dynamite Jobs sitemap | `<urlset>` with `<loc>` entries: `/category/remote-development-jobs`, `/company/acme/remote-job/backend-engineer`, `/skill/remote-python-jobs` | same → `parse_dynamitejobs_sitemap` keeps only the `/company/…/remote-job/…` URL |
| `dynamitejobs_job.html` | Dynamite Jobs detail | `<meta property="og:title" content="Backend Engineer">`, `<meta property="og:description" content="Build backend services.">`, `<h1>` | same → `parse_dynamitejobs_detail`: title + description from OG tags |

No fixture embeds a literal `africa_inclusive` *tag on a job*; it appears only as a Remotiko listing
region filter in the pagination URL. No fixture contains salary data except Ashby's
`compensationTierSummary`. Africa-inclusive semantics are otherwise untested (see §9).

---

## 5. Free-tier budget / quota tests (`test_integration_postgres.py`, Postgres-only)

### 5.1 `test_usage_budgets_count_per_day_month_and_total`
Uses the usage service directly with **explicit dates** (no timezone semantics pinned — dates are plain
`date` objects; `today = date(2026, 10, 31)`):
```
record_usage(db, "serpapi", 3, today)        # 2026-10-31
record_usage(db, "serpapi", 2, today)        # same day
record_usage(db, "serpapi", 5, today - 5d)   # 2026-10-26, same month
record_usage(db, "serpapi", 7, today - 40d)  # 2026-09-21, older month
get_usage(db, "serpapi", today) → (day, month, total) == (5, 10, 17)
remaining(db, "serpapi", Budget(monthly=250), today)        == 240   # cap − month usage
remaining(db, "serpapi", Budget(daily=20, monthly=12), today) == 2    # min(daily_rem 15, monthly_rem 2)
remaining(db, "serpapi", Budget(daily=20, total=17), today)   == 0    # total budget exactly exhausted
remaining(db, "other",  Budget(daily=4), today)              == 4    # per-provider isolation
remaining(db, "serpapi", Budget(), today)                    > 1_000_000  # no cap ⇒ effectively unbounded
```
Semantics: `day` = sum for that exact date; `month` = calendar-month sum (Oct 26 counts toward October,
Sep 21 does not); `total` = all-time sum. `remaining = min over configured buckets of (cap − used)`, ≥ 0.

### 5.2 `test_serpapi_monthly_budget_is_reserved_atomically`
```
reserve_request(db, "serpapi", Budget(monthly=3)) → truthy 3×, then falsy on the 4th
get_usage(db, "serpapi").month == 3   # reservation increments usage immediately
```

### 5.3 `test_search_source_stops_when_the_free_budget_is_used_up`
`SearchSource(provider, Budget(monthly=3), queries=["q0"…"q9"], max_queries=5)` where the provider raises
`QuotaExhaustedError("SerpApi rate limit or quota reached (HTTP 429)")` on its 2nd call:
```
first fetch_urls()  → provider saw exactly ["q0","q1"]; urls == ["https://jobs.lever.co/slug1/1"]
                      get_usage(db, "serpapi").day == 2   # FAILED attempts count too
                      source.errors[0] contains "429"
second SearchSource (same provider, same budget):
                      provider.queries == ["q2"]   # only 1 request of the monthly 3 remained
third fetch_urls()  → == [] and source.errors[-1] contains "budget used up"  # no request at all
```
Pinned semantics: budget is consumed per search request (including ones that then hit a provider 429);
once the monthly budget is used up, zero further requests are made and the error message contains
`"budget used up"`; `max_queries` caps queries per run.

### 5.4 AI caps (`test_ai.py`)
Provider factory uses `daily_cap=100`; `remaining()==0` ⇒ provider skipped with `AIUnavailableError`
matching `"cap"`. Per-minute limiter exists (`ai_client._limiters`), but no numeric rate assertion.

---

## 6. Auth & session contract (`test_accounts_postgres.py`, Postgres-only; plus §2.3/§2.5)

All against `raw_client` (real auth, only `get_db` swapped). `CLIENT = {"X-OpenHunt-Client": "web"}`.

### 6.1 Signup / login
| Test | Exact contract |
|---|---|
| `test_first_signup_is_not_admin_gets_a_session_and_an_empty_profile` | `POST /auth/signup` → **201**; body keys: `user.email == "ada@example.com"`, `user.is_admin is False`, `user.onboarding_completed is False`, **`expires_in == 900`**; `set-cookie` header (lowercased) contains `httponly` and `samesite=strict`; `GET /auth/me` with Bearer → email; `GET /profile` → `target_roles == []`; stored `password_hash` starts with `$argon2id$` |
| `test_second_user_is_not_admin_and_emails_are_case_insensitive` | Second signup (grace@example.com) → `is_admin False`; duplicate `ADA@example.com` → **409** (case-insensitive uniqueness) |
| `test_invalid_signups_are_rejected` | `("not-an-email")` → **422**; `("a@example.com","short")` → **422**; `("a@example.com","password123")` → **422** |
| `test_login_errors_do_not_reveal_which_part_was_wrong` | Wrong password → **401**; unknown email → **401**; **both bodies byte-equal** (generic message; source string: `"Invalid email or password, or the account is temporarily locked."`); correct login with `ADA@example.com` (case-insensitive) → **200** |
| `test_repeated_failures_lock_the_account_for_a_while` | **5** failed logins ⇒ next correct-password login is **401** (locked); after `locked_until` moved to the past (`update users set locked_until = now() - interval '1 minute'`), the same login → **200** |
| `test_legacy_scrypt_hash_is_upgraded_on_login` | After replacing `password_hash` with `scrypt$…` legacy hash, a successful login returns 200 **and** the stored hash is upgraded to `$argon2id$` |
| `test_signups_can_be_closed` | `settings.signup_enabled=False` → signup **403** (source message: `"Sign-ups are closed on this server."`) |
| `test_invite_list_does_not_grant_admin_privileges` | `allowed_signup_emails="ben@example.com, friend@example.com"`: `stranger@example.com` → **403**; `friend@example.com` → 201, `is_admin False`; `Ben@Example.com` (case-insensitive allowlist hit) → 201, `is_admin False` |

### 6.2 Sessions / refresh rotation (cookie `openhunt_refresh`)
| Test | Exact contract |
|---|---|
| `test_refresh_requires_the_client_header_and_rotates_the_token` | `POST /auth/refresh` **without** `X-OpenHunt-Client` → **403**; with header → **200**, cookie value **changed** (rotation), new access token works on `/auth/me` |
| `test_racing_refresh_is_tolerated_but_late_reuse_ends_the_session` | Rotation: old→new (cookie1). Presenting the **stale** token → 401 but session survives (newest still refreshes → 200). Then all `revoked_at` timestamps are moved to 1 hour in the past; presenting the stale token → 401 **and** presenting the *newest* token afterwards → **401 too** (whole token family revoked — theft detection). Pinned window: reuse tolerated when `revoked_at` is fresh, family-revoked when older than the grace window; source constant `REUSE_GRACE_SECONDS = 10` (test only pins `< 1 hour`) |
| `test_logout_revokes_the_session` | `POST /auth/logout` with client header → **204**; the old cookie can no longer refresh (**401**) |
| `test_logout_everywhere_also_kills_unexpired_access_tokens` | `POST /auth/logout-all` → **204**; the previously valid access token now gets **401** on `/auth/me` (token_version bump) |
| `test_change_password_invalidates_every_other_session` | Wrong current password → **403**; correct → **200**; old access token → 401; new access token → 200; old refresh cookie → 401; old password can't log in (**401**), new password can (**200**) |
| `test_deleting_an_account_removes_all_of_its_data` | `DELETE /auth/account` with wrong password → **403**; correct password → **204**. Tables `users, profile, applications, cv_documents, refresh_tokens` all count **0** afterwards; `jobs` still counts **1** (shared company/job data survives) |
| `test_onboarding_flag_is_saved` | `POST /auth/onboarding/complete` → response `onboarding_completed is True`; `GET /auth/me` reflects it |

### 6.3 Multi-user privacy & authorization
| Test | Exact contract |
|---|---|
| `test_users_never_see_each_others_applications_profiles_or_drafts` | Same shared job, two users: A sets status applied + creates draft; A sees `status == "applied"`, B sees `"new"`; B's `/profile` → `full_name is None`; B's `GET /jobs/{id}/draft` → **404**; `/stats` A `{"applied": 1}`, B `{"applied": 0}`; B setting `skipped` does **not** change A's view |
| `test_only_admins_change_the_shared_company_list` | member `POST /companies` → **403**; admin → **201**; member `GET /companies` → **200** (read allowed for all) |
| `test_data_endpoints_require_a_valid_session` | Unauthenticated `GET` of `/jobs`, `/profile`, `/profile/cv`, `/stats`, `/roles`, `/discovery`, `/auth/me` → all **401** |
| `test_job_scores_follow_each_users_role_choices` | Empty `target_roles` ⇒ every tech role (DevOps job scores > 0 for the broad user); `target_roles=["backend"]` ⇒ DevOps job scores **0** for the narrow user; sales job scores 0 for both; `GET /roles` returns `[{"key": …}]` including at least `{backend, devops, data, design, product}` |
| `test_free_text_roles_from_older_profiles_become_keywords` | `PUT /profile {"target_roles": ["Backend","wizard"], "custom_title_keywords": ["recruiter"]}` → saved `target_roles == ["backend"]` (normalized to family keys) and sorted `custom_title_keywords == ["recruiter","wizard"]` (unknown word moved to keywords) |

### 6.4 CV endpoints (same file)
| Test | Exact contract |
|---|---|
| `test_cv_upload_download_replace_and_delete` | `GET /profile/cv` before upload → JSON `null`. `PUT /profile/cv` with header `X-Filename: My%20CV%20(final).docx` (URL-encoded) + docx bytes → **200**; response `filename == "My CV _final_.docx"` (**percent-decoded, parens sanitized to underscores**); `suggestions.full_name == "Jane Example"`; `suggestions.skills ⊇ {Python, FastAPI, PostgreSQL, Docker}`. `GET /profile/cv/download` → 200, bytes **exactly** equal to the upload, headers `x-content-type-options: nosniff` and `content-disposition` contains `attachment`; other user's download → **404**. Replacing with `cv2.txt` keeps `cv_documents` row count **1** and updates filename. `DELETE /profile/cv` → **204**; then GET → `null` |
| `test_cv_uploads_are_validated` | `X-Filename: cv.pdf`; empty body → **422**; PNG magic bytes → **422**; `%PDF-1.4 definitely not a pdf` (bad content) → **422**; `b"too short"` → **422**; with `cv_max_bytes=1000`, 2000 bytes → **413**; the no-auth-header PUT → **401** |
| `test_cv_text_reaches_the_ai_prompt_without_contact_details` | Upload CV then `POST /jobs/{id}/draft` (AI path monkeypatched): `draft["generated_by"] == "groq:m"`; the prompt contains `"FastAPI"` but **not** `"jane@example.com"`; the AI call received `sensitive=True` |

### 6.5 CLI (`test_set_credentials_*`)
| Test | Exact contract |
|---|---|
| `test_set_credentials_creates_then_resets_a_user` | `cli.set_credentials("owner@example.com", PASSWORD, make_admin=True)` returns `"created"`; login works and `user.is_admin is True`. After locking (`failed_login_attempts=4`, `locked_until=+1h`), `cli.set_credentials("OWNER@example.com", "a-brand-new-password", make_admin=False)` returns `"password reset"` (case-insensitive lookup); old session → 401; old password → 401; new password → 200 |
| `test_set_credentials_rejects_weak_passwords` | `cli.set_credentials(…, "short", …)` raises `AuthError` |

### 6.6 Legacy data migration (`test_upgrade_keeps_the_old_single_user_data`, Postgres-only)
Downgrade to `0004_discovery_and_usage`, insert old-schema rows
(`users(id=1, username='Admin', password_hash='scrypt$00$00')`, `profile(id=1, skills=ARRAY['python'], …,
preferences='{"country": "Kenya"}')`, `companies`, `jobs`, `applications(job_id=1, status='applied')`),
then `upgrade head`:
- user row becomes `(id=1, email="admin@legacy.invalid", is_admin=True, onboarding_completed=True)`
- `profile.user_id == 1` with `skills == ["python"]`; `applications.user_id == 1`, status preserved
- id sequences moved past explicit ids: inserting a new user without id succeeds (2 users total).

### 6.7 Migration-structure tests
| Test | File | Exact contract |
|---|---|---|
| `test_migrations_downgrade_and_upgrade_cleanly` | integration | `alembic downgrade 0003_unmatched_board_jobs` ⇒ tables `api_usage` and `discovery_candidates` gone from `information_schema`; `upgrade head` restores |
| `test_migration_0007_adds_and_removes_the_signals_column` | perf | `downgrade 0006_gmail_tracking` ⇒ `jobs.signals` column gone; `upgrade head` ⇒ present |
| `test_startup_skips_migrations_when_current_and_runs_them_when_behind` | perf | `startup.main()` returns 0 and runs **no** subprocess when HEAD-file content == current head (`0007_job_signals`); after downgrading, `main()` returns 0 and runs exactly one subprocess with trailing args `["alembic","upgrade","head"]` |

---

## 7. Performance expectations (`test_performance_postgres.py`, Postgres-only)

**There are no query-count assertions anywhere in the suite.** The pinned "performance" contracts are
payload-size, paging, header, and cache-invalidation behaviors on `GET /jobs`:

| Test | Exact contract |
|---|---|
| `test_list_never_contains_descriptions_and_is_paged_with_totals` | 60 Backend Engineer + 5 Account Executive jobs, each with a ~10 KB description (`"<p>" + "word "*2000 + "</p>"`). `GET /jobs` (default) → **200**, exactly **50** items; `?offset=50` → 10 items; every list item has `description is None`; **response body < 40_000 bytes** (comment: 60 × 10 KB would be > 600 KB); headers `X-Total-Count == "60"` and `X-Excluded-Count == "5"`; the 70 ids across both pages contain **60 unique** values (pages never overlap) |
| `test_excluded_jobs_are_hidden_unless_asked_for` | Default list contains only the matching job (`["Backend Engineer"]`); `?include_excluded=true` → 3 items, **first** is the matching one, all following items have `score == 0` (excluded jobs sort after eligible ones) |
| `test_tracked_jobs_are_listed_even_when_excluded_and_without_paging_limits` | 1 shortlisted excluded job + 60 applied jobs; `?tracked=true` → **61** items (tracked jobs bypass both exclusion and the 50-item page cap — page limit becomes 500), titles `{Backend Engineer, Account Executive}`, and no item has `status == "new"` |
| `test_detail_has_the_description_and_matches_the_list_score` | `GET /jobs/{id}` includes the full `description` (`"Germany" in detail["description"]`); list and detail agree: `score == 0` in both and `score_reasons` lists are equal |
| `test_scores_follow_profile_changes_and_stored_signals_changes` | With stored signals: no country in profile → score > 0; after `PUT /profile {"skills":[],"country":"Kenya"}` → default list is `[]` (cached/remembered scores are **not** reused across profile changes) and `include_excluded` shows score 0; after directly updating `jobs.signals` to `'{"v": 1, "country": [], "tz": [], "auth": [], "terms": []}'` → score > 0 again (cache keyed on a hash of the signals JSON) |
| `test_jobs_without_signals_are_ranked_on_title_until_backfilled` | Job without stored signals: listed once (title-only scoring can't see the Germany restriction); `backfill_signals(db) == 1` then `== 0` on second call (idempotent); stored `signals["v"] == 1`; afterwards the job is excluded from the default list |
| `test_opening_a_job_without_signals_stores_them` | `GET /jobs/{id}` has the side effect of computing and storing signals: `stored["v"] == 1` and `"python" in stored["terms"]` |
| `test_collectors_store_signals_and_reuse_them_when_the_text_is_unchanged` | `sync_company_jobs` stores signals (v=1, terms contain "python"); re-syncing identical text leaves stored signals **byte-equal** (idempotent); changed text updates `signals["country"]` (non-empty) and adds "rust" to terms |

Implementation context the tests rely on (source-derived): ranking order is
`(-score, -first_seen_at)` — highest score first, newest first within a score tier; default page size 50
(`limit` query param, ge=1 le=500; 500 when `tracked=true`); score cache in `dashboard._SCORE_CACHE`
(cleared by the fixture; key = profile fingerprint + job attributes + md5 of signals JSON; capacity
60 000 with clear-on-overflow).

---

## 8. Draft & profile contract (integration file, Postgres-only)

| Test | Exact contract |
|---|---|
| `test_draft_flow_and_profile_facts` | `GET /jobs/{id}/draft` before any draft → **404**. `PUT /profile` (full_name, summary, projects[{name,description,url}], skills, target_roles, seniority) → 200, response echoes `projects[0].name == "Shop Sys"`. `POST /jobs/{id}/draft?use_ai=false` → **200**, `generated_by == "template"`, cover letter contains `"Ada Example"` and `"Python, FastAPI"`; the job's status becomes `"drafted"`. `PUT /jobs/{id}/draft {"cover_letter": "My own words.", "answers": {"note": "x"}}` → `generated_by == "edited"`; subsequent `GET /jobs/{id}/draft` → `cover_letter == "My own words."`. **Partial profile update:** an older client PUT omitting `full_name`/`projects` must not erase them (both survive) |
| `test_drafting_does_not_downgrade_a_later_status` | Job already `applied` (PATCH `/jobs/{id}/status {"status":"applied"}`) → creating a draft keeps status `"applied"` (draft may only set `drafted` from earlier stages, never downgrade) |
| `test_gmail_message_ids_are_unique_per_account` | Two users may each store an `Email` with the same `gmail_message_id` → both rows exist (count == 2): uniqueness is **(user_id, gmail_message_id)**, not global |
| `test_discovery_status_endpoint` | After `run_discovery` adds one company: `GET /discovery` → `added_total == 1`, `rejected_total == 0`, `recent_candidates[0].ats_slug == "zed"`, `last_run.added == 1`, provider names `{"serpapi","serper","commoncrawl"}` |

## 8b. Discovery service contract (integration file, Postgres-only)

| Test | Exact contract |
|---|---|
| `test_discovery_adds_matching_boards_and_remembers_the_rest` | `run_discovery(db, [source], validator)` with outcomes `ok / no_match / dead / transient`: `report.added == 1`, `added_companies == ["Good Co"]` (display name from slug `good-co`), `rejected == 2`, `deferred == 1`, `already_known == 1`; already-known slugs are not re-validated; persisted candidates: `good-co → status "added"` with a `company_id`, `sales-only → reason "no matching tech roles"`, `gone` remembered, **transient errors are NOT remembered**. Second run re-validates only `flaky` (checked == ["flaky"]) and adds 0. After **31 days** a `no_match` board is re-validated and may convert to `added`; `added` boards are never re-validated |
| `test_discovery_respects_the_validation_limit` | 5 candidate URLs, `max_validations=2` → `report.validated == 2`, `added == 2`, `deferred == 3` |
| `test_search_source_stops_when_the_free_budget_is_used_up` | see §5.3 |

---

## 9. Gaps — implemented behaviors NOT covered by tests (infer intent from Python source)

1. **Exact HTTP error detail strings.** Tests assert status codes almost everywhere, never bodies
   (exception: the two login-failure bodies must be *equal to each other*). Source strings the Rust port
   should mirror for compatibility: `"Enter a valid email address."` (422), password rules (422),
   `"That password is too common. Pick something less guessable."` (422),
   `"The password should not contain your email name."` (422),
   `"An account with this email already exists."` (409), `"Sign-ups are closed on this server."` (403),
   `"This email address is not on the invite list."` (403),
   `"Invalid email or password, or the account is temporarily locked."` (401),
   `"Your session has expired. Please sign in again."` (401),
   `"Your current password is not correct."` (403),
   `"Choose a password you have not used for this account just now."` (422).
2. **Signals extraction internals.** Only round-trip equivalence, the 6 KB size bound, `v == 1`, and
   `terms` contents are pinned. The exact regexes that fill `signals["country"]/["tz"]/["auth"]/["terms"]`
   live in `app/services/job_scorer.py` / `app/services/signals.py` and must be ported to keep the
   equivalence property; the perf test additionally pins that `{"v":1, "country": [], …}` (empty lists)
   means "no restriction".
3. **Refresh reuse grace window** is `REUSE_GRACE_SECONDS = 10` in source; tests only pin "fresh reuse
   tolerated, 1-hour-old reuse revokes the family".
4. **API rate limiting** (`requests_per_minute=20` setting) is untested.
5. **Serper provider request shape** is untested (only SerpApi's `engine=google`, `num=20` params are).
6. **Gmail OAuth flow** (connect/callback endpoints), Gmail sync scheduling, and Telegram *sending*
   are untested — only metadata parsing, message formatting, and token encryption are covered.
7. **`use_ai=true` drafting** is untested (only `use_ai=false` and a monkeypatched AI client).
8. **`/stats` endpoint** beyond `{"applied": n}` (other counters untested).
9. **NormalizedJob fields** `remote_scope`, `employment_type`, `seniority`, `salary_text`, `posted_at`
   parsing from ATS payloads are untested (only source/external_id/url/title/description/location_text/
   raw_payload/tags are asserted); JobDetailRead exposes `employment_type`/`salary_text`.
10. **robots.txt parsing itself** (`can_fetch_url`) is untested — only that fetches call it.
11. **Scheduled collector runs**, `max_jobs_per_run`, `job_fetch_interval_minutes`,
    `discovery_max_queries_per_run`, `commoncrawl_max_urls_per_host` are untested.
12. **CORS, `web_app_url`, cookie `Secure` in production**, `documents`/`events`/`tracked_gmail_threads`
    tables (present in the truncate list but never asserted).
13. **Profile storage shape**: modern `PUT /profile` accepts top-level `country`/`timezones`/
    `work_authorizations`/`allowed_seniority`; the legacy DB stores `{"country": "Kenya"}` inside a
    `preferences` JSONB column (migration test) — the mapping between them is untested.
14. **Job creation from URL detection** (`detect_ats_from_url` feeding company creation) is unit-tested
    but no endpoint test creates jobs through it.
15. **Africa-inclusive tagging of jobs** beyond the Remotiko listing filter marker is untested.
16. **Pagination of `/companies`**, ordering of `GET /companies` results, and company deletion are untested.
