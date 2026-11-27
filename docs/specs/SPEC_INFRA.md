# SPEC_INFRA — openHunt API infrastructure / security / configuration specification

Reference for the Rust (axum/tokio) rewrite so it deploys and behaves identically on a Render
**free** web service (0.1 CPU, 512 MB RAM, container spins down when idle, `PORT` env var is
injected, health check path `/health`).

Everything below was extracted from the Python codebase at repo root `openHunt/`
(`api/app/…`, `worker/`, `api/Dockerfile`, `render.yaml`, `docker-compose.yml`). Exact numbers,
strings, and URLs are quoted verbatim — do not "improve" them unless explicitly marked
PORT NOTE.

---

## 1. AUTH / CRYPTO EXACTNESS

### 1.1 JWT access tokens

* Library semantics to reproduce: PyJWT 2.10.1, `HS256` (HMAC-SHA256) only.
* Signing key: the raw value of `SECRET_KEY` (`settings.secret_key`), used as-is (no
  base64/PEM handling).
* Issuance (`create_access_token(subject, token_version=0, expires_delta=None)`):
  * `now = now UTC`; `exp = now + expires_delta` or `now + ACCESS_TOKEN_EXPIRE_MINUTES` minutes
    (default **15 min = 900 s**).
  * Payload claims, exact keys:
    * `sub` — the user id as a **string** (`str(user.id)`; JSON type string).
    * `ver` — integer `token_version` (JWT payload number; must equal `users.token_version`).
    * `typ` — literal `"access"`.
    * `iat` — `now` (PyJWT serializes datetimes as **epoch-seconds integers**, UTC).
    * `exp` — expiry (epoch-seconds integer).
    * `jti` — `uuid.uuid4().hex` (32 lowercase hex chars, random per token).
* Verification (`decode_access_token`):
  * `algorithms=["HS256"]` (rejects tokens signed with any other alg).
  * `options={"require": ["exp", "sub", "typ"]}` — missing any of these → invalid.
  * Default claim validation: `exp` signature must be valid and `exp` must be in the future
    (PyJWT checks exp/iat/nbf signatures when present; `iat` is not freshness-checked beyond
    signature).
  * After decode, `typ` must equal `"access"`; otherwise raise invalid-token.
* Bearer extraction (`get_current_user`): `Authorization: Bearer <token>`; missing header →
  `401` with body detail `"Valid bearer token required"` and header
  `WWW-Authenticate: Bearer`. Then: `sub` parsed as `int` (user id), `ver` parsed as int with
  default 0. Load user by id; reject unless user exists, `is_active = true`, and
  `user.token_version == ver` (bumping `token_version` kills all tokens). Admin gate
  (`require_admin`): `is_admin` else `403 "Admin access required"`.
* Token TTL config: `ACCESS_TOKEN_EXPIRE_MINUTES` (int, default 15).

### 1.2 Refresh tokens

* Format: `secrets.token_urlsafe(48)` — **48 random bytes, base64url-encoded, no padding**,
  producing a 64-character string. This raw string is what goes in the cookie.
* Storage: only `sha256(raw.encode("utf-8")).hexdigest()` — **lowercase hex (64 chars)** — is
  persisted (`refresh_tokens.token_hash`). Comparison is by DB lookup on the hex string
  (equality match on the hash column; no HMAC pepper).
* Refresh row also carries `family_id` (UUID string; a new session starts a new family,
  rotation reuses the family) and `expires_at = now + REFRESH_TOKEN_DAYS days`
  (default 30 days = 2,592,000 s).
* Rotation: `/auth/refresh` consumes the raw token, issues a NEW access+refresh pair.
  On failure the cookie is deliberately **not** cleared (two-tab race protection); the client
  signs out via `/auth/logout`.
* Cookie (set on signup/login/refresh/change-password; cleared on logout/logout-all/account
  deletion):
  * name: `openhunt_refresh` (`REFRESH_COOKIE_NAME`)
  * `max_age`: `refresh_token_days * 24 * 3600` (default 2,592,000)
  * `httponly: true`
  * `secure`: **only when `APP_ENV == "production"`** (case-insensitive compare)
  * `samesite: "strict"`
  * `path: "/"`
  * `domain`: unset (host-only cookie)
* Deletion uses `delete_cookie` with the same `httponly/secure/samesite/path` attributes.
* CSRF-adjacent defense: cookie-authenticated endpoints (`/auth/refresh`, `/auth/logout`) and
  others that read the cookie require request header `x-openhunt-client: web` exactly
  (case-insensitive header name, value `web`); otherwise `403 "Missing client header"`.

### 1.3 Password hashing — argon2id

* Library: argon2-cffi 25.1.0 (`PasswordHasher`).
* Parameters — NOT the library defaults:
  * `time_cost = 2` (t=2 passes)
  * `memory_cost = 19456` (KiB ≈ 19 MiB)
  * `parallelism = 1` (p=1)
  * `hash_length` = default (32 bytes)
  * `salt_length` = default (16 bytes)
* Encoded format (argon2-cffi PHC string):
  `$argon2id$v=19$m=19456,t=2,p=1$<salt_b64>$<hash_b64>` (base64 without padding).
* `verify_password(password, hash)`:
  * If hash string starts with `"scrypt$"` → legacy path (below).
  * Else argon2 verify; `VerifyMismatchError` / `VerificationError` / `InvalidHashError` →
    `False` (no panic; invalid hash = "wrong password").
* Rehash policy (`password_needs_rehash`):
  * `"scrypt$"` prefix → `True`.
  * `InvalidHashError` → `True`.
  * Else `check_needs_rehash(hash)` → True when encoded params differ from the current
    parameters above (e.g. hashes made with old 64 MiB/3-pass/4-lane defaults).
  * On successful login: `failed_login_attempts = 0`, `locked_until = NULL`, and if
    rehash-needed, re-hash with current params and persist.
* Legacy scrypt fallback (single-user era hashes): format
  `scrypt$<salt_hex>$<digest_hex>`; `salt = bytes.fromhex(salt_hex)`,
  `expected = bytes.fromhex(digest_hex)`; compute
  `scrypt(password_utf8, salt=salt, n=2**14 /* 16384 */, r=8, p=1)`; compare with
  `hmac.compare_digest(actual, expected)` (constant time). Unparseable → False.
* **Constant-time fake check** `burn_password_check(password)`:
  * A module-global `_dummy_hash` is created lazily, once per process, via
    `PasswordHasher(...).hash("openhunt-dummy-password")` (same argon2 params) and then
    `verify_password(password, _dummy_hash)` is executed and discarded.
  * Semantics: called in `authenticate()` when (a) no user row / inactive user, or (b) the
    account is locked — so unknown-email and locked-account responses take the same argon2
    time as a real verification (timing side channel closed).
  * PORT NOTE: in Rust, keep the cached dummy hash per-process (e.g. `OnceLock`) so the fake
    check costs the same as a real one; argon2 with m=19456 KiB, t=2, p=1 is mandatory, and on
    a 0.1-vCPU host each check is CPU-bound for seconds — do not parallelize checks.

### 1.4 Login lockout

* `MAX_FAILED_LOGINS = 5`, `LOCKOUT_MINUTES = 15`.
* On wrong password: `failed_login_attempts += 1`; when it reaches the max,
  `locked_until = now + 15 min` and the counter resets to 0. Commit and return the generic
  error regardless.
* Generic error for all failures: HTTP `401`, detail
  `"Invalid email or password, or the account is temporarily locked."`
* Locked account (locked_until in the future) → `burn_password_check` then the same generic
  401. Successful login clears attempts and lock.
* Sign-up gating: `SIGNUP_ENABLED` (bool, default true) and `ALLOWED_SIGNUP_EMAILS`
  (comma-separated; compared casefolded after strip; empty set + SIGNUP_ENABLED=false closes
  sign-up; unlisted address → `403 "This email address is not on the invite list."`).
  Duplicate email → `409 "An account with this email already exists."` CLI-created users
  (`set-credentials`) bypass signup rules.

### 1.5 Gmail OAuth secret storage (crypto detail)

* Fernet symmetric encryption: key = `urlsafe_b64( sha256( SECRET_KEY.utf8 ) )`; access and
  refresh tokens from Google are stored encrypted (`gmail_connections.*_token_encrypted`).
