# openHunt API — Exhaustive Specification for the Rust (axum) Rewrite

Source of truth: `api/app/main.py`, `api/app/api/routes/*.py`, `api/app/schemas/*.py`, `api/app/core/*.py`, `api/app/services/*.py` (Python FastAPI). Every string below is copied verbatim from the source.

---

## 0. Application shell (`app/main.py`)

```python
app = FastAPI(title=settings.app_name, version="0.2.0")   # title default: "openHunt"
```

- No lifespan / startup hooks. DB migrations run in a separate container entrypoint (`app/startup.py`), not in the HTTP app.
- No custom exception handlers. No root_path. Default docs endpoints exist: `GET /docs`, `GET /redoc`, `GET /openapi.json`.

### CORS (added first)
```python
app.add_middleware(
    CORSMiddleware,
    allow_origins=settings.cors_origins,            # default: ["http://localhost:3000"]
    allow_credentials=True,
    allow_methods=["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"],
    allow_headers=["Authorization", "Content-Type", "X-OpenHunt-Client", "X-Filename"],
)
```

### Security-headers middleware (added second ⇒ outermost; wraps CORS)
```python
@app.middleware("http")
async def security_headers(request, call_next):
    response = await call_next(request)
    response.headers.setdefault("X-Content-Type-Options", "nosniff")
    response.headers.setdefault("X-Frame-Options", "DENY")
    response.headers.setdefault("Referrer-Policy", "no-referrer")
    if request.url.path.startswith("/auth"):
        response.headers.setdefault("Cache-Control", "no-store")
    return response
```
`setdefault` means values explicitly set by a handler (e.g. CV download's `Cache-Control: private, no-store`, auth responses' `Cache-Control: no-store`) win.

### Router mounting order (exact, affects route resolution)
```python
app.include_router(auth_router)          # prefix /auth
app.include_router(companies_router)     # prefix /companies
app.include_router(cv_router)            # prefix /profile/cv
app.include_router(dashboard_router)     # NO prefix
app.include_router(discovery_router)     # prefix /discovery
app.include_router(integrations_router)  # prefix /integrations
app.include_router(drafts_router)        # NO prefix
```
`app/api/routes/__init__.py` also exports `jobs_router` (module `routes/jobs.py`), **but it is never included in `main.py`** — see §10 (dead routes).

### Healthcheck (defined in main.py, after routers)
```python
@app.get("/health")
def healthcheck() -> dict[str, str]:
    return {"status": "ok"}
```
- `GET /health` — no auth — `200` `{"status": "ok"}`. Sync handler.

### Universal response conventions
- All JSON keys are **snake_case field names**. No pydantic aliases exist anywhere (`populate_by_name`, `alias`, `serialization_alias` never used).
- `HTTPException(status, detail)` → status code with body `{"detail": "<detail string>"}` (FastAPI default).
- Request validation failures → FastAPI default `422` with body `{"detail": [ {"loc": [...], "msg": "...", "type": "..."}, ... ]}` (pydantic-v2 error list; `loc` includes `body`/`query`/`path`).
- Unknown path → `404` `{"detail": "Not Found"}`; wrong method → `405` `{"detail": "Method Not Allowed"}`.
- Datetimes: pydantic v2 ISO-8601. All DB timestamps are `timestamptz` (UTC); pydantic serializes UTC instants with a `Z` suffix, e.g. `"2026-01-01T12:34:56Z"`, and includes microseconds only when non-zero (e.g. `"2026-01-01T12:34:56.789012Z"`). Nullable datetimes serialize as `null`.
- `bool` query params: FastAPI/Starlette parsing — `1`/`true`/`yes`/`on` (any case) ⇒ true, `0`/`false`/`no`/`off` ⇒ false, anything else ⇒ 422.
- Enum query/body values: `ApplicationStatus` serializes/parses the lowercase string values (§5.0).
- Sync (`def`) handlers run in Starlette's threadpool. **Only `PUT /profile/cv` is `async def`.**
- **No `BackgroundTasks` are used anywhere.** "Notifications" are DB outbox rows written synchronously inside handlers and drained by a separate scheduled job (outside the HTTP API).

---

## 1. Module `routes/auth.py` — prefix `/auth`, tag `auth`

Constants:
- `CLIENT_HEADER = "x-openhunt-client"` (Starlette header lookup is case-insensitive; CORS allow-list spells it `X-OpenHunt-Client`).
- Required value: exactly `"web"`.

Helpers:
- `_set_refresh_cookie(response, raw_token)`: `response.set_cookie(name=settings.refresh_cookie_name, value=raw_token, max_age=settings.refresh_token_days * 24 * 3600, httponly=True, secure=settings.cookie_secure, samesite="strict", path="/")`.
  - `settings.refresh_cookie_name` default: `"openhunt_refresh"`.
  - `settings.refresh_token_days` default: `30` ⇒ max_age default `2592000`.
  - `settings.cookie_secure` = (`settings.app_env.lower() == "production"`).
- `_clear_refresh_cookie(response)`: `response.delete_cookie(name=settings.refresh_cookie_name, httponly=True, secure=settings.cookie_secure, samesite="strict", path="/")`.
- `_require_client_header(request)`: if `request.headers.get(CLIENT_HEADER) != "web"` → `HTTPException(403, "Missing client header")`.
- `_respond(response, user, session)`: sets the refresh cookie, sets `response.headers["Cache-Control"] = "no-store"` (explicit assignment, not setdefault), returns `AuthResponse(access_token=session.access_token, expires_in=session.expires_in, user=UserRead.model_validate(user))`.
- All `AuthError`s are converted by `_fail` to `HTTPException(error.status_code, error.detail)` → body `{"detail": "..."}`.

### 1.1 `POST /auth/signup` — no auth — `201` (decorator `status_code=201`), `response_model=AuthResponse`
Request body `SignupRequest`:
| field | type | constraints |
|---|---|---|
| `email` | str | `Field(max_length=320)` |
| `password` | str | `Field(max_length=256)` |

Handler order (`accounts.create_user`):
1. `validate_email`: normalized = `email.strip().lower()`; if `len(normalized) > 254` or not regex `^[^@\s]+@[^@\s]+\.[^@\s]+$` → `AuthError(422, "Enter a valid email address.")`.
2. `validate_password(password, normalized)`:
   - `len(password) < 10` → `422` `"Use a password with at least 10 characters."` (format: `f"Use a password with at least {MIN_PASSWORD_LENGTH} characters."`, MIN=10)
   - `len(password) > 128` → `422` `"Use a password with at most 128 characters."` (MAX=128)
   - `password.casefold()` in `_COMMON_PASSWORDS` or `len(set(password.casefold())) < 4` → `422` `"That password is too common. Pick something less guessable."`
   - email local part (before `@`, only if `len(local) >= 4`) contained in casefolded password → `422` `"The password should not contain your email name."`
3. Signup rules: if `not settings.signup_enabled` → `403` `"Sign-ups are closed on this server."`; if `settings.allowed_signup_email_set` non-empty and normalized email not in it → `403` `"This email address is not on the invite list."` (`allowed_signup_emails` is a comma-separated string; entries trimmed + casefolded).
4. Insert `User` (email=normalized, argon2id hash, `is_admin=False`, `is_active=True`, `onboarding_completed=False`, `token_version=0`, `failed_login_attempts=0`).
5. IntegrityError on flush → `409` `"An account with this email already exists."`
6. Also inserts a `Profile` row (`skills=[]`, `target_roles=[]`, `preferences={}`); commit.
7. `start_session` (§4) → sets cookie, `Cache-Control: no-store`, returns 201 body.

Success body `AuthResponse` (`201`):
```json
{"access_token": "<jwt>", "token_type": "bearer", "expires_in": 900, "user": {"id": 1, "email": "...", "is_admin": false, "onboarding_completed": false}}
```
- `token_type` default literal `"bearer"`; `expires_in = settings.access_token_expire_minutes * 60` (default 15*60 = 900).
- `Set-Cookie: openhunt_refresh=<raw>; HttpOnly; Max-Age=2592000; Path=/; SameSite=Strict` (+ `Secure` in production).