* OAuth `state`: `token_urlsafe(32)`; stored as `sha256(state).hexdigest()`; TTL 10 minutes.
* Access-token cache: refresh when `expires_at <= now + 60 s`; Google `expires_in` clamped to
  `max(60, value)`; on 401 the Gmail API call retries once with forced token refresh.
* Changing `SECRET_KEY` invalidates stored Gmail tokens (decrypt error →
  `"Stored Gmail credentials cannot be decrypted; check SECRET_KEY."`).

### 1.6 Response headers (auth-related)

* Every `/auth*` response gets `Cache-Control: no-store` (explicitly on auth responses and
  via middleware for any path starting with `/auth`).

---

## 2. CONFIGURATION

### 2.1 Mechanism

* pydantic-settings `BaseSettings`; **env var name = field name uppercased** (matching is
  case-insensitive, so `secret_key`/`SECRET_KEY` both work). Docker Compose and render.yaml
  use the uppercase names below.
* dotenv: reads `{repo_root}/.env` (three parents up from `app/core/config.py`), encoding
  utf-8, **extra keys ignored** (the repo .env also holds POSTGRES_*, COMPOSE_DATABASE_URL,
  NEXT_PUBLIC_API_URL etc.). A missing .env file is fine (Render has none).
* No defaults for `SECRET_KEY` and `DATABASE_URL` — missing either at boot = crash (fail fast).
* `settings` is a single module-level instance, constructed at import time.

### 2.2 Full table (name / type / default / notes)

| Env var | Type | Default | Notes |
|---|---|---|---|
| `SECRET_KEY` | str | **required** | JWT + Fernet key material. Production validator: `len >= 32` AND `"replace"` not in lowercase value, else boot error `"production SECRET_KEY must be a strong random value"` |
| `DATABASE_URL` | str | **required** | Validator `use_psycopg_driver`: prefix `postgres://` or `postgresql://` is rewritten to `postgresql+psycopg://…` (Neon hands out plain URLs). Rust: accept standard postgres URL, strip the `+psycopg` driver suffix if present |
| `APP_NAME` | str | `openHunt` | FastAPI title |
| `APP_ENV` | str | `development` | `"production"` (case-insensitive) ⇒ `cookie_secure=true`, enables SECRET_KEY validator |
| `API_HOST` | str | `0.0.0.0` | uvicorn bind host (CMD uses this value indirectly via `--host 0.0.0.0` literal) |
| `API_PORT` | int | `8000` | uvicorn port when `PORT` unset |
| `CORS_ORIGINS` | list[str] | `["http://localhost:3000"]` | JSON array syntax in env: `CORS_ORIGINS='["https://…"]'` |
| `ACCESS_TOKEN_EXPIRE_MINUTES` | int | `15` | JWT TTL |
| `JOB_FETCH_INTERVAL_MINUTES` | int | `30` | worker scheduler interval for collectors |
| `MAX_JOBS_PER_RUN` | int | `50` | board collector cap per source per run |
| `REQUEST_TIMEOUT_SECONDS` | int | `20` | robots.txt + public-board HTML fetch timeout |
| `REQUESTS_PER_MINUTE` | int | `20` | global outbound rate limiter |
| `USER_AGENT` | str | `openHunt/0.1 (+https://example.com; contact@example.com)` | all outbound requests |
| `API_TIMEOUT_SECONDS` | int | `20` | ATS APIs, CDX, search providers, AI (×3), Gmail, Telegram |
| `REFRESH_TOKEN_DAYS` | int | `30` | refresh cookie max_age + DB expiry |
| `REFRESH_COOKIE_NAME` | str | `openhunt_refresh` | |
| `MAX_FAILED_LOGINS` | int | `5` | lockout threshold |
| `LOCKOUT_MINUTES` | int | `15` | lockout duration |
| `SIGNUP_ENABLED` | bool | `true` | close sign-up with `false` |
| `ALLOWED_SIGNUP_EMAILS` | str | `""` | comma-separated allowlist; casefolded |
| `CV_MAX_BYTES` | int | `3000000` | CV upload limit (~2.86 MiB) |
| `DISCOVERY_MAX_QUERIES_PER_RUN` | int | `4` | search queries per discovery run |
| `DISCOVERY_MAX_VALIDATIONS_PER_RUN` | int | `15` | board validations per discovery run |
| `SERPAPI_API_KEY` | str | `""` | enables SerpApi source |
| `SERPAPI_MONTHLY_CAP` | int | `250` | monthly budget |
| `SERPER_API_KEY` | str | `""` | enables Serper source |
| `SERPER_DAILY_CAP` | int | `20` | daily budget |
| `SERPER_TOTAL_CAP` | int | `2000` | lifetime budget |
| `COMMONCRAWL_ENABLED` | bool | `true` | enables Common Crawl source |
| `COMMONCRAWL_MAX_URLS_PER_HOST` | int | `500` | CDX `limit` param |
| `GMAIL_CLIENT_ID` | str | `""` | |
| `GMAIL_CLIENT_SECRET` | str | `""` | |
| `GMAIL_REDIRECT_URI` | str | `""` | |
| `WEB_APP_URL` | str | `http://localhost:3000` | frontend URL for links |
| `GMAIL_POLL_INTERVAL_MINUTES` | int | `10` | worker job interval |
| `TELEGRAM_BOT_TOKEN` | str | `""` | |
| `TELEGRAM_CHAT_ID` | str | `""` | |
| `AI_REQUESTS_PER_MINUTE` | int | `10` | per-provider AI rate limit |
| `GROQ_API_KEY` | str | `""` | |
| `GROQ_MODEL` | str | `openai/gpt-oss-120b` | |
| `GROQ_DAILY_CAP` | int | `200` | |
| `GEMINI_API_KEY` | str | `""` | |
| `GEMINI_MODEL` | str | `gemini-2.5-flash-lite` | |
| `GEMINI_DAILY_CAP` | int | `100` | |
| `CLOUDFLARE_API_TOKEN` | str | `""` | needs ACCOUNT_ID too |
| `CLOUDFLARE_ACCOUNT_ID` | str | `""` | |
| `CLOUDFLARE_MODEL` | str | `@cf/meta/llama-3.3-70b-instruct-fp8-fast` | |
| `CLOUDFLARE_DAILY_CAP` | int | `100` | |

### 2.3 Derived properties

* `allowed_signup_email_set`: split `ALLOWED_SIGNUP_EMAILS` on `,`, strip whitespace, drop
  empties, **casefold** each.
* `cookie_secure`: `app_env.lower() == "production"`.
* Production-only model validation: the `SECRET_KEY` check in §2.2. Nothing else is
  production-gated.

### 2.4 render.yaml (deployed env values, for parity)

`APP_NAME=openHunt`, `APP_ENV=production`, `API_HOST=0.0.0.0`, `API_PORT=8000`,
`ACCESS_TOKEN_EXPIRE_MINUTES=15`, `JOB_FETCH_INTERVAL_MINUTES=30`, `MAX_JOBS_PER_RUN=50`,
`REQUEST_TIMEOUT_SECONDS=20`, `REQUESTS_PER_MINUTE=20`, `API_TIMEOUT_SECONDS=20`,
`USER_AGENT=openHunt/0.1 (+https://example.com; contact@example.com)`,
`SERPAPI_MONTHLY_CAP=250`, `GMAIL_POLL_INTERVAL_MINUTES=10`;
synced secrets: `DATABASE_URL`, `SECRET_KEY`, `SERPAPI_API_KEY`, `SERPER_API_KEY`,
`ALLOWED_SIGNUP_EMAILS`, `GMAIL_CLIENT_ID`, `GMAIL_CLIENT_SECRET`, `GMAIL_REDIRECT_URI`,
`WEB_APP_URL`, `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID`. Service type `web`, runtime docker,
`dockerfilePath: ./api/Dockerfile`, `dockerContext: ./api`, `plan: free`,
`healthCheckPath: /health`. (Comment in render.yaml: scheduled collection runs in GitHub
Actions — no worker service on Render.)

---

## 3. AI CLIENT

"AI optional": every caller catches `AIUnavailableError` and degrades to the template path.
The app must run fully without any provider configured.

### 3.1 Providers (in fixed try order)

| name | base_url | creds env | model default | daily cap | no_training |
|---|---|---|---|---|---|
| `groq` | `https://api.groq.com/openai/v1` | `GROQ_API_KEY` | `openai/gpt-oss-120b` | 200 | **true** |
| `cloudflare` | `https://api.cloudflare.com/client/v4/accounts/{CLOUDFLARE_ACCOUNT_ID}/ai/v1` | `CLOUDFLARE_API_TOKEN` + `CLOUDFLARE_ACCOUNT_ID` | `@cf/meta/llama-3.3-70b-instruct-fp8-fast` | 100 | **true** |
| `gemini` | `https://generativelanguage.googleapis.com/v1beta/openai` | `GEMINI_API_KEY` | `gemini-2.5-flash-lite` | 100 | false |

* Usage key per provider: `"ai:{name}"` (e.g. `ai:groq`) in the `api_usage` table.
* `sensitive=true` requests filter candidates to `no_training=true` providers only (CV/email
  content must never hit gemini). If none → `AIUnavailableError("no AI provider is configured
  for this request (sensitive requests need a no-training provider)")`.

### 3.2 Request/response

* `POST {base_url}/chat/completions`, headers `Authorization: Bearer <api_key>`, JSON body:
  `{"model": <model>, "messages": [{"role","content"},…], "max_tokens": int,
  "temperature": float}`.
* Timeout: `API_TIMEOUT_SECONDS * 3` = **60 s** default (single httpx timeout value covering
  connect/read/write/pool).
* Response parse: `choices[0].message.content`; must exist, be a string, and be non-blank
  after `.strip()`; returned value is the stripped string. Malformed/empty → skip provider.
* `AIResult { text, provider, model }` (`generated_by` in drafts is `"{provider}:{model}"`).

### 3.3 Retry / fallback mechanics (exact)

Per candidate provider, up to **2 attempts** (`for attempt in range(2)`):
1. Budget check first: `remaining(db, usage_key, Budget(daily=cap)) <= 0` → record reason
   `"{name}: daily free-tier cap reached"` and move to next provider.
2. Rate limiter `.acquire()` (per-provider limiter, below), then **record usage BEFORE the
   call** (`record_usage` + `db.commit()`); failed attempts still consume quota.
3. HTTP status handling:
   * `429` → `_Skip` ("rate limited (HTTP 429)") — no retry, next provider.
   * `401` / `403` → `_Skip` ("credentials rejected (HTTP xxx)") — next provider.
   * `>= 500` → `_Retry` — attempt 0: sleep **1.5 s**, retry same provider; attempt 1: next
     provider.
   * Other non-2xx → `raise_for_status()` → `httpx.HTTPError` → treated like `_Retry`
     (reason text is the exception type name, e.g. `"{name}: HTTPStatusError"`), same
     sleep-1.5s-once rule.
   * JSON/shape/empty-content problems → `_Skip`.
4. Exhausted everything → `AIUnavailableError("; ".join(reasons))` (semicolon-joined reason
   strings, used verbatim in log messages).

### 3.4 Rate limiter mechanics (exact numbers)

* Per-provider limiter: `RateLimiter(settings.ai_requests_per_minute, min_interval_seconds=0)`
  — default **10 requests / rolling 60 s window, no minimum spacing**. Lazily created per
  provider name, kept for process lifetime (`_limiters` dict).
* RateLimiter algorithm (shared with collectors): sliding-window deque of monotonic
  timestamps; on `acquire()`, drop entries older than 60 s; `wait = max(
  min_interval − (now − last_request), window_wait )` where `window_wait > 0` only when
  `len(timestamps) >= requests_per_minute` (then wait until the oldest entry ages past
  60 s). Sleep the computed wait (outside the lock) and loop until admitted; on admission
  append `now` and set `last_request_at = now`. This is **not** a token bucket — it is a
  sliding window + optional min-spacing limiter. PORT NOTE: replicate the semantics (max N
  starts in any 60 s window, blocking the caller); for Rust a tokio-friendly equivalent
  (async sleep loop under a mutex) is required — blocking sleeps would stall the runtime.

### 3.5 `parse_json_object` rules (verbatim regexes)