### 1.2 `POST /auth/login` — no auth — `200`, `response_model=AuthResponse`
Body `LoginRequest`: `email` (str, max_length 320), `password` (str, max_length 256).

`accounts.authenticate`:
- generic error constant (verbatim): `401` `"Invalid email or password, or the account is temporarily locked."`
- lookup by normalized email; unknown email **or** inactive user → run `burn_password_check` (argon2 timing dummy) → raise generic.
- if `locked_until` is set and in the future → burn → raise generic.
- wrong password: `failed_login_attempts += 1`; if `>= settings.max_failed_logins` (default 5): `locked_until = now + settings.lockout_minutes` (default 15 min) and reset attempts to 0; commit; raise generic.
- success: reset attempts, `locked_until = None`, rehash argon2 hash if needed, commit.

Then `start_session` → `_respond` (cookie + token + user). `200`.

### 1.3 `POST /auth/refresh` — auth: refresh **cookie** + `x-openhunt-client: web` header — `200`, `response_model=AuthResponse`
Order:
1. `_require_client_header` → `403` `"Missing client header"` (checked **before** reading the cookie; also 403 when no cookie at all).
2. `raw = request.cookies.get("openhunt_refresh")`; if falsy → `401` `"Not signed in"`.
3. `accounts.rotate_session(db, raw)` — on `AuthError` the cookie is deliberately **not** cleared (two-tab race: a stale request must not delete the fresh cookie).
4. Success → `_respond` (rotated cookie + new access token).

`rotate_session` semantics (exact):
- `invalid = AuthError(401, "Your session has expired. Please sign in again.")`
- lookup `RefreshToken` by `sha256(raw).hexdigest()`; not found → invalid.
- if `revoked_at` is not None:
  - if `now - revoked_at > 10` seconds (`REUSE_GRACE_SECONDS = 10`): revoke the whole `family_id` (all non-revoked rows), commit. → invalid
  - else (within grace): → invalid without family revocation.
- if `expires_at <= now` → invalid.
- user missing or inactive → invalid.
- otherwise: mark row `revoked_at = now`, insert a new `RefreshToken` (same `family_id`, new raw/hash, expires in `refresh_token_days`), commit, return user + session.

### 1.4 `POST /auth/logout` — auth: `x-openhunt-client: web` header only (no bearer required) — `204`
1. `_require_client_header` → `403` `"Missing client header"`.
2. `accounts.revoke_by_raw_token(db, cookie)`: if cookie missing/empty → no-op (still 204). Else find by sha256 hash; if found → revoke its whole family (all non-revoked rows of `family_id`), commit.
3. `_clear_refresh_cookie` → `204`, empty body, with middleware `Cache-Control: no-store`.

### 1.5 `POST /auth/logout-all` — auth: **bearer** (`get_current_user`) — `204`
1. `accounts.revoke_all_sessions(db, user)`: `user.token_version += 1`; revoke all non-revoked refresh tokens of the user. `db.commit()`.
2. `_clear_refresh_cookie` → `204`.
3. Old access tokens die immediately (token_version check in `get_current_user`).

### 1.6 `GET /auth/me` — auth: bearer — `200`, `response_model=UserRead`
Returns `UserRead` for the token's user: `{"id": int, "email": str, "is_admin": bool, "onboarding_completed": bool}`. No other fields.

### 1.7 `POST /auth/onboarding/complete` — auth: bearer — `200`, `response_model=UserRead`
Sets `user.onboarding_completed = True`, commit, refresh, return `UserRead`. No body. No error cases beyond auth.

### 1.8 `POST /auth/change-password` — auth: bearer — `200`, `response_model=AuthResponse`
Body `ChangePasswordRequest`: `current_password` (str, max_length 256), `new_password` (str, max_length 256).