1. `cleaned = text.strip()`.
2. Strip fences: `re.sub(r"^```(?:json)?\s*|\s*```$", "", cleaned, flags=re.IGNORECASE)`
   (removes a leading ```` ``` ```` or ```` ```json ```` and a trailing ```` ``` ````).
3. Try `json.loads(cleaned)`.
4. On failure, search `re.compile(r"\{.*\}", re.DOTALL)` (greedy: first `{` to last `}`) and
   `json.loads(match.group(0))`.
5. If no match, re-raise the original parse error.

### 3.6 `complete_json` (schema-validated call)

* Wraps `complete` with `temperature=0.1`, default `max_tokens=700`.
* Validates against a pydantic model (`schema.model_validate(parse_json_object(text))`).
* On ValueError/ValidationError: append to the conversation
  `{"role":"assistant","content":<previous raw text>}` and
  `{"role":"user","content":"That was not valid JSON for the requested shape. Reply again
  with only the JSON object."}` and retry once (2 attempts total).
* Final failure: `AIUnavailableError(f"model did not return valid JSON: {err[:200]}")`.

### 3.7 Drafting (cover letters)

* `generate_draft(db, title, company, description, profile, use_ai=True)`:
  1. Always compute `template_draft` (pure string assembly from profile facts; answers
     `why_this_role` / `relevant_experience`).
  2. If `use_ai`, try `ai_draft`; `AIUnavailableError` → log info and return the template.
  3. When AI succeeds, keep the **template's** `answers` (fact-only) and use the AI
     `cover_letter`; `generated_by = "{provider}:{model}"`.
* AI call 1: `complete(..., max_tokens=700, temperature=0.4, sensitive=True)`; system prompt
  verbatim:
  `"You write short, honest cover letters for job applicants. Use ONLY the facts in the APPLICANT FACTS JSON. Never invent employers, years of experience, degrees, numbers, or skills that are not listed. If a fact is missing, leave it out. Write 150-230 words in plain text with no markdown, no placeholders in brackets, and no subject line. Start with a greeting and end with a sign-off using the applicant's name when it is provided."`
  User content: JSON `{"APPLICANT FACTS": profile.facts(), "JOB": {"title","company","description"}}`
  (`ensure_ascii=False`).
* Profile facts: `full_name, headline, summary, skills[], target_roles[], projects[]`
  (each project `{name, description, url}`); `cv_excerpt` only when present, passed through
  `redact_contact_details` and truncated to **4000** chars. Job description: HTML stripped
  (`strip_html`) and truncated to **3500** chars.
* AI call 2 (fact check): `complete_json` with `{"role":"system", …}` prompt
  `"You check cover letters for unsupported claims. Reply with only a JSON object {\"unsupported_claims\": [strings]} listing any statement in the LETTER that is not supported by the APPLICANT FACTS or the JOB. Use an empty list when everything is supported."`
  against schema `{unsupported_claims: [string]}`; up to 5 claims appended as warnings
  `"Check this claim, it is not in your profile: {claim}"`. If this call is unavailable →
  warning `"The automatic fact check could not run. Read the letter carefully."`
* `strip_html`: unescape entities; `<br/>`, `</p>`, `</li>`, `</h1..6>` → `\n`; all other tags
  → space; collapse `[ \t\r\f\v]+`; `" \n "` → `\n`; collapse 3+ newlines to `\n\n`; strip.

---

## 4. COLLECTORS

### 4.1 Interfaces and data shapes

* Company collector protocol (`Collector`): attribute `ats_type`; methods
  `fetch(company) -> list[dict]` (raw payloads), `normalize(company, payload) -> NormalizedJob`,
  `collect(company) -> [normalize(p) for p in fetch(company)]`. Base class `PublicCollector`
  implements `collect` exactly like that.
* `NormalizedJob` (frozen dataclass) — exact field list:
  `source: str, external_id: str, url: str, title: str, description: str|None,
  location_text: str|None, remote_scope: str|None, employment_type: str|None,
  seniority: str|None, salary_text: str|None, tags: list[str],
  posted_at: datetime|None, raw_payload: dict`.
* `BoardSnapshot` (public-board collectors): `jobs: list[NormalizedJob], complete: bool`.
* Registry (`get_collector(ats_type)`): `{"greenhouse", "lever", "ashby"}` only; anything else
  → `CollectorUnavailableError("No public collector is enabled for ATS type {ats_type!r}")`
  (e.g. workable is detected but unsupported).

### 4.2 Error taxonomy

* `CollectorError(RuntimeError)` — invalid ATS response, network failure, robots denial,
  malformed job item, URL reassignment conflict.
* `CollectorUnavailableError(CollectorError)` — no collector exists for the ATS.
* Worker handling: `CollectorUnavailableError` → log warning, skip company; any
  `CollectorError`/SQL error/ValueError → rollback + `logger.exception`; for board sources
  additionally persist an `Event(entity_type="job_source", entity_id=NULL,
  action="collector_failed", details={"source", "error_type": type name,
  "error": str(error)[:1000]})` (best-effort; rollback if that fails too).

### 4.3 HTTP plumbing (`fetch_json` / `fetch_text`)

* Both first call `can_fetch_url(url, settings.user_agent)`:
  * robots.txt URL = `scheme://netloc/robots.txt`; the robots fetch goes through the **global
    rate limiter** and uses timeout `REQUEST_TIMEOUT_SECONDS`, `follow_redirects=False`,
    header `User-Agent: <user_agent>`.
  * robots 404 → allowed; other non-2xx → HTTPError (→ `CollectorError("robots.txt request
    failed for {url}")`); parse rules with `RobotFileParser` and `can_fetch(user_agent, url)`.
  * Disallowed → `CollectorError("robots.txt disallows collector request: {url}")`.
  * NOTE: robots.txt is fetched **fresh on every single fetch call** (no robots cache) — every
    job fetch therefore consumes 2 rate-limiter slots (robots + actual). Match this or
    consciously change it; parity says: same behavior, same slot accounting.
* Then `rate_limiter.acquire()` on the **global** limiter:
  `RateLimiter(settings.requests_per_minute=20, min_interval_seconds=2.0)` — sliding window
  of 20 per 60 s **plus** at least 2 s between consecutive acquisitions (robots fetches
  included).
* `fetch_json(url)`: GET, headers `{"User-Agent": UA, "Accept": "application/json"}`,
  timeout `API_TIMEOUT_SECONDS` (20 s), `follow_redirects=False`; non-2xx →
  `CollectorError("ATS request failed for {url}")`; bad JSON →
  `CollectorError("ATS returned invalid JSON: {url}")`.
* `fetch_text(url, accept="text/html,application/xml,text/plain")`: same flow but timeout
  `REQUEST_TIMEOUT_SECONDS` (20 s), and a process-local text cache:
  `dict[url -> (monotonic_time, body)]`, TTL **900 s (15 min)**, capacity **2048** entries.
  On hit (fresh) return cached body (no rate-limiter slot used). On miss: purge expired
  entries, fetch, then insert — when full, evict the entry with the oldest timestamp.
  Network failure → `CollectorError("Public-board request failed for {url}")`.

### 4.4 Shared helpers

* `parse_datetime(value)`: int/float → `datetime.fromtimestamp(value/1000, UTC)` (milliseconds);
  string → ISO-8601 with `Z` → `+00:00`; naive result → attach UTC; unparseable/blank → None.
* `infer_remote_scope(*values)`: joined lowercase text; contains `"hybrid"` → `"hybrid"`;
  contains any of `("remote", "distributed", "work from home")` → `"remote"`; any non-empty
  text → `"onsite"`; nothing → None.
* `dedupe_snapshot(jobs)`: keep first occurrence per `url`; empty URL →
  `CollectorError("collector normalized a job without a URL")`.
* ATS slug URL-encoding: `quote(slug, safe="")`.

### 4.5 Per-ATS specifics

**Greenhouse** (`https://boards-api.greenhouse.io/v1/boards/{slug}/jobs?content=true`)
* Fetch: JSON object must contain `jobs` array of objects, else
  `CollectorError("Greenhouse response must contain a jobs array")` /
  `"Greenhouse jobs array contains a malformed item"`.
* Normalize: `id` (required), `title` (required), `absolute_url` (required, else
  `"Greenhouse job is missing id, title, or absolute_url"`); description = `content` (HTML, no
  stripping); `location_text = location.name` (object) else None; tags = `departments[].name`;
  `posted_at = updated_at`; `employment_type=None, seniority=None, salary_text=None`;
  remote_scope inferred from location+title+content.

**Lever** (`https://api.lever.co/v0/postings/{slug}?mode=json&skip={skip}&limit=100`, page
size 100)
* Paginates: keeps requesting with `skip += len(page)` until a page is shorter than 100.
* Fetch: payload must be a JSON array of objects, else
  `"Lever response must be a JSON array"` / `"Lever response array contains a malformed item"`.
* Normalize: `id`, `text` (title), `hostedUrl` or `applyUrl` (else
  `"Lever posting is missing id, text, or hostedUrl/applyUrl"`); `description` =
  `descriptionPlain` or `description`; `location_text = categories.location`;
  `employment_type = categories.commitment`; tags = all string values of the `categories`
  object (trimmed); `posted_at = createdAt`; salary/seniority None.

**Ashby** (`https://api.ashbyhq.com/posting-api/job-board/{slug}?includeCompensation=true`)
* Fetch: object with `jobs` array, else
  `"Ashby response must contain a jobs array"` / `"Ashby jobs array contains a malformed item"`.
* Normalize: `id`, `title`, `jobUrl` or `applyUrl` (else
  `"Ashby job is missing id, title, or jobUrl/applyUrl"`); description = `descriptionPlain`
  or `descriptionHtml`; `location_text` = primary `location` joined with
  `secondaryLocations[].location` values by `", "`; remote: `isRemote === true` → `"remote"`,
  else inferred from locations+title; `employment_type = employmentType`;
  `salary_text = compensation.compensationTierSummary` when it is a string; tags =
  `department`, `team` (when non-empty strings); `posted_at = publishedAt`.

**DynamiteJobs** (board source, `collect() -> BoardSnapshot`)
* Sitemap: `https://dynamitejobs.com/sitemap/jobs-of-category.xml?category=development`
  (Accept `application/xml`), namespace
  `{http://www.sitemaps.org/schemas/sitemap/0.9}loc`; keep URLs whose host is
  `dynamitejobs.com` and whose path contains `/company/` and `/remote-job/`; order-preserving
  dedupe; empty → `CollectorError("Dynamite Jobs development sitemap contained no job URLs")`.
* `complete = len(urls) <= MAX_JOBS_PER_RUN`; processes first `MAX_JOBS_PER_RUN` URLs, each
  with `fetch_text` (default HTML Accept).
* Detail parse: title = `h1` text, else `og:title`, else `<title>`, else
  slug-derived (`source_slug(url).replace("-", " ").title()`); strip suffixes
  `" | Dynamite Jobs"`, `" - Dynamite Jobs"`, `" — Dynamite Jobs"`. description =
  `og:description` or `description` meta. Apply URL = first link whose text casefold
  contains `"apply"` and whose href is external (different host) and http(s).
  `company_slug` = 3rd path segment (`path.split("/")[2]`).
* Normalized job: `location_text="Remote"`, `employment_type=None`, `posted_at=None`,
  `tags=["Developer / Engineer"]`, `raw_payload={"category": "Developer / Engineer",
  "job_url", "company_slug", "title", "description", ["apply_url"]}`; `external_id` =
  last path segment of the job URL (`source_slug`).

**TrulyRemoteWork** (board source)
* Corpus: `https://trulyremotework.com/llms-full.txt` (Accept `text/plain`). Split on
  lines matching `^## `; per block: heading = first line, body fields parsed from
  `(?m)^-\s*([A-Za-z]+):\s*(.+?)\s*$` (keys lowercased). Keep records with
  `category ∈ {"engineering", "development"}` and `url` starting with
  `https://trulyremotework.com/jobs/`. Empty →
  `CollectorError("TrulyRemoteWork corpus contained no engineering jobs")`.
* `complete = len(records) <= MAX_JOBS_PER_RUN`; for each of the first N: URL host must be
  `trulyremotework.com` else `CollectorError("Unexpected TrulyRemoteWork job URL: {url}")`;
  fetch `{url}.md` (Accept `text/markdown,text/plain`).
* Markdown parse: fields from `(?m)^\*\*([A-Za-z]+):\*\*\s*(.+?)\s*$` (lowercased keys);
  **Apply** URL required, must be http(s) and not on `trulyremotework.com`, else
  `CollectorError("TrulyRemoteWork Markdown has no Apply URL: {expected_url}")`;
  `posted` parsed with format `%a %b %d %Y` (UTC); description = text after
  `## Description` up to the next `\n## `; tags = comma-split `tags` field; title = first
  line with leading `# ` removed. `raw_payload = {"markdown", "apply_url", "corpus_url",
  "category", "location"}`.

**Remotiko** (board source, paginated)
* Listing: `https://remotiko.com/job-listings/?remotiko_region=africa_inclusive` and
  `?remotiko_region=africa_inclusive&paged={N}` for page ≥ 2. Parse anchors whose href path
  starts with `/job/`, collecting link text as listing title (non-empty only).
* Loop while `len(jobs) < MAX_JOBS_PER_RUN`: empty listing page →
  `CollectorError("Remotiko listing contained no jobs: {url}")`; detail URL = absolute URL on
  host `remotiko.com` http(s) only, dedup by URL; fetch detail.
* Detail parse: title = `h1`, else listing title; if `<title>` exists and title equals the
  listing title, use `<title>` split on `" - "` first part; description = meta `description`
  or `og:description`; apply links = links whose text casefold is exactly one of
  `{"apply", "apply now", "apply for this job"}` resolving to an external http(s) URL; take
  the **last** one (`reversed`); none →
  `CollectorError("Remotiko job has no external Apply URL: {url}")`.
* Pagination: stop when cap reached, or no "next" link (link text lowercased starts with
  `"next"`) → `complete = true`. `location_text="Africa-inclusive remote"`,
  `tags=["Africa inclusive"]`, `posted_at=None`, `employment_type=None`;
  `raw_payload={"listing_url", "job_url", "apply_url", "title"}`.

### 4.6 Sync into DB

* `sync_company_jobs(db, company, jobs)`: dedupe snapshot; load all company jobs by URL;
  for each normalized job: build `values` (source, external_id, url, title, company_id,
  description, location_text, remote_scope, employment_type, seniority, salary_text, tags,
  posted_at, last_seen_at=now, is_active=True, raw_payload, signals); if URL unknown globally,
  look it up and **refuse cross-company reassignment**
  (`CollectorError("job URL is already assigned to a different company: {url}")`).
  Signals reuse: if the existing row has current signals and description/title/location_text
  are unchanged, keep stored signals, else recompute (`extract_signals`). New rows inserted;
  existing rows field-updated; URLs not in the snapshot → `is_active=False`; flush; then
  `enqueue_new_matching_jobs` for new jobs (Telegram outbox); returns new-job count.
* `sync_board_jobs(db, source, jobs, complete_snapshot)`: same, but keyed by `Job.source` and
  `company_id` comes from matching the payload's `apply_url` via `detect_ats_from_url` against
  known companies (ats_type equal AND slug casefold-equal), else NULL; deactivation of missing
  URLs only when `complete_snapshot=True`; cross-source URL reassignment →
  `CollectorError("job URL is already assigned to a different source: {url}")`.

---

## 5. ATS URL DETECTION (verbatim logic)

`ATSDetection` frozen dataclass: `ats_type: str | None`, `ats_slug: str | None`.

`detect_ats_from_url(value)`:
1. `urlsplit(value.strip())`; `hostname = (parsed.hostname or "").lower()`;
   `path = [s for s in parsed.path.split("/") if s]` (non-empty segments). `ValueError` →
   `(None, None)`.
2. Greenhouse: `hostname.endswith(".greenhouse.io") or hostname == "greenhouse.io"` →
   slug = first path segment **after** any of markers `("boards", "job-boards")`
   (`_first_after`: scan segments except the last; if `segment.lower()` in markers, return
   the next segment); if none found and path non-empty → `path[0]`.
   Result `("greenhouse", slug)` (slug may be None).
3. Lever: `hostname.endswith(".lever.co") or hostname == "lever.co"` AND
   `hostname.startswith("jobs.") or hostname.startswith("api.")` →
   `("lever", path[0] or None)`. Otherwise fall through.
4. Ashby: `hostname.endswith(".ashbyhq.com") or hostname == "ashbyhq.com"` AND
   `hostname.startswith("jobs.") or hostname.startswith("api.")` →
   `("ashby", path[0] or None)`.
5. Workable (detected but **no collector**): `hostname.endswith(".workable.com") or hostname
   == "workable.com"` AND `hostname.startswith("apply.") or hostname.startswith("www.")` →
   `("workable", path[0] or None)`.
6. Default → `(None, None)`.

Discovery-side extras (`extract_candidates` in `discovery/service.py`):
* Only `SUPPORTED_ATS = {"greenhouse", "lever", "ashby"}` kept.
* Greenhouse slug `embed` → take query parameter `for` (`?for=<slug>` on embed URLs) as slug.
* Reserved slugs (casefolded, skipped): `{"embed", "jobs", "api", "v1", "static", "assets",
  "apply", "favicon.ico", "robots.txt", "sitemap.xml", "login", "careers", "about", "privacy",
  "terms"}`.
* Candidates keyed by `(ats_type, slug.casefold())` → first-written slug preserved.

---

## 6. SEARCH / DISCOVERY SOURCES

### 6.1 Budget tracking (shared: `api_usage`)

* Table `api_usage`: `id` serial PK, `provider varchar(50)` NOT NULL, `day date` NOT NULL,
  `count integer NOT NULL default 0`; unique `(provider, day)` named `uq_api_usage_provider_day`.
* Day boundaries: **UTC calendar days** — `datetime.now(timezone.utc).date()`; month = rows
  with `month_start <= day <= today`; total = all rows for the provider.
* `remaining(db, provider, Budget{daily?, monthly?, total?})`: `min` over provided
  `(cap − usage)` values; no limits → `10**9`; floor at 0.
* `record_usage(db, provider, amount=1)`: `INSERT … ON CONFLICT (provider, day) DO UPDATE SET
  count = api_usage.count + amount` — **attempts count** (a failed call still burns quota).
* `reserve_request(db, provider, budget)`: atomic reservation —
  `SELECT pg_advisory_xact_lock(hashtext(provider))`, then if `remaining <= 0` → commit and
  return False; else record 1, commit, return True.
* AI providers use `get_usage/remaining/record_usage` directly with `Budget(daily=cap)`;
  search providers use `SearchSource`/`reserve_request`; Common Crawl uses plain
  `record_usage` (no cap) as a **rotation cursor**.

### 6.2 Common Crawl source (`CommonCrawlSource`, name `"commoncrawl"`)

* Collinfo: `GET https://index.commoncrawl.org/collinfo.json`, header `User-Agent`, timeout
  `API_TIMEOUT_SECONDS`, preceded by `rate_limiter.acquire()` (the global limiter). Parse:
  payload must be a non-empty list; take **entry [0]** (newest crawl); its `"cdx-api"` must be
  a string starting with `https://`, else `DiscoveryError("Common Crawl collinfo.json had no
  crawls")` / `"...had no cdx-api endpoint"`; transport/parse failure →
  `DiscoveryError("Could not read Common Crawl collinfo.json")` (recorded in `self.errors`,
  returns no URLs).
* Rotation cursor: `cursor = get_usage(db, "commoncrawl").total`; alphabet =
  `"abcdefghijklmnopqrstuvwxyz0123456789"` (36 chars);
  `character = alphabet[(cursor // max(1, len(hosts))) % 36]` — i.e. the prefix char advances
  after each full pass over all hosts.
* Per host (hosts = `("jobs.lever.co", "jobs.ashbyhq.com", "boards.greenhouse.io",
  "job-boards.greenhouse.io")`): `record_usage(db, "commoncrawl")` + commit **before** the
  request; then `rate_limiter.acquire()` and
  `GET {cdx_endpoint}?url={host}/{character}*&output=json&fl=url&filter==status:200&limit={COMMONCRAWL_MAX_URLS_PER_HOST}`
  — note the literal filter value `=status:200` — header `User-Agent`, timeout
  `API_TIMEOUT_SECONDS`. HTTP 404 → treated as "no captures" → `[]`. Other non-2xx →
  `DiscoveryError("Common Crawl returned HTTP {code} for {url_pattern}")`; transport error →
  `DiscoveryError("Common Crawl request failed for {url_pattern}")`; per-host errors are
  recorded and other hosts continue.
* CDX parsing (`output=json` = NDJSON): per line, strip; skip blanks; `json.loads` failures
  skipped silently; collect `record["url"]` for objects with a string `url`.

### 6.3 Search providers

| Provider | Endpoint | Auth | Budget |
|---|---|---|---|
| `serpapi` | `GET https://serpapi.com/search.json?engine=google&q={query}&api_key={key}&num=20` | query param | `Budget(monthly=SERPAPI_MONTHLY_CAP=250)` |
| `serper` | `POST https://google.serper.dev/search`, JSON `{"q": query, "num": 20}`, header `X-API-KEY` | header | `Budget(daily=SERPER_DAILY_CAP=20, total=SERPER_TOTAL_CAP=2000)` |

* Both send `Accept: application/json` (SerpApi) / `User-Agent` (both), timeout
  `API_TIMEOUT_SECONDS`, each request preceded by the global `rate_limiter.acquire()`.
* Status mapping: `429` → `QuotaExhaustedError("{provider} rate limit or quota reached
  (HTTP 429)")`; `401/402/403` → `QuotaExhaustedError("{provider} rejected the request
  (HTTP xxx); check the API key and remaining credit")`; other non-2xx →
  `DiscoveryError("{provider} request failed: HTTP {code}")`; invalid JSON →
  `DiscoveryError("{provider} returned invalid JSON")`; SerpApi payload with truthy `error`
  key → `DiscoveryError("SerpApi returned an error")`.
* Result extraction: SerpApi → `payload["organic_results"][i]["link"]` (dicts with truthy
  link); Serper → `payload["organic"][i]["link"]`.

### 6.4 Query building & rotation

* Hosts (same tuple as Common Crawl): `jobs.lever.co`, `jobs.ashbyhq.com`,
  `boards.greenhouse.io`, `job-boards.greenhouse.io`; modifiers `("remote", "junior remote")`.
* Query format verbatim: `site:{host} "{phrase}" {modifier}` — outer loop phrases, then
  modifiers, then hosts. Phrases from `search_phrases_for(target_roles)` where `target_roles`
  is the **union of every user's** `Profile.target_roles` (empty union → all tech families).
* `rotate(items, cursor, count)`: `[items[(cursor + offset) % len(items)] for offset in
  range(min(count, len(items)))]` — wrap-around window starting at cursor; empty/0-count →
  `[]`.

### 6.5 SearchSource flow

* `allowed = min(DISCOVERY_MAX_QUERIES_PER_RUN=4, remaining(db, provider, budget))`; ≤ 0 →
  error `"{name}: free-tier budget used up for now"`, no requests.
* `cursor = get_usage(db, name).total`; iterate `rotate(queries, cursor, allowed)`:
  `reserve_request` (False → budget error, break) → `provider.search(query)`;
  `QuotaExhaustedError` → record + **break**; other `DiscoveryError` → record + continue.
* All collected URLs are appended (dupes allowed across queries; dedup happens later per
  `(ats_type, slug)`).

### 6.6 Discovery orchestration (`run_discovery`)

* Sources: one `SearchSource` per configured search provider (max queries = setting), plus
  `CommonCrawlSource` when `COMMONCRAWL_ENABLED`. All use shared DB.
* Pipeline: fetch URLs per source (source-level `DiscoveryError` recorded, others continue);
  report counts per source; extract candidates; dedupe across sources keeping first source;
  skip when `(ats_type, slug)` already a Company, or candidate row exists and is not
  retryable; validations capped at `DISCOVERY_MAX_VALIDATIONS_PER_RUN=15` per run (extra →
  `deferred`).
* Retry windows: `no matching tech roles` (`REASON_NO_MATCH`) retried after **30 days**;
  any other reason after **90 days**; `status == "added"` never retried. `found_at` refreshed
  to "now" whenever a candidate row is updated.
* `validate_board(ats_type, slug)`: builds a transient `Company(name=slug, ats_type,
  ats_slug)`, `get_collector`, `collector.fetch(company)`; underlying HTTPStatusError with
  status 404/410 → `BoardCheck("dead", "board not found")`; other CollectorError →
  `BoardCheck("transient", detail)`; normalize each payload to collect titles (bad items
  skipped); if no title matches `is_tech_title` → `BoardCheck("no_match",
  "no matching tech roles")`; else `BoardCheck("ok", "{n} of {m} jobs are tech roles")`.
  `unsupported` outcome when the ATS has no collector.
* Outcome handling: `transient` → deferred + error line `"{ats}/{slug}: {detail}"`; `ok` →
  create company with `display_name(slug)` (split on `_-.`, capitalize words, join with
  spaces; fallback `"{base} ({ats_type})"` on name-conflict, `None` if both taken → status
  `rejected`, reason `"name already in use"`); candidate row upserted
  (status `added`/`rejected`, reason, source, company_id, found_at) with `db.commit()` per
  candidate.
* Finish: `Event(entity_type="discovery", entity_id=NULL, action="run_completed",
  details=asdict(report))` + commit. Report fields: `urls_seen, candidates, already_known,
  validated, added, rejected, deferred, sources{name→count}, added_companies[], errors[]`.

---

## 7. STARTUP / LIFECYCLE / DEPLOYMENT

### 7.1 FastAPI app (`app/main.py`)

* `FastAPI(title=settings.app_name, version="0.2.0")`.
* Middleware stack (only two):
  1. `CORSMiddleware`: `allow_origins=settings.cors_origins`,
     `allow_credentials=True`, `allow_methods=["GET","POST","PUT","PATCH","DELETE","OPTIONS"]`,
     `allow_headers=["Authorization","Content-Type","X-OpenHunt-Client","X-Filename"]`
     (no `allow_origin_regex`, no wildcard).
  2. Plain HTTP middleware `security_headers` on every response:
     `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
     `Referrer-Policy: no-referrer`, and `Cache-Control: no-store` when
     `request.url.path.startswith("/auth")` (all via `setdefault`, so existing values win).
* Routers mounted: auth (`/auth`), companies, cv, dashboard, discovery, integrations, drafts.
* `GET /health` → `{"status": "ok"}` (sync, no DB touch) — Render health check.
* **No lifespan/startup/shutdown hooks**: no DB warmup, no scheduler in the API process, no
  background tasks. Every request opens a DB session via the `get_db` dependency
  (`SessionLocal()` per request, closed at request end).
* **No request-size middleware**: only the CV upload route enforces a limit
  (`CV_MAX_BYTES` = 3,000,000: reject on declared `Content-Length` > cap, and on streamed
  accumulation > cap, both → `413 "The file is too large."`). JSON routes have no explicit
  cap (framework default).

### 7.2 Database engine (API + worker)

```
engine = create_engine(
    DATABASE_URL,               # postgresql+psycopg://…
    pool_pre_ping=True,         # Neon closes idle conns; ping replaces them
    pool_size=3,
    max_overflow=2,             # max 5 connections total
    pool_recycle=300,           # recycle after 5 min
    connect_args={"connect_timeout": 20},
)
SessionLocal = sessionmaker(autocommit=False, autoflush=False, bind=engine)
```
PORT NOTE: mirror a small pool (≈3–5 connections), pre-ping, 5-min recycle, 20 s connect
timeout — Neon free tier + 512 MB host.

### 7.3 Container start sequence (api/Dockerfile)

* Base image `python:3.12-slim`; `ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
  PYTHONPATH=/app`; `WORKDIR /app`; copies `requirements.txt` →
  `pip install --no-cache-dir -r requirements.txt`; copies `app/`, `alembic/`, `alembic.ini`.
* Build-time one-shot: write newest Alembic head into `HEAD_REVISION`
  (`ScriptDirectory.from_config(Config('alembic.ini')).get_current_head()`), then
  `python -m compileall -q app alembic <site-packages>` (precompile everything so cold starts
  don't compile bytecode on the 0.1-CPU host).
* `CMD ["sh", "-c", "python -m app.startup && exec uvicorn app.main:app --host 0.0.0.0 --port ${PORT:-8000}"]`
  — **single uvicorn worker**, no gunicorn, Render's injected `PORT` respected, default 8000.
  (uvicorn defaults apply: `timeout_keep_alive` 5 s, no workers flag.)
* `.dockerignore` (api/): `.venv`, `__pycache__`, `*.py[cod]`, `.pytest_cache`, `.env`,
  `.env.*`, `!.env.example`.

### 7.4 Migration gate (`app/startup.py`)

1. Read `HEAD_REVISION` file (missing/unreadable → None ⇒ migrate).
2. `current_revision`: connect with raw psycopg (`DATABASE_URL` with the
   `postgresql+psycopg://` prefix rewritten back to `postgresql://`), `connect_timeout=30`,
   `SELECT version_num FROM alembic_version`. Any exception (no table yet, DB waking) →
   print `Could not read the schema revision ({ExcType}); running migrations.` and treat as
   None.
3. `needs_migration = head is None or current != head`. Equal → print
   `Database schema is current ({current}); skipping migrations.` and exit 0 (this is the
   normal fast path — avoids importing Alembic on every cold start).
4. Otherwise print `Migrating database from {current} to {head or 'head'}...` and run
   `python -m alembic upgrade head` (cwd = api root), propagating its exit code.
* Alembic env: `sqlalchemy.url = settings.database_url` (with `%` → `%%` for configparser),
  `compare_type=True`, `poolclass=NullPool`; metadata = all `app.models` (imported via
  `app.db.base` registry).

### 7.5 Worker (separate image, NOT on Render)

* `worker/Dockerfile`: `python:3.12-slim`, installs `api/requirements.txt`, copies `api/app`
  and `worker/`, `CMD ["python", "-m", "worker.main"]`.
* `worker/main.py` — APScheduler **BlockingScheduler** (in-process thread pool; jobs are sync
  functions opening their own `SessionLocal()`):
  | Job id | Function | Trigger | Interval | Extra |
  |---|---|---|---|---|
  | `collect-public-job-boards` | `collect_configured_companies` | interval | `JOB_FETCH_INTERVAL_MINUTES` (30) | `max_instances=1, coalesce=True` |
  | `initial-collector-run` | `collect_configured_companies` | date (one-shot) | — | runs immediately at start |
  | `poll-gmail-replies` | `poll_gmail` | interval | `GMAIL_POLL_INTERVAL_MINUTES` (10) | `max_instances=1, coalesce=True` |
  | `initial-gmail-poll` | `poll_gmail` | date (one-shot) | — | immediate |
  | `deliver-telegram-notifications` | `send_telegram_notifications` | interval | **1 minute** | `max_instances=1, coalesce=True` |
  | `initial-telegram-delivery` | `send_telegram_notifications` | date (one-shot) | — | immediate |
  | `collect-{source}` for each of `remotiko`, `trulyremotework`, `dynamitejobs` | `collect_board_source(source)` | interval | `JOB_FETCH_INTERVAL_MINUTES` (30) | `args=[source]`, `max_instances=1, coalesce=True` |
  | `initial-{source}-collector-run` | same | date (one-shot) | — | immediate |
  No misfire grace / jitter configured; logging basicConfig INFO, logger `openhunt.worker`.
* `collect_configured_companies`: iterate `Company` rows ordered by id; per company:
  `get_collector(ats_type)` → `collector.collect(company)` → `sync_company_jobs` → commit;
  log `"Synchronized {len(jobs)} jobs from {name} ({inserted})"`.
* **Free-hosting alternative (what actually runs in prod):** `worker/run_once.py` — one full
  pass then exit, invoked by an external scheduler (GitHub Actions cron; no `.github/workflows`
  file present in this snapshot, but render.yaml documents the intent). Usage:
  `python -m worker.run_once [steps…]` with steps chosen from
  `discovery companies boards signals gmail` (and `all` = all five). Order is fixed:
  discovery → companies → boards → signals → gmail, and **`send_telegram_notifications` runs
  unconditionally at the end**. Step failures are isolated (rollback + log; discovery and
  board failures also write `Event` rows `discovery/run_failed` and
  `job_source/collector_failed` respectively with `{"error_type", "error"[:1000]}`).
  PORT NOTE: the Rust rewrite should ship `openhunt-api` (server) and an `openhunt-run-once`
  binary/CLI with the same step names, and optionally a `--daemon` mode matching the
  scheduler table above.

### 7.6 Telegram outbox delivery mechanics (worker side)

* Enabled iff `TELEGRAM_BOT_TOKEN` and `TELEGRAM_CHAT_ID` both set.
* `dispatch_telegram_notifications(db, limit=50)`: select up to 50 undelivered outbox ids
  where `next_attempt_at <= now`, then per id re-select **`FOR UPDATE SKIP LOCKED`**;
  `POST https://api.telegram.org/bot{token}/sendMessage` JSON
  `{"chat_id": chat_id, "text": message}`, timeout `API_TIMEOUT_SECONDS`; require
  `response.ok == true` in JSON; success → `delivered_at = now`, `last_error = NULL`;
  failure → `attempt_count += 1`, `last_error = {ExceptionTypeName}`,
  `next_attempt_at = now + min(2 ** min(attempt_count, 6), 60) minutes` (2,4,8,16,32,60,60…);
  commit per item.

### 7.7 Gmail polling mechanics (worker side)

* Iterates all `GmailConnection` rows (skip `gmail_address == "pending"`); per connection,
  per tracked thread: `SELECT … FOR UPDATE SKIP LOCKED`; fetch thread metadata
  (`format=metadata`, headers From/To/Subject/Date/Message-ID); verify a SENT-labeled message
  from the user exists; for messages with `internalDate > last_seen_internal_date`: skip
  own messages and already-stored `gmail_message_id`s; insert `Email` row
  (`classification="application_reply"`, `received_at = epoch_ms/1000 UTC`), set application
  status to REPLIED unless already REPLIED/INTERVIEW/REJECTED/OFFER, `enqueue_reply`
  (Telegram outbox); update `last_seen_internal_date`; commit per thread.
  `GmailError` → rollback + warning; unexpected → rollback + exception log.

---

## 8. CLI

### 8.1 `python -m app.cli` (admin helpers, run with DATABASE_URL pointing at the target DB)

* `set-credentials EMAIL [--admin]`
  * Prompts `New password:` and `Repeat password:` via getpass; mismatch → stderr
    `"The passwords do not match."`, exit 1.
  * Validates email + password via the account rules (`accounts.validate_email`,
    `accounts.validate_password`); `AuthError` → stderr detail, exit 1.
  * Existing user → reset password (re-hash), clear `failed_login_attempts`/`locked_until`,
    **revoke all refresh sessions**; outcome string `"password reset"`.
  * New user → create (bypasses signup allowlist: `check_signup_rules=False`), outcome
    `"created"`; always ensures a `Profile` row exists (`skills=[], target_roles=[],
    preferences={}`); `--admin` sets `is_admin=True`. Prints `"{email}: {outcome}"`.
* `backfill-signals [--limit N]` (default 100000) — compute ranking signals for jobs missing
  them; prints `Computed signals for {n} jobs.`
* Help text header documents the intent: no email password reset; this is the recovery path.

### 8.2 `python -m worker.run_once [steps…]` — see §7.5 (`all` default; step choices
`discovery`, `companies`, `boards`, `signals`, `gmail`).

### 8.3 `python -m scripts.detect_ats [urls…]` (or URLs on stdin, one per line)

Prints one JSON object per URL: `{"url", "ats_type", "ats_slug"}` using
`detect_ats_from_url`; exit code 1 if any URL produced no ats_type.

### 8.4 `python -m alembic upgrade head` — standard invocation (api root, reads
`alembic.ini` with empty `sqlalchemy.url` placeholder filled from settings at runtime).

---

## 9. EXTERNAL CALLS (complete outbound inventory) + INBOUND EXPECTATIONS

All outbound HTTP is synchronous httpx with `follow_redirects=False` for collectors and the
configured `USER_AGENT` header unless noted.

| Destination | Method/path | Purpose | Timeout |
|---|---|---|---|
| `boards-api.greenhouse.io` | GET `/v1/boards/{slug}/jobs?content=true` | Greenhouse board | 20 s |
| `api.lever.co` | GET `/v0/postings/{slug}?mode=json&skip=S&limit=100` | Lever board | 20 s |
| `api.ashbyhq.com` | GET `/posting-api/job-board/{slug}?includeCompensation=true` | Ashby board | 20 s |
| `dynamitejobs.com` | GET `/sitemap/jobs-of-category.xml?category=development`, GET job pages | board scrape | 20 s |
| `trulyremotework.com` | GET `/llms-full.txt`, GET `/jobs/{slug}.md` | board scrape | 20 s |
| `remotiko.com` | GET `/job-listings/?remotiko_region=africa_inclusive[&paged=N]`, GET `/job/…` | board scrape | 20 s |
| any company host | GET `/robots.txt` (+ board pages via discovery validation) | robots compliance | 20 s |
| `index.commoncrawl.org` | GET `/collinfo.json`, then GET `{cdx-api}` with `url/output/fl/filter/limit` params | URL discovery | 20 s |
| `serpapi.com` | GET `/search.json` (engine=google, q, api_key, num=20) | search | 20 s |
| `google.serper.dev` | POST `/search` (`X-API-KEY`) | search | 20 s |
| `api.groq.com` | POST `/openai/v1/chat/completions` (Bearer) | AI | 60 s (20×3) |
| `api.cloudflare.com` | POST `/client/v4/accounts/{id}/ai/v1/chat/completions` (Bearer) | AI | 60 s |
| `generativelanguage.googleapis.com` | POST `/v1beta/openai/chat/completions` (Bearer) | AI | 60 s |
| `accounts.google.com` | GET `/o/oauth2/v2/auth` (URL construction only — client browser goes there) | OAuth start | — |
| `oauth2.googleapis.com` | POST `/token` (form-encoded) | OAuth token exchange/refresh | 20 s |
| `openidconnect.googleapis.com` | GET `/v1/userinfo` (Bearer) | verify Google identity | 20 s |
| `gmail.googleapis.com` | GET `/gmail/v1/users/me/threads?labelIds=SENT&maxResults≤50`, GET `/gmail/v1/users/me/threads/{id}` (Bearer; metadata scope only) | reply tracking | 20 s |
| `api.telegram.org` | POST `/bot{token}/sendMessage` | notifications | 20 s |