`accounts.change_password` order:
1. `verify_password(current_password, user.password_hash)` fails → `403` `"Your current password is not correct."`
2. `validate_password(new_password, user.email)` → the four 422 password messages of §1.1 (uses the **user's own stored email** for the "contains email name" rule).
3. `current_password == new_password` → `422` `"Choose a password you have not used for this account just now."`
4. Set `password_hash = argon2(new)`, `password_changed_at = now`, `revoke_all_sessions` (`token_version += 1`, revoke all refresh tokens), commit.
5. Handler then `db.refresh(user)` and `start_session` → `_respond` → new refresh cookie + fresh `AuthResponse`. Old access token is dead the moment this commits (new token has the incremented `ver`).

### 1.9 `DELETE /auth/account` — auth: bearer — `204`
Body `DeleteAccountRequest`: `password` (str, max_length 256).
1. `verify_password(payload.password, user.password_hash)` fails → `403` `"Your password is not correct."` (note: different string than change-password's).
2. `db.delete(user)`; commit (children die via DB `ON DELETE CASCADE`: refresh_tokens, profile, cv_documents, gmail_connections, tracked_gmail_threads, notification_outbox, emails, applications).
3. `_clear_refresh_cookie` → `204`.

### Bearer dependency (`core/auth.py`, used by every protected endpoint)
```python
bearer_scheme = HTTPBearer(auto_error=False)
```
`get_current_user` raises exactly:
```python
HTTPException(status_code=401, detail="Valid bearer token required", headers={"WWW-Authenticate": "Bearer"})
```
when: no `Authorization: Bearer <token>` header; JWT fails HS256 verification / expired / missing required claims; `typ != "access"`; user id not an int; user row missing; `user.is_active == False`; or token claim `ver` != `user.token_version`.

JWT format (`core/security.py`):
- Algorithm `HS256`, key = `settings.secret_key` (required env var, no default).
- Claims: `sub` = `str(user.id)`, `ver` = `user.token_version` (int), `typ` = `"access"`, `iat` = now (UTC, epoch), `exp` = now + `settings.access_token_expire_minutes` (default 15 min), `jti` = `uuid4().hex`.
- Decode options: `{"require": ["exp", "sub", "typ"]}`, `algorithms=["HS256"]`; after decode, `typ` must equal `"access"`.

`require_admin` (companies POST only): non-admin → `403` `"Admin access required"`.

---

## 2. Module `routes/companies.py` — prefix `/companies`, tag `companies`

### 2.1 `GET /companies` — auth: bearer (any user) — `200`, `response_model=list[CompanyRead]`
All companies ordered by `Company.name` ascending. No pagination.
`CompanyRead`: `{"id": int, "name": str, "ats_type": str, "ats_slug": str, "website": str|null}` (from_attributes; snake_case).

### 2.2 `POST /companies` — auth: bearer **+ admin** (`require_admin`) — `201`, `response_model=CompanyRead`
Body `CompanyCreate`:
| field | type | constraints |
|---|---|---|
| `name` | str | `min_length=1, max_length=255` |
| `ats_type` | Literal | `"greenhouse" | "lever" | "ashby" | "workable"` |
| `ats_slug` | str | `Field(pattern=r"^[A-Za-z0-9._-]{1,255}$")` |
| `website` | str \| null | optional, `default=None`, `max_length=2048` |

Behavior: `Company(**payload.model_dump())`, insert.
- Non-admin → `403` `"Admin access required"`.
- IntegrityError (unique `name`, or unique `(ats_type, ats_slug)`) → rollback → `409` `"A company with this name or ATS board slug already exists"`.
- Success: `201` `CompanyRead`.

---

## 3. Module `routes/cv.py` — prefix `/profile/cv`, tag `cv`

One `CvDocument` row per user (unique `user_id`), file bytes stored in Postgres.

### 3.1 `PUT /profile/cv` — auth: bearer — `200`, `response_model=CvRead` — **async handler; raw-body upload (NOT multipart)**
Request: body = raw file bytes; original filename in header `X-Filename` (optional; lookup `request.headers.get("x-filename")`).

Size limit: `settings.cv_max_bytes` (default `3_000_000`).
1. `_read_limited_body` (async):
   - If `Content-Length` header present, is all digits, and `> cv_max_bytes` → `413` `"The file is too large."`
   - Otherwise stream the body, abort with `413` `"The file is too large."` as soon as accumulated total exceeds the limit.
2. `_store` (runs via `run_in_threadpool`):
   - empty body → `CvError("The file is empty.")` → `422` `"The file is empty."`
   - `detect_kind(data)`:
     - starts with `%PDF-` → `pdf`; starts with `PK\x03\x04` → `docx`; no NUL byte in first 4096 bytes → `text`;
     - else → `CvError("Upload a PDF, a Word (.docx) file, or a plain text file.")` → `422`.
   - `extract_text(kind, data)` errors → `422` with the CvError message verbatim:
     - PDF: `"This PDF is password protected. Remove the password and upload it again."` / `"Could not read this PDF. Try exporting it again or upload a .docx."`
     - DOCX: `"This Word file is too large to read."` (word/document.xml > 15,000,000 bytes) / `"This does not look like a Word (.docx) document."` / `"Could not read this Word file."`
     - text: UTF-8 decode, fallback latin-1.
   - Text is normalized (collapse spaces/tabs, `"\n"` around newlines, max 3 consecutive newlines → 2, strip) and truncated to 60,000 chars; PDF extraction uses at most the first 12 pages.
   - `len(text.strip()) < 40` → `422` `"No readable text was found. Scanned images are not supported; upload a text-based PDF or a .docx."`
   - Upsert the single `CvDocument` for the user: `filename = _safe_filename(x_filename_header, kind)`, `content_type = content_type_for(kind)`, `size_bytes = len(data)`, `data`, `extracted_text = text`; commit; refresh.
3. Response `200` `CvRead`:
```json
{"filename": "...", "content_type": "...", "size_bytes": 123, "uploaded_at": "2026-01-01T...Z", "text_characters": 456, "suggestions": {"full_name": "Jane Example"|null, "skills": ["Python", "..."]}}
```
- `text_characters` = `len(document.extracted_text)` (post-truncation, pre-strip? no: the stored normalized text length).
- `content_type_for`: `pdf` → `"application/pdf"`, `docx` → `"application/vnd.openxmlformats-officedocument.wordprocessingml.document"`, `text` → `"text/plain; charset=utf-8"`.
- `suggestions.full_name` heuristic: first of the first 6 non-empty lines that title-cases to `[A-Z][A-Za-z'’.-]+(?: [A-Z][A-Za-z'’.-]+){1,3}` fully, is not in `{"curriculum vitae","resume","résumé","cv","profile","summary","contact"}`, contains no digit. UPPERCASE lines are title-cased first.
- `suggestions.skills`: skills whose label (word-boundary, case-insensitive, spaces/space-hyphen flexible) appears in the extracted text; labels are the canonical list in `services/cv.py` (dash tokens rendered with spaces, e.g. `C++`, `C#`, `.NET`, `Next.js`, `CI/CD`, `Machine Learning`, `Power BI`, `GitHub Actions`, `GitLab CI`, `React-Native` → `React Native`, `Scikit-learn`, `Deep-Learning` → `Deep Learning`, `Computer-Vision` → `Computer Vision`, `Raspberry-Pi` → `Raspberry Pi`, ...). Full token list (space-separated in source): `Python JavaScript TypeScript Java Kotlin Swift Go Golang Rust Ruby PHP Scala Elixir Dart Perl Lua Haskell C++ C# .NET Bash PowerShell SQL NoSQL GraphQL HTML CSS Sass React Next.js Vue Nuxt Angular Svelte Redux Tailwind Bootstrap jQuery Node.js Express NestJS Django Flask FastAPI Spring Laravel Rails Symfony ASP.NET React-Native Flutter Android iOS SwiftUI Jetpack PostgreSQL MySQL SQLite MongoDB Redis Cassandra DynamoDB Elasticsearch Kafka RabbitMQ Snowflake BigQuery Redshift AWS Azure GCP Docker Kubernetes Terraform Ansible Jenkins GitHub-Actions GitLab-CI CI/CD Linux Nginx Prometheus Grafana Pandas NumPy SciPy Scikit-learn TensorFlow PyTorch Keras OpenCV MediaPipe Spark Hadoop Airflow dbt Tableau Power-BI Machine-Learning Deep-Learning NLP LLM Computer-Vision MLOps Git REST gRPC WebSockets OAuth JWT Microservices Agile Scrum Jira Figma Selenium Cypress Playwright Jest Pytest Unity Unreal Godot GDScript Blender OpenGL Vulkan Arduino Raspberry-Pi Embedded FPGA Solidity`.

`_safe_filename(raw, kind)` (exact algorithm):
1. `name = PurePosixPath(unquote(raw or "").replace("\\", "/")).name`
2. `name = re.sub(r"[^A-Za-z0-9._ -]", "_", name).strip(" .")[:120]`
3. `extension = {"pdf": ".pdf", "docx": ".docx", "text": ".txt"}[kind]`
4. if empty → `name = "cv"`
5. if not `name.lower().endswith(extension)`: `name = f"{name.rsplit('.', 1)[0] if '.' in name else name}{extension}"`

### 3.2 `GET /profile/cv` — auth: bearer — `200`, `response_model=CvRead | None`
Returns the `CvRead` object of the user's stored CV, or JSON `null` (HTTP 200, empty-ish body `null`) when none.

### 3.3 `GET /profile/cv/download` — auth: bearer — `200` (raw bytes) / `404`
- None stored → `404` `"No CV uploaded"`.
- Success: `Response(content=document.data, media_type=document.content_type, headers={...})`:
  - `Content-Disposition: attachment; filename*=UTF-8''<urllib.parse.quote(document.filename)>` (RFC 5987 percent-encoding)
  - `X-Content-Type-Options: nosniff`
  - `Cache-Control: private, no-store`
- `media_type` is the stored content type (`application/pdf` / docx type / `text/plain; charset=utf-8`).

### 3.4 `DELETE /profile/cv` — auth: bearer — `204`
Deletes the row if present; always `204` (idempotent, even with nothing stored). Empty body.

---

## 4. Auth/session internals (needed to reproduce responses exactly)

### 4.1 `Session_` = `(access_token, refresh_token, expires_in)`
`start_session(db, user)`:
- new refresh family: `family_id = str(uuid4())`.
- `_issue_refresh`: `raw = secrets.token_urlsafe(48)` (64 URL-safe chars); stored `token_hash = sha256(raw).hexdigest()`; `expires_at = now + settings.refresh_token_days` days.
- commit; return `access_token = create_access_token(str(user.id), token_version=user.token_version)`, `expires_in = settings.access_token_expire_minutes * 60` (900 default).

### 4.2 Refresh-token table semantics
- One row per issued token; `token_hash` unique; `family_id` groups a login's rotation chain; `revoked_at` NULL until rotated/revoked.
- `revoke_family(family_id)`: `UPDATE refresh_tokens SET revoked_at = now WHERE family_id = ? AND revoked_at IS NULL`.
- `revoke_by_raw_token(raw)`: no-op when raw missing; else revoke family of the hashed row.
- `revoke_all_sessions(user)`: `token_version += 1` + revoke all user's non-revoked tokens.

### 4.3 Password hashing
- Argon2id, params: `time_cost=2, memory_cost=19456, parallelism=1` (19 MiB).
- Legacy `scrypt$...` hashes still verify (scrypt n=2**14, r=8, p=1) and are rehashed on next successful login (`password_needs_rehash`).

---

## 5. Module `routes/dashboard.py` — no prefix, tag `dashboard`

### 5.0 `ApplicationStatus` (shared enum; values verbatim, lowercase)
`new`, `shortlisted`, `drafted`, `applied`, `replied`, `interview`, `rejected`, `offer`, `skipped`.
Used in query params, JSON bodies, and responses as these strings.

### 5.1 `GET /roles` — auth: bearer — `200`, `response_model=list[dict[str, str]]`
`catalog()` → `[{"key": ..., "label": ...}, ...]`, 18 entries in this exact order:
1. `backend` — `Backend`
2. `frontend` — `Frontend`
3. `full-stack` — `Full-stack`
4. `software-engineer` — `Software engineer (general)`
5. `mobile` — `Mobile`
6. `devops` — `DevOps, SRE and cloud`
7. `data` — `Data and analytics`
8. `ml-ai` — `Machine learning and AI`
9. `qa` — `QA and testing`
10. `security` — `Security`
11. `design` — `Product design and UX`
12. `product` — `Product and project management`
13. `engineering-management` — `Engineering management`
14. `support` — `Technical support and solutions`
15. `devrel-docs` — `Developer relations and technical writing`
16. `embedded` — `Embedded and hardware`
17. `game` — `Game development`
18. `web3` — `Blockchain and web3`

### 5.2 `GET /jobs` — auth: bearer — `200`, `response_model=list[JobDashboardRead]`
Query params (names exactly):
| name | type | default | constraints |
|---|---|---|---|
| `source` | str \| None | None | — |
| `company_id` | int \| None | None | — |
| `seniority` | str \| None | None | case-insensitive compare vs `coalesce(jobs.seniority,'')` |
| `new_today` | bool | `False` | first_seen_at >= UTC midnight today |
| `status` | ApplicationStatus \| None | None | filters on the user's application status |
| `tracked` | bool | `False` | only jobs with an application row for the user |
| `include_excluded` | bool | `False` | include score-0 jobs |
| `limit` | int \| None | None | `Query(ge=1, le=500)` |
| `offset` | int | `0` | `Query(ge=0)` |

Behavior (in order):
1. Select active jobs (`jobs.is_active = true`), left-joined to `companies` (name) and to the **user's** application (status). Light columns only (never `description`).
2. Apply the filters above (all optional, all AND).
3. Score every returned row against the user's scoring profile (§5.9) using an **in-process cache** (`_SCORE_CACHE`, limit 60,000 entries; cleared wholesale when exceeded). Cache key = (profile fingerprint, job id, title, seniority, location, tags tuple, md5 of stored signals JSON).
4. `keep_excluded = include_excluded or tracked`. `excluded_count` = number of rows scoring 0.
5. Sort: score descending, then `first_seen_at` descending (newest first).
6. Response headers (exact names):
   - `X-Total-Count: <len(ranked)>` (count AFTER exclusions)
   - `X-Excluded-Count: <excluded_count>`
7. Page slice: `ranked[offset : offset + (limit or (500 if tracked else 50))]`.
8. Each item `JobDashboardRead`:
```json
{"id":1,"title":"...","source":"greenhouse","url":"...","company":"Acme"|null,"company_id":1|null,
 "location":"..."|null,"seniority":"..."|null,"description":null,"tags":["..."],
 "posted_at":"...Z"|null,"first_seen_at":"...Z","score":35,"score_reasons":["role match"],
 "status":"new"}
```
   - `description` is always `null` in the list (full text only in `GET /jobs/{id}`).
   - `tags` defaults to `[]` when the DB array is NULL.
   - `status` is the user's application status, defaulting to `"new"` when not tracked.

### 5.3 `GET /jobs/{job_id}` — auth: bearer — `200`, `response_model=JobDetailRead` / `404`
- `job_id: int` path param (non-int → 422 validation error).
- Row not found (job id unknown) → `404` `{"detail": "Job not found"}`. Note: no `is_active` filter here — inactive jobs are still fetchable by id.
- Score computed like §5.2 (no cache; recomputed each time). If the job's stored signals are stale/missing they are recomputed from the description and **written back to the DB (`db.commit()`)** as a side effect.
- Response `JobDetailRead` = `JobDashboardRead` plus:
  - `description`: full job description text (or `null`)
  - `employment_type`: string|null
  - `salary_text`: string|null
  Field order in JSON: id, title, source, url, company, company_id, location, seniority, description, tags, posted_at, first_seen_at, score, score_reasons, status, employment_type, salary_text.

### 5.4 `PATCH /jobs/{job_id}/status` — auth: bearer — `200`, `response_model=JobDashboardRead`
Body `ApplicationStatusUpdate`: `{"status": "<one of the 9 lowercase values>"}` (invalid value → 422 validation).
Behavior:
1. Job missing → `404` `{"detail": "Job not found"}`.
2. Find the user's application; create one if absent (`status = payload.status`), else update `status`.
3. If `payload.status == "applied"` and `application.applied_at is None` → `applied_at = now` (UTC).
4. `enqueue_status_change(db, user_id, job, company_name, old_status, new_status)`: **only if** old != new AND Telegram is configured (`settings.telegram_bot_token` and `settings.telegram_chat_id` both non-empty) → insert `notification_outbox` row, `event_type = "application_status"`, payload `{"title": job.title, "company": company or "Company", "url": job.url, "old_status": old.value or "not tracked", "new_status": new.value}`. No background task; the outbox is drained by a scheduled job outside the API.
5. Commit, refresh application.
6. Response: `JobDashboardRead` for the job (company name re-queried; `description: null`; user's scoring profile; status = the new application status).

### 5.5 `GET /profile` — auth: bearer — `200`, `response_model=ProfileRead`
Reads the user's `profile` row. If absent, all defaults. `ProfileRead` fields (snake_case, exact):
```json
{"skills": [], "target_roles": [], "seniority": null, "years_experience": null, "country": null, "timezones": [],
 "work_authorizations": [], "allowed_seniority": [], "custom_title_keywords": [],
 "full_name": null, "headline": null, "summary": null, "projects": []}
```
- `skills`, `target_roles`, `seniority` come from dedicated columns; the rest from the JSONB `preferences` dict with keys `years_experience`, `country`, `timezones` (default `[]`), `work_authorizations` (`[]`), `allowed_seniority` (`[]`), `custom_title_keywords` (`[]`), `full_name`, `headline`, `summary`, `projects` (`[]`).

### 5.6 `PUT /profile` — auth: bearer — `200`, `response_model=ProfileRead`
Body `ProfileUpdate` (same fields as `ProfileRead`):
| field | type | constraints / default |
|---|---|---|
| `skills` | list[str] | `default_factory=list`, `max_length=100` (list length) |
| `target_roles` | list[str] | `default_factory=list`, `max_length=30` |
| `seniority` | str \| null | `None` |
| `years_experience` | int \| null | optional; 0..80; omitted keeps stored value, `null` clears it |
| `country` | str \| null | `None` |
| `timezones` | list[str] | `default_factory=list`, `max_length=30` |
| `work_authorizations` | list[str] | `default_factory=list`, `max_length=30` |
| `allowed_seniority` | list[str] | `default_factory=list`, `max_length=10` |
| `custom_title_keywords` | list[str] | `default_factory=list`, `max_length=20` |
| `full_name` | str \| null | `None`, `max_length=200` |
| `headline` | str \| null | `None`, `max_length=300` |
| `summary` | str \| null | `None`, `max_length=1200` |
| `projects` | list[ProfileProject] | `default_factory=list`, `max_length=10` |

`ProfileProject`: `name` (str, `min_length=1, max_length=200`), `description` (str, default `""`, `max_length=600`), `url` (str, default `""`, `max_length=2048`).

Behavior (upsert; creates the profile row if absent):
1. `split_role_values(payload.target_roles)` → `(known_keys, legacy_text)`: each value trimmed + casefolded; known role-family keys stored as the selection, everything else treated as legacy free text.
2. Keywords = `payload.custom_title_keywords + legacy_text`; each `item.strip()[:60]`; deduped case-insensitively; stored as `preferences["custom_title_keywords"]`.
3. Columns: `skills = payload.skills`, `target_roles = known_keys`, `seniority = payload.seniority`.
4. `preferences` updated with `country`, `timezones`, `work_authorizations`, `allowed_seniority`, `custom_title_keywords` — **always overwritten** with the request values.
5. **Partial-update semantics**: `years_experience`, `full_name`, `headline`, `summary` and `projects` are only written when the client **sent** the field; omitted fields keep their stored value. Explicit `years_experience: null` clears it. `projects` are stored as `[{"name","description","url"}]` dicts.
6. Commit, refresh, return `ProfileRead` (same shape as GET).

### 5.7 `GET /stats` — auth: bearer — `200`, `response_model=DashboardStats`
Per-source aggregates over active jobs, left-joined to the user's applications:
- `applied` counts statuses in {`applied`, `replied`, `interview`, `offer`}
- `replies` counts {`replied`, `interview`, `offer`}
- `interviews` counts {`interview`, `offer`}
Sources ordered by `source` ascending.
```json
{"jobs_found": 120, "applied": 5, "replies": 2, "interviews": 1,
 "by_source": [{"source": "greenhouse", "jobs_found": 40, "applied": 2, "replies": 1, "interviews": 0}, ...]}
```

### 5.8 Response models
`JobDashboardRead` — fields with types:
`id: int`, `title: str`, `source: str`, `url: str`, `company: str|null`, `company_id: int|null`, `location: str|null`, `seniority: str|null`, `description: str|null`, `tags: list[str]`, `posted_at: datetime|null`, `first_seen_at: datetime`, `score: int`, `score_reasons: list[str]`, `status: ApplicationStatus` (string).
`JobDetailRead` adds `employment_type: str|null`, `salary_text: str|null`.

### 5.9 Scoring (affects `score` and `score_reasons` bytes in responses)
`score_job(job, profile) -> (score 0..100, reasons list[str])`:
- Stored `signals` JSONB (per job, computed from listing text by `extract_signals`, `{"v": 2, "country": [...], "tz": [{"c": clause, "z": [zones]}], "auth": [...], "terms": [...], "seniority": [...], "experience_years_required": int|null}`). Version-1 blobs are refreshed from job text when dashboard rankings are built.
- Exclusion reasons (score 0, verbatim strings, in this order):
  1. title doesn't match selected role types / keywords → `"excluded: title does not match your selected role types"`
  2. disallowed seniority words in the title, explicit description signals, exact seniority tags, or `job.seniority` (senior|staff|principal|lead), minus `allowed_seniority` → `"excluded: seniority not allowed (" + ", ".join(sorted(levels)) + ")"`
  3. when both candidate experience and a minimum requirement in the description or tags are known, required years exceed candidate years → `"excluded: experience requirement exceeds your experience (N years required, M years available)"`
  4. profile country set and job has country-restriction clauses, none matching → `"excluded: country restriction does not include your country"`
  5. profile timezones set and a timezone clause's mentioned zones don't intersect → `"excluded: timezone restriction does not match your timezones"`
  6. profile work_authorizations set and a required region doesn't match → `"excluded: work-authorization requirement is not in your profile"`
- Otherwise additive: role match `+35` (reason `"role match"`); tech-stack ∩ job tags overlap `+min(30, 10*n)` (reason `"tech overlap: <a, b>"` sorted, comma-space joined); remote-friendly `+15` (reason `"remote-friendly"`; job.remote flag or "remote" in location); plus `min(10, 2*n)` silent points for profile skills mentioned in stored signal terms/description. Clamp to 0..100.
- Dashboard scoring profile: `preferred_roles = profile.target_roles` (empty = every tech role), `custom_title_keywords` from preferences, `tech_stack = {s.casefold() for s in profile.skills}`, `allowed_seniority`, `country`, `timezones`, `work_authorizations` from preferences, and optional `years_experience`; `remote_only = True` (hardcoded). Unknown candidate experience does not exclude jobs.

---

## 6. Module `routes/discovery.py` — prefix `/discovery`, tag `discovery`

### 6.1 `GET /discovery` — auth: bearer — `200`, `response_model=DiscoveryStatus`
Providers (exact order and budgets):
1. `serpapi` — `configured = bool(settings.serpapi_api_key)`, `Budget(monthly=settings.serpapi_monthly_cap)` (default 250)
2. `serper` — `configured = bool(settings.serper_api_key)`, `Budget(daily=settings.serper_daily_cap, total=settings.serper_total_cap)` (defaults 20 / 2000)
3. `commoncrawl` — `configured = settings.commoncrawl_enabled` (default True), `Budget()` (no caps)

`ProviderBudgetRead`:
```json
{"name": "serpapi", "configured": true, "used_today": 0, "daily_cap": null, "used_this_month": 12,
 "monthly_cap": 250, "used_total": 40, "total_cap": null, "remaining_now": 238}
```
- `daily_cap` / `monthly_cap` / `total_cap`: int|null (None = not limited).
- `remaining_now`: `null` when the provider has no caps at all (commoncrawl), else `max(0, min(over the non-null (cap - used)) )` computed from the `api_usage` table (per provider per day counters; "month" = current calendar month from the 1st, UTC).

Discovery status body:
```json
{"providers": [...], "added_total": 5, "rejected_total": 9, "last_run_at": "...Z"|null,
 "last_run": {...}|null, "recent_candidates": [...]}
```
- `added_total` / `rejected_total`: counts of `discovery_candidates` rows with `status == "added"` / `"rejected"` (global, not per user).
- `last_run_at` / `last_run`: latest `events` row with `entity_type == "discovery"` and `action == "run_completed"` → `occurred_at` / `details` (JSONB object); `null` when none.
- `recent_candidates`: 50 most recent candidates by `found_at` desc:
```json
{"ats_type": "greenhouse", "ats_slug": "acme", "source": "serpapi", "status": "added",
 "reason": null, "company_id": 3|null, "found_at": "...Z"}
```

---

## 7. Module `routes/integrations.py` — prefix `/integrations`, tag `integrations`

### 7.1 `GET /integrations/gmail` — auth: bearer — `200`, `response_model=GmailStatus`
```json
{"connected": false, "gmail_address": null, "tracked_threads": 0,
 "oauth_configured": false, "telegram_alerts_enabled": false}
```
- `connected`: a `gmail_connections` row exists for the user with `gmail_address != "pending"`.
- `gmail_address`: that address, else `null`.
- `tracked_threads`: count of `tracked_gmail_threads` rows for the user.
- `oauth_configured`: `settings.gmail_client_id AND gmail_client_secret AND gmail_redirect_uri` all non-empty.
- `telegram_alerts_enabled`: `bool(telegram_bot_token and telegram_chat_id)`.

### 7.2 `GET /integrations/gmail/connect` — auth: bearer — `200` / `503`
- Starts OAuth: creates/updates the user's `gmail_connections` row (placeholder `gmail_address="pending"`), stores `oauth_state_hash = sha256(state)` and `oauth_state_expires_at = now + 10 minutes`; commits.
- Returns `{"authorization_url": "https://accounts.google.com/o/oauth2/v2/auth?client_id=...&redirect_uri=...&response_type=code&scope=openid+email+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.metadata&access_type=offline&prompt=consent&include_granted_scopes=true&state=..."}`.
- `GmailError` → `503` `{"detail": "<error message>"}` — notably `"Gmail OAuth is not configured on this server."` when client id/secret/redirect_uri are unset.

### 7.3 `GET /integrations/gmail/callback` — **no auth** — `303` redirect
Query params (all optional): `state` (`max_length=200`), `code` (`max_length=4096`), `error` (`max_length=100`).
Behavior:
- If `state` and `code` present and `error` absent → attempt `finish_oauth` (validates state hash + TTL, exchanges the code for tokens at Google, verifies the userinfo email, stores Fernet-encrypted tokens). Any `GmailError` is logged (warning), never surfaced to the client.
- Redirect: `303 See Other` to `f"{settings.web_app_url.rstrip('/')}/account?gmail={'connected' if success else 'error'}"`. `settings.web_app_url` default `"http://localhost:3000"`.

### 7.4 `GET /integrations/gmail/threads` — auth: bearer — `200`, `response_model=list[GmailThreadRead]`
Query: `limit` — int, `Query(default=25, ge=1, le=50)`.
- No connected account (or only `"pending"`) → `409` `"Connect a Gmail account first."`
- Calls Gmail API (`threads?labelIds=SENT&maxResults=min(max(limit,1),50)` with token auto-refresh on 401; metadata-only scope). Filters to threads where a SENT-labeled message's From matches the connected address. For each: newest message by `internalDate`; commits token refreshes.
- `GmailError` → `502` `{"detail": "<message>"}` — verbatim possibilities include: `"Gmail API request failed."`, `"Gmail API returned HTTP <code>."`, `"Gmail returned a thread without messages."`, `"Gmail authorization expired; reconnect the account."`, `"Stored Gmail credentials cannot be decrypted; check SECRET_KEY."`, `"Google OAuth request failed."`, `"Google OAuth returned an invalid token response."`, `"Google did not return a refreshed access token."`, `"Gmail API returned an invalid response."`, `"Google did not verify the connected Gmail address."`, `"Could not verify the connected Google account."`
- Item shape `GmailThreadRead`:
```json
{"thread_id": "abc123", "subject": "..."|"(No subject)", "last_message_at": 1760000000000,
 "tracked": false, "tracked_id": null, "application_id": null}
```
  - `last_message_at`: Gmail `internalDate` **in milliseconds** (int).
  - `subject` falls back to the literal `"(No subject)"`.
  - `tracked` / `tracked_id` / `application_id` from the user's `tracked_gmail_threads` rows.

### 7.5 `GET /integrations/gmail/applications` — auth: bearer — `200`, `response_model=list[GmailApplicationRead]`
Trackable applications: the user's applications whose status is one of `applied, replied, interview, rejected, offer` (NOT `new`/`shortlisted`/`drafted`/`skipped`), joined to jobs and companies, ordered by `applied_at desc NULLS LAST, job.title asc`, limit 200.
```json
[{"id": 7, "job_id": 3, "title": "Backend Engineer", "company": "Acme"|null, "status": "applied"}]
```
Note: does **not** require a Gmail connection (no 409 here).

### 7.6 `POST /integrations/gmail/threads` — auth: bearer — `201`, `response_model=TrackedGmailThreadRead`
Body `TrackGmailThreadRequest`:
| field | type | constraints |
|---|---|---|
| `thread_id` | str | `min_length=1, max_length=255, pattern=r"^[A-Za-z0-9_-]+$"` |
| `application_id` | int | `Field(gt=0)` |

Behavior:
1. No connected account → `409` `"Connect a Gmail account first."`
2. `application_id` not an application of this user → `422` `"Application not found for this account."` (`GmailValidationError` → 422).
3. If a tracked row for `(user, thread_id)` already exists → update its `application_id`, return it (`200` semantics but status `201` per decorator; body `TrackedGmailThreadRead`).
4. Otherwise fetch the thread; if no message was sent **from** the connected address → `422` `"Only a thread containing mail sent from this Gmail account can be tracked."`
5. Insert row (`last_seen_internal_date` = max internalDate of the thread's messages, 0 if none), commit, refresh.
6. Other `GmailError`s → `502` `{"detail": "<message>"}`.
Response: `{"id": int, "thread_id": str, "application_id": int}`.

### 7.7 `DELETE /integrations/gmail/threads/{tracked_id}` — auth: bearer — `204`
`tracked_id: int` path param. Row missing **or owned by someone else** → `404` `"Tracked Gmail thread not found."`. Else delete, commit → `204`.

### 7.8 `DELETE /integrations/gmail` — auth: bearer — `204`
Deletes, in one commit: all `emails` rows of the user, all `tracked_gmail_threads` rows of the user, the `gmail_connections` row(s) of the user. Always `204`.

---

## 8. Module `routes/drafts.py` — no prefix, tag `drafts`

One `documents` row per application (unique `application_id`), storing `cover_letter` (text|null) and `answers` JSONB `{"items": {...}, "generated_by": "...", "warnings": [...]}`.

### 8.1 `GET /jobs/{job_id}/draft` — auth: bearer — `200`, `response_model=DraftRead` / `404`
1. Job missing → `404` `{"detail": "Job not found"}`.
2. No application for (user, job) or no document → `404` `{"detail": "No draft yet for this job"}`.
3. `DraftRead`:
```json
{"job_id": 3, "cover_letter": "...", "answers": {"why_this_role": "..."}, "generated_by": "template",
 "warnings": [], "updated_at": null}
```
- `answers`: `{"<key>": "<value>"}` from `answers["items"]` (stringified keys/values).
- `generated_by`: from `answers["generated_by"]`, default literal `"unknown"`.
- `warnings`: from `answers["warnings"]` (stringified), default `[]`.
- **`updated_at` is ALWAYS `null`** — the schema has the field but `_read()` never populates it. Reproduce as `null`.

### 8.2 `POST /jobs/{job_id}/draft` — auth: bearer — `200`, `response_model=DraftRead`
Query param: `use_ai` — bool, default `True`.
Behavior (order):
1. Job missing → `404` `{"detail": "Job not found"}`. Company name looked up (nullable).
2. CV text: `extracted_text` of the user's CvDocument, or `""`.
3. Build `DraftProfile` from the user's profile row: `full_name`/`headline`/`summary` from preferences (None when unset), `skills`, `target_roles`, `projects` (only dict items with a non-empty `name`, normalized to `{"name","description","url"}` string fields), `cv_excerpt = cv_text`.
4. `generate_draft(db, job.title, company_name, job.description, profile, use_ai=use_ai)`:
   - Always compute the deterministic `template_draft` first (`generated_by="template"`; paragraphs: greeting `Dear Hiring Team{ at Company}`/`Dear Hiring Team,`, intro with summary/headline, matched-skills line (up to 6, joined `", "`), `Work I would point to: ...` for up to 2 projects, closing line, `Best regards,` + optional name; answers `why_this_role` and/or `relevant_experience` when facts exist; `warnings = profile_warnings(profile)`: verbatim strings `"Add your full name in Profile so the letter can be signed."`, `"Add a short summary in Profile to make the letter more specific."`, `"Add one or two projects in Profile so the letter can point to real work."`).
   - If `use_ai` and an AI provider answers: `generated_by = "{provider}:{model}"`, letter = AI text, `answers` = template's fact-only answers, `warnings` = template warnings + up to 5 `"Check this claim, it is not in your profile: <claim>"` lines, or + `"The automatic fact check could not run. Read the letter carefully."` when the checker can't run. AI unavailable → silently the template.
   - Job description is HTML-stripped and truncated to 3500 chars before any AI call; CV excerpt is contact-redacted (emails → `[email]`, phones → `[phone]`) and truncated to 4000 chars.
5. Get-or-create the user's application for the job (created with `status = "new"`, flushed). `old_status` captured before mutation.
6. If `application.status in ("new", "shortlisted")` → set `application.status = "drafted"`.
7. `enqueue_status_change(...)` — same outbox semantics as §5.4 (only when Telegram configured and old != new).
8. Get-or-create the `documents` row; store `{cover_letter, answers: {"items", "generated_by", "warnings"}}`; commit; refresh.
9. Return `DraftRead` (see §8.1; `updated_at` always `null`).

### 8.3 `PUT /jobs/{job_id}/draft` — auth: bearer — `200`, `response_model=DraftRead`
Body `DraftUpdate`:
| field | type | constraints |
|---|---|---|
| `cover_letter` | str | `max_length=20000` |
| `answers` | dict[str, str] | `default_factory=dict` |

Behavior:
1. Job missing → `404` `{"detail": "Job not found"}`.
2. Get-or-create application (status stays `new` if just created — **no** DRAFTED promotion here, no status-change outbox).
3. Get-or-create the document; preserve previous `answers["warnings"]`; store with `generated_by = "edited"`.
4. Commit, refresh, return `DraftRead`.

---

## 9. Module `routes/jobs.py` — ⚠️ DEFINED BUT **NOT MOUNTED** (dead code)

`router = APIRouter(prefix="/jobs", tags=["jobs"])` defines:
- `GET /jobs/health` → `{"status": "ok"}`
- `POST /jobs/score` (body `JobScoreRequest`, response `JobScoreResponse`)

It is exported from `app/api/routes/__init__.py` (`auth_router`, `jobs_router`) but `main.py` **never calls `app.include_router(jobs_router)`**, and no test references `/jobs/score` or `/jobs/health`. **These endpoints do not exist on the running API** — the live `/jobs...` paths all belong to dashboard.py and drafts.py. The Rust rewrite should NOT implement them (or implement and leave unmounted, for fidelity).

For completeness, the dead schemas:
- `JobScoreRequest`: `job: JobPost`, `profile_tech_stack: list[str]`, `preferred_roles: list[str] = []`, `allowed_seniority: list[str] = []`, `profile_country: str|None = None`, `profile_timezones: list[str] = []`, `profile_work_authorizations: list[str] = []`.
- `JobPost`: `title: str`, `company: str`, `location: str`, `remote: bool = False`, `source: str`, `url: str`, `description: str`, `skills: list[str] = []`, `seniority: str|None = None`.
- `JobScoreResponse`: `{"score": int, "reasons": list[str] = []}`.
- Handler defaults `preferred_roles` to `["backend", "full-stack"]` when empty.

---

## 10. End-to-end auth flows (summary for implementers)

| Flow | Endpoint(s) | Tokens issued | Tokens revoked | Cookie |
|---|---|---|---|---|
| Signup | `POST /auth/signup` | access JWT (`ver=0`) + new refresh family (uuid4) | — | sets `openhunt_refresh` |
| Login | `POST /auth/login` | access JWT + new refresh family | failed-attempt bookkeeping only | sets |
| Refresh rotation | `POST /auth/refresh` | new access + new refresh **same family**; old refresh row marked revoked at rotation time | the used refresh token (immediately) | replaces cookie; on failure cookie untouched |
| Refresh reuse (>10 s after revocation) | `POST /auth/refresh` | none | **entire family revoked** | cookie untouched; client must call `/auth/logout` |
| Logout | `POST /auth/logout` | none | family of the presented cookie (no-op if none) | clears |
| Logout everywhere | `POST /auth/logout-all` | none | all user's refresh rows + `token_version += 1` (kills all access tokens) | clears |
| Change password | `POST /auth/change-password` | new access (new `ver`) + new refresh family | all old refresh rows + old access tokens via `ver` bump | replaces |
| Delete account | `DELETE /auth/account` | none | user row deleted ⇒ cascade deletes all tokens | clears |

Claim sets: access JWT `{sub: "<user id as string>", ver: <token_version int>, typ: "access", iat, exp, jti}`; refresh tokens are opaque 64-char URL-safe random strings, stored only as sha256 hex hashes.

Cookie (exact): name `openhunt_refresh`; `Max-Age=2592000` (30 days); `HttpOnly`; `SameSite=Strict`; `Path=/`; `Secure` only when `app_env == "production"`. Deletion uses the same attributes.

Client-header CSRF defence: `POST /auth/refresh` and `POST /auth/logout` require header `X-OpenHunt-Client: web` (exact value; 403 `"Missing client header"` otherwise). `POST /auth/logout-all`, `POST /auth/change-password`, `DELETE /auth/account` do NOT require it (bearer-protected).

---

## 11. Error-semantics catalog (every distinct HTTPException raised in route code)

| Status | Detail (verbatim) | Raised by |
|---|---|---|
| 401 | `Valid bearer token required` (+ `WWW-Authenticate: Bearer`) | `get_current_user` — all bearer-protected endpoints |
| 401 | `Invalid email or password, or the account is temporarily locked.` | `POST /auth/login` |
| 401 | `Not signed in` | `POST /auth/refresh` (no cookie) |
| 401 | `Your session has expired. Please sign in again.` | `POST /auth/refresh` (unknown/expired/revoked token) |
| 403 | `Missing client header` | `POST /auth/refresh`, `POST /auth/logout` |
| 403 | `Sign-ups are closed on this server.` | `POST /auth/signup` |
| 403 | `This email address is not on the invite list.` | `POST /auth/signup` |
| 403 | `Your current password is not correct.` | `POST /auth/change-password` |
| 403 | `Your password is not correct.` | `DELETE /auth/account` |
| 403 | `Admin access required` | `POST /companies` (require_admin) |
| 404 | `Job not found` | `GET /jobs/{id}`, `PATCH /jobs/{id}/status`, all three draft endpoints |
| 404 | `No draft yet for this job` | `GET /jobs/{id}/draft` |
| 404 | `No CV uploaded` | `GET /profile/cv/download` |
| 404 | `Tracked Gmail thread not found.` | `DELETE /integrations/gmail/threads/{id}` |
| 409 | `An account with this email already exists.` | `POST /auth/signup` |
| 409 | `A company with this name or ATS board slug already exists` | `POST /companies` |
| 409 | `Connect a Gmail account first.` | gmail threads/track endpoints |
| 413 | `The file is too large.` | `PUT /profile/cv` |
| 422 | `Enter a valid email address.` | signup (+ change-password validation) |
| 422 | `Use a password with at least 10 characters.` | signup/change-password (template; 10 = `MIN_PASSWORD_LENGTH`) |
| 422 | `Use a password with at most 128 characters.` | signup/change-password (template; 128 = `MAX_PASSWORD_LENGTH`) |
| 422 | `That password is too common. Pick something less guessable.` | signup/change-password |
| 422 | `The password should not contain your email name.` | signup/change-password |
| 422 | `Choose a password you have not used for this account just now.` | `POST /auth/change-password` |
| 422 | `The file is empty.` | `PUT /profile/cv` |
| 422 | `Upload a PDF, a Word (.docx) file, or a plain text file.` | `PUT /profile/cv` |
| 422 | `This PDF is password protected. Remove the password and upload it again.` | `PUT /profile/cv` |
| 422 | `Could not read this PDF. Try exporting it again or upload a .docx.` | `PUT /profile/cv` |
| 422 | `This Word file is too large to read.` | `PUT /profile/cv` |
| 422 | `This does not look like a Word (.docx) document.` | `PUT /profile/cv` |
| 422 | `Could not read this Word file.` | `PUT /profile/cv` |
| 422 | `No readable text was found. Scanned images are not supported; upload a text-based PDF or a .docx.` | `PUT /profile/cv` |
| 422 | `<GmailValidationError message>` | `POST /integrations/gmail/threads` — `Application not found for this account.` / `Only a thread containing mail sent from this Gmail account can be tracked.` |
| 502 | `<GmailError message>` | gmail threads/track (see §7.4 list) |
| 503 | `<GmailError message>` | `GET /integrations/gmail/connect` — e.g. `Gmail OAuth is not configured on this server.` |

Common passwords blocklist (exact set): `password, password1, password12, password123, passw0rd123, 1234567890, 12345678910, 123456789012, qwertyuiop, qwerty123456, iloveyou123, letmein1234, welcome1234, admin12345, administrator, changeme123, abcdefghij, 0123456789, 1q2w3e4r5t, openhunt123`.

---

## 12. Consolidated endpoint table (live routes, mounting order)

| # | Method | Path | Auth | Success | Key errors / notes |
|---|---|---|---|---|---|
| 1 | POST | `/auth/signup` | none | 201 `AuthResponse` | 403/409/422 per §11; sets refresh cookie |
| 2 | POST | `/auth/login` | none | 200 `AuthResponse` | 401 generic; lockout after 5 fails/15 min |
| 3 | POST | `/auth/refresh` | refresh cookie + `X-OpenHunt-Client: web` | 200 `AuthResponse` | 403 header; 401 `Not signed in`/expired; rotates |
| 4 | POST | `/auth/logout` | `X-OpenHunt-Client: web` (no bearer) | 204 | 403 header; clears cookie |
| 5 | POST | `/auth/logout-all` | bearer | 204 | bumps token_version |
| 6 | GET | `/auth/me` | bearer | 200 `UserRead` | 401 |
| 7 | POST | `/auth/onboarding/complete` | bearer | 200 `UserRead` | — |
| 8 | POST | `/auth/change-password` | bearer | 200 `AuthResponse` | 403/422; revokes all sessions, reissues |
| 9 | DELETE | `/auth/account` | bearer | 204 | 403 wrong password; cascade delete; clears cookie |
| 10 | GET | `/companies` | bearer | 200 `list[CompanyRead]` | — |
| 11 | POST | `/companies` | bearer + admin | 201 `CompanyRead` | 403 admin, 409 dup |
| 12 | PUT | `/profile/cv` | bearer | 200 `CvRead` | async raw-body upload; 413/422; `X-Filename` header |
| 13 | GET | `/profile/cv` | bearer | 200 `CvRead` or `null` | — |
| 14 | GET | `/profile/cv/download` | bearer | 200 bytes | 404; `Content-Disposition: attachment; filename*=UTF-8''...` |
| 15 | DELETE | `/profile/cv` | bearer | 204 | idempotent |
| 16 | GET | `/roles` | bearer | 200 `[{key,label}]` | 18 fixed families |
| 17 | GET | `/jobs` | bearer | 200 `list[JobDashboardRead]` | `X-Total-Count`/`X-Excluded-Count` headers; limit≤500 |
| 18 | GET | `/jobs/{job_id}` | bearer | 200 `JobDetailRead` | 404; writes back signals |
| 19 | PATCH | `/jobs/{job_id}/status` | bearer | 200 `JobDashboardRead` | 404; body `{"status": ...}` |
| 20 | GET | `/profile` | bearer | 200 `ProfileRead` | — |
| 21 | PUT | `/profile` | bearer | 200 `ProfileRead` | partial-update for name/headline/summary/projects |
| 22 | GET | `/stats` | bearer | 200 `DashboardStats` | — |
| 23 | GET | `/discovery` | bearer | 200 `DiscoveryStatus` | provider budgets |
| 24 | GET | `/integrations/gmail` | bearer | 200 `GmailStatus` | — |
| 25 | GET | `/integrations/gmail/connect` | bearer | 200 `{authorization_url}` | 503 unconfigured |
| 26 | GET | `/integrations/gmail/callback` | **none** | 303 redirect | `{web_app_url}/account?gmail=connected\|error` |
| 27 | GET | `/integrations/gmail/threads` | bearer | 200 `list[GmailThreadRead]` | 409/502; `limit` 1..50 default 25 |
| 28 | GET | `/integrations/gmail/applications` | bearer | 200 `list[GmailApplicationRead]` | no connection check |
| 29 | POST | `/integrations/gmail/threads` | bearer | 201 `TrackedGmailThreadRead` | 409/422/502 |
| 30 | DELETE | `/integrations/gmail/threads/{tracked_id}` | bearer | 204 | 404 |
| 31 | DELETE | `/integrations/gmail` | bearer | 204 | deletes emails+threads+connection |
| 32 | GET | `/jobs/{job_id}/draft` | bearer | 200 `DraftRead` | 404 |
| 33 | POST | `/jobs/{job_id}/draft` | bearer | 200 `DraftRead` | 404; `?use_ai=` bool default true |
| 34 | PUT | `/jobs/{job_id}/draft` | bearer | 200 `DraftRead` | 404; body cover_letter ≤20000 |
| 35 | GET | `/health` | none | 200 `{"status":"ok"}` | — |

**Dead routes (defined, NOT mounted — do not expose):** `GET /jobs/health`, `POST /jobs/score` (from `routes/jobs.py`).

Auto-provided by FastAPI (reproduce or consciously drop): `GET /docs`, `GET /redoc`, `GET /openapi.json`; CORS preflight `OPTIONS`; Starlette auto-adds `HEAD` for every `GET` route.

---

## 13. Exactness notes (byte-for-byte strings & constants)

Headers/constants:
- `X-OpenHunt-Client` (CORS list) = `x-openhunt-client` (route constant) — value must be exactly `web`.
- `X-Filename` (CORS list) — read case-insensitively as `x-filename`.
- `X-Total-Count`, `X-Excluded-Count` (response headers of `GET /jobs`).
- `WWW-Authenticate: Bearer` on all 401s from the bearer dependency.
- Security headers (setdefault): `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`; `Cache-Control: no-store` for any path starting `/auth`.
- `Cache-Control: private, no-store` and `X-Content-Type-Options: nosniff` on `GET /profile/cv/download`; `Content-Disposition: attachment; filename*=UTF-8''<quoted>`.
- `Cache-Control: no-store` explicitly set on every `AuthResponse` (signup/login/refresh/change-password).

Config defaults that change wire behavior:
- `app_name="openHunt"`, app version `"0.2.0"`, `app_env="development"`, `cors_origins=["http://localhost:3000"]`
- `access_token_expire_minutes=15` (⇒ `expires_in: 900`), `refresh_token_days=30` (⇒ cookie `Max-Age=2592000`), `refresh_cookie_name="openhunt_refresh"`
- `max_failed_logins=5`, `lockout_minutes=15`, `signup_enabled=true`, `allowed_signup_emails=""`
- `cv_max_bytes=3_000_000` (413 threshold), PDF page cap 12, docx XML cap 15,000,000, extracted-text cap 60,000, readable-text minimum 40
- `web_app_url="http://localhost:3000"` (OAuth callback redirect base)
- `serpapi_monthly_cap=250`, `serper_daily_cap=20`, `serper_total_cap=2000`, `commoncrawl_enabled=true`
- `gmail_poll_interval_minutes=10` (scheduler-only), `api_timeout_seconds=20` (outbound calls)

Validation literals:
- email regex `^[^@\s]+@[^@\s]+\.[^@\s]+$`, max length 254 (after strip+lower); pydantic body max_length 320
- password min 10 / max 128 (application layer); pydantic max_length 256
- `ats_slug` regex `^[A-Za-z0-9._-]{1,255}$`; `ats_type` literals `greenhouse|lever|ashby|workable`
- `thread_id` regex `^[A-Za-z0-9_-]+$` (1..255); `application_id > 0`
- `cover_letter` max 20,000 chars; profile list caps: skills 100, target_roles 30, timezones 30, work_authorizations 30, allowed_seniority 10, custom_title_keywords 20, projects 10; strings: name ≤200, headline ≤300, summary ≤1200, project name 1..200, description ≤600, url ≤2048
- dashboard query bounds: `limit` 1..500 (default page 50, or 500 when `tracked`), `offset ≥ 0`
- gmail threads `limit` 1..50 (default 25); OAuth callback `state ≤200`, `code ≤4096`, `error ≤100`

Behavioral quirks to preserve:
1. `POST /auth/refresh` checks the client header **before** the cookie; a missing header yields 403 even with a valid cookie.
2. Refresh failure never clears the cookie (two-tab race protection); reuse older than 10 s kills the whole family.
3. `POST /auth/logout` with no cookie is still 204.
4. `POST /auth/logout-all` does not require the client header, but `/auth/refresh` and `/auth/logout` do.
5. `DELETE /auth/account` and `POST /auth/change-password` use **different** 403 detail strings.
6. `DraftRead.updated_at` is always `null`.
7. `GET /profile/cv` returns literal `null` (200) when no CV; `DELETE /profile/cv` is always 204.
8. `GET /jobs` returns `description: null` in every item; `GET /jobs/{id}` includes the text and silently commits freshly computed signals.
9. `PATCH /jobs/{job_id}/status` returns the dashboard shape (no description), and only writes an outbox row when Telegram is fully configured AND the status actually changed.
10. `PUT /profile` only overwrites `full_name`/`headline`/`summary`/`projects` when the client sent them; the other fields are always overwritten; `target_roles` free text is preserved by moving it into `custom_title_keywords`.
11. `GET /integrations/gmail/applications` works without a connected Gmail account; the other gmail endpoints require one (`409`).
12. `GET /integrations/gmail/callback` is public and never fails — all errors become `?gmail=error` in the redirect.
13. `GET /jobs/{job_id}` has no `is_active` filter (inactive jobs are fetchable); `GET /jobs` filters them out.
14. Scoring is deterministic and pure (in-process memo cache only); equal inputs must yield identical `score`/`score_reasons` bytes.
15. The only async handler is `PUT /profile/cv` (streaming body); everything else is sync.
16. No BackgroundTasks, no SSE/WebSocket/streaming responses anywhere; the sole file download is `GET /profile/cv/download` and the sole upload is the raw-body `PUT /profile/cv` (no multipart, no field names).
17. The dead `routes/jobs.py` module (`/jobs/health`, `/jobs/score`) must stay unmounted.