Notes:
* Rate limiting applies to scraping + discovery requests only (global limiter 20/min, ≥2 s
  spacing; AI has its own per-provider 10/min limiter). Google/Gmail/Telegram/AI calls are
  NOT routed through the global limiter.
* Gmail API: 401 triggers exactly one forced token refresh + retry.
* Inbound expectations:
  * `GET /health` (Render health check; must be cheap and DB-free).
  * CORS: browser origins limited to `CORS_ORIGINS`; credentials allowed (cookies).
  * `Authorization: Bearer` for most routes; header `x-openhunt-client: web` for
    cookie endpoints; `X-Filename` header used by CV upload for the original filename.
  * Gmail OAuth redirect: `GMAIL_REDIRECT_URI` is configured externally (Google Cloud
    console must allowlist it). The API itself exposes `GET /integrations/gmail/callback`
    (receives `?state=…&code=…`, calls `finish_oauth`) and `GET /integrations/gmail/connect`
    (returns `{"authorization_url": …}`); the web app may also be the redirect target and
    forwards state+code to the API. Scope requested: `openid email
    https://www.googleapis.com/auth/gmail.metadata`, `access_type=offline`,
    `prompt=consent`, `include_granted_scopes=true`.
  * State hash TTL 10 min; repeated use of a state → error.

---

## 10. DEPLOYMENT TARGET CONSTRAINTS (0.1 CPU / 512 MB) — memory & CPU hotspots to address in Rust

Current Python pain points; each row says what the Rust port must respect or improve:

1. **Baseline interpreter+deps RSS** — FastAPI + SQLAlchemy + Alembic + psycopg + PyJWT +
   argon2-cffi + cryptography + pypdf + httpx + APScheduler easily sit ~150–250 MB before any
   traffic. Rust must stay far below (single binary, no GC); budget headroom for per-request
   buffers.
2. **Argon2 cost per login** — 19 MiB + t=2/p=1 is deliberate (OWASP minimum) but on 0.1 vCPU
   each check takes seconds of CPU and spikes ~19 MiB (plus the cached dummy hash). Keep the
   exact parameters (compatibility + security), keep `burn_password_check`, and **serialize**
   password checks or bound concurrency so N parallel logins can't multiply to N×19 MiB.
3. **PDF parsing on CV upload** — pypdf import + parse spikes tens of MB and burns CPU; the
   3 MB upload cap and the stored raw bytes in Postgres are the existing mitigations. Rust
   should stream-extract text and keep the 3 MB cap + `<40` readable-chars rejection.
4. **DB pool sizing** — pool 3 + overflow 2, pre-ping, 300 s recycle, 20 s connect timeout
   exists because Neon free + 512 MB host. Do not raise it; each idle PG connection is MBs.
5. **APScheduler in-process concurrency** — BlockingScheduler runs jobs on a thread pool while
   each job opens its own SQLAlchemy session; the 1-minute Telegram loop plus 3 board
   collectors plus 2 interval jobs can overlap (max_instances=1 only guards per job id).
   Render's free plan actually does NOT run this worker (GitHub Actions cron + run_once), and
   the API container never schedules anything. Rust: keep the API process scheduler-free; if
   implementing the daemon, run jobs sequentially on one task or strictly cap concurrency.
6. **Unbounded in-process caches** — collector text cache (≤2048 entries, each body
   unbounded, 15-min TTL) can hold many MB of HTML; AI limiter/robots fetches add globals.
   Rust: keep the same TTL/cap semantics but consider byte-size cap; it is behavior-relevant
   only for request volume (cache hits skip rate-limiter slots).
7. **Discovery loads full tables into RAM** — `run_discovery` reads ALL `Company` rows and ALL
   `DiscoveryCandidate` rows into memory; `sync_company_jobs` reads all jobs of a company;
   `sync_board_jobs` reads all jobs of a source. Fine at current scale; keep the Rust port
   streaming-friendly or identical, but note it as the first OOM risk as data grows.
8. **Cold-start mitigation pattern** — `HEAD_REVISION` + compileall exist purely to shave
   seconds off 0.1-vCPU cold starts (Render free spins down). Rust needs no bytecode trick,
   but MUST keep the startup sequence: migration gate (cheap check, migrate only when behind)
   → bind listener quickly → `/health` responds without DB.
9. **One HTTP client per call in Python** (no shared httpx pool) — Rust should reuse a shared
   reqwest client but bound the idle connection pool (host budget), and preserve
   `follow_redirects=false` for collectors.
10. **Single uvicorn worker** — one process, one event loop. Rust: one axum worker/task
    reactor; do not spawn unbounded task concurrency for scraping (the global rate limiter's
    blocking `sleep` semantics must become async-aware).
11. **No scheduler on the web service** — Render free web service serves HTTP only; discovery
    + collection happen in external cron. Preserve this split.
12. **Gzip/HTML parsing without lxml** — collectors use stdlib HTMLParser (streaming, low
    memory); Rust can match with a lightweight pull parser; the link/meta extraction rules in
    §4.5 must match exactly for identical output.

---

### Port-parity checklist (quick reference)

- [ ] JWT HS256, claims `sub/ver/typ/iat/exp/jti`, 15-min TTL, `typ` enforcement, token_version check.
- [ ] Refresh token = 64-char urlsafe base64 (48 bytes), sha256-hex storage, 30-day cookie
      `openhunt_refresh` (HttpOnly, Secure in production, SameSite=Strict, Path=/).
- [ ] `x-openhunt-client: web` gate on cookie endpoints.
- [ ] Argon2id m=19456,t=2,p=1 + scrypt legacy verify + rehash-on-login + `burn_password_check`.
- [ ] Lockout 5 fails / 15 min, generic 401 text.
- [ ] All env vars of §2.2 with identical defaults and the production SECRET_KEY validator.
- [ ] Global rate limiter 20/min + 2 s spacing; per-provider AI limiter 10/min; robots.txt per fetch.
- [ ] Collector timeouts: 20 s API / 20 s text; AI 60 s.
- [ ] Exact endpoints/regexes/parse rules in §4/§5/§6 (including `?includeCompensation=true`,
      `content=true`, `mode=json&skip&limit`, CDX `filter==status:200`, sitemap namespace,
      `llms-full.txt` corpus format, Remotiko pagination).
- [ ] `api_usage` upsert + UTC day/month/total budgets (SerpApi 250/mo, Serper 20/day + 2000
      total, AI caps 200/100/100/day, discovery validation cap 15/run, query cap 4/run).
- [ ] Common Crawl rotation cursor `total // 4 % 36`.
- [ ] Middleware: CORS exact allowlist + security headers + `/auth` no-store.
- [ ] `/health` DB-free; migration gate identical; single worker; `$PORT` respected.
- [ ] CLI: `set-credentials [--admin]`, `backfill-signals [--limit]`, `run_once` steps,
      `detect_ats`.
- [ ] Telegram outbox retry backoff `min(2**min(attempts,6),60)` minutes.
- [ ] Gmail metadata scope, Fernet(SECRET_KEY) storage, state TTL 10 min, 401-refresh-retry-once.
