# openHunt - Business-Logic Specification (algorithms, constants, exact semantics)

Status: exhaustive extraction for the Rust rewrite.
Canonical source files (Python / FastAPI):

- `api/app/services/job_scorer.py`
- `api/app/services/signals.py`
- `api/app/services/roles.py`
- `api/app/services/cv.py`
- `api/app/services/gmail.py`
- `api/app/services/usage.py`
- `api/app/services/notifications.py`
- `api/app/services/job_parser.py` (only the fields that feed scoring)
- `api/app/discovery/service.py`, `queries.py`, `providers.py`, `commoncrawl.py`, `errors.py`
- `api/app/ai/client.py`, `api/app/ai/providers.py`, `api/app/ai/drafting.py`
- `api/app/collectors/base.py` (signal caching / sync only)
- `api/app/api/routes/dashboard.py` (score cache / ranking only)
- `api/tests/reference_scorer.py` (frozen oracle for equivalence)
- `api/tests/test_scorer_equivalence.py`, `test_job_scorer.py`, `test_performance_postgres.py`,
  `test_roles.py`, `test_cv.py`, `test_discovery.py`, `test_ai.py`, `test_integrations.py`,
  `test_integration_postgres.py`

Route shapes, request/response schemas, HTTP status codes and DB columns live in
`SPEC_API.md` / `SPEC_DB.md`; this file does not repeat them. Everything below is
**algorithmic behaviour and exact constants**. Strings are copied verbatim.

---

## 0. Exactness conventions for Python -> Rust

The Python implementation is the oracle. Reproduce these semantics even where they are
quirky:

1. **Regex flags.** Every regex below uses only `re.I` unless stated. `re.I` in Python is
   Unicode case-insensitive. Rust `(?i)` is close, but has different special-case folding
   (e.g. `K`/Kelvin sign, `s`/long-s, `i`/dotless-i). All current test vectors are ASCII /
   accented Latin, so `(?i)` is acceptable. If byte-for-byte behaviour on exotic Unicode is
   required, use a regex engine with Python-compatible case folding.
2. **Search vs fullmatch.** Unless stated, patterns are applied with `re.search`, i.e.
   unanchored, first match anywhere. `re.findall` returns capture group 1 when the pattern
   has groups, otherwise the whole match; `re.finditer` yields all non-overlapping matches.
3. **`\b`, `\w`, `\d`, `\s`** are Unicode-aware on Python `str` patterns. Rust `regex`
   defaults to Unicode for these classes too.
4. **Lookarounds.** Python lookbehind/lookahead in `_TERMS_RE`, `_SKILL_PATTERN`,
   `_contains_configured_value`, and the timezone match are **not supported by the Rust
   `regex` crate**. Either use `fancy-regex`, or implement the boundary explicitly: match the
   literal token, then reject if the preceding/following character is a Unicode word
   character or one of the extra characters shown (`+`, `#` for skill terms).
5. **`re.escape`** (Python >= 3.7) escapes only regex-special characters and whitespace.
   Relevant escaped forms: `.` -> `\.`, `+` -> `\+`, `#` -> `\#`, space -> `\ `;
   `/` is **not** escaped. The code then replaces the escaped space `\ ` with `[\s-]+`.
   A safe Rust equivalent for the fixed vocabularies is to quote every character with
   `regex::escape` and then replace the escaped literal space sequence with `[\s-]+`
   (after lowercasing/hyphen replacement as described per algorithm).
6. **Case folding.** Python `.casefold()` is full Unicode case folding (`ß` -> `ss`).
   Rust `to_lowercase()` is not identical. Prefer a full case-fold implementation for
   `_norm_term`, role values, configured values and title keyword matching.
7. **Integers.** Scores, weights and counts are plain integers. No floating-point arithmetic
   is used in scoring, so there is **no rounding** and no banker's-rounding issue in the
   scorer. If a Rust port introduces floats (it should not), use round-half-to-even to match
   Python `round()`.
8. **Missing vs null.** `_field(job, name, default)` returns `job.get(name, default)` for a
   mapping and `getattr(job, name, default)` for an object. A key present with value `None`
   returns `None`, not the default. Call sites then apply `or ""`, `or []`, etc.
9. **Strings in reasons** are joined with `", "` and sorted with Python's default sort
   (Unicode code-point order, ascending). Keep that order exactly.
10. **Datetimes** are timezone-aware UTC. Age comparisons are strict `>` (not `>=`).

---

## 1. JOB SCORING

### 1.1 Overview / pipeline order

Scoring is deliberately split into a slow, user-independent part and a fast, per-user part.

```
collect / backfill / first detail view:
    extract_signals(title, location, description) -> signals JSON (stored in jobs.signals)

rank a job for one user:
    1. _signals_for(job)            -> (signals, extra_text)
    2. _eligibility_reasons(...)    -> if non-empty: return (0, reasons)
    3. additive score:
         role match      +35
         tech overlap    +min(30, 10 * n)
         remote-friendly +15
         description skill mentions +min(10, 2 * n)   (no reason string)
    4. clamp to [0, 100]
```

No regex ever runs over a job description during ranking when `jobs.signals` is current.
`score_job` is pure and deterministic for a given `(job, Profile)`.

### 1.2 `Profile` (scoring input) - defaults and fields

```python
@dataclass
class Profile:
    # Role family keys from app.services.roles. An empty list means every tech role.
    preferred_roles: list[str] = field(default_factory=lambda: ["backend", "full-stack"])
    custom_title_keywords: list[str] = field(default_factory=list)
    tech_stack: set[str] = field(
        default_factory=lambda: {"python", "fastapi", "postgresql", "typescript", "react"}
    )
    years_experience: int = 4
    remote_only: bool = True
    allowed_seniority: set[str] = field(default_factory=set)
    country: str | None = None
    timezones: set[str] = field(default_factory=set)
    work_authorizations: set[str] = field(default_factory=set)
```

- The Python reference scorer does not read `years_experience`. The Rust API extends this:
  the optional profile value is persisted in `preferences` and compared with explicit minimum
  years extracted from job descriptions. If candidate experience is unknown, no years-based
  exclusion is applied.
- The dashboard builds a `Profile` from DB rows and does **not** pass `remote_only`, so it
  keeps the default `True`:

```python
def _scoring_profile(record: Profile | None) -> ScoringProfile:
    preferences = record.preferences if record else {}
    return ScoringProfile(
        preferred_roles=list(record.target_roles) if record else [],
        custom_title_keywords=list(preferences.get("custom_title_keywords", [])),
        tech_stack={skill.casefold() for skill in record.skills} if record else set(),
        allowed_seniority=set(preferences.get("allowed_seniority", [])),
        country=preferences.get("country"),
        timezones=set(preferences.get("timezones", [])),
        work_authorizations=set(preferences.get("work_authorizations", [])),
    )
```

Consequences: no profile row => `preferred_roles=[]` (all tech roles), `tech_stack=set()`
(no tech-overlap points and no mention bonus), `remote_only=True`, everything else empty.

### 1.3 `Profile.fingerprint()` (in-memory cache key only)

```python
def fingerprint(self) -> int:
    """A cheap key that changes whenever anything that affects scoring changes."""
    return hash(
        (
            tuple(self.preferred_roles),
            tuple(self.custom_title_keywords),
            frozenset(_norm_term(item) for item in self.tech_stack),
            frozenset(self.allowed_seniority),
            self.country,
            frozenset(self.timezones),
            frozenset(self.work_authorizations),
            self.remote_only,
        )
    )
```

- `preferred_roles` and `custom_title_keywords`: **order-sensitive tuples**, not normalized.
- `tech_stack`: normalized with `_norm_term` then frozenset. `allowed_seniority`,
  `timezones`, `work_authorizations`: raw frozensets (not normalized, case-sensitive).
- `country`: raw and case-sensitive. `remote_only`: bool.
- Python's `hash()` for strings is salted per process. This value is **not stable across
  processes or restarts** and must never be persisted. It only feeds the in-process dashboard
  cache. Rust should use its own stable structural hash; only equality within one process
  matters.

### 1.4 Constants

```python
SIGNALS_VERSION = 1
_MAX_ITEMS = 30
_MAX_CLAUSE_CHARS = 400
```

The Rust API stores signals at version `2`, adding `seniority` (explicit role-level phrases
from listing text) and `experience_years_required` (the highest numeric minimum detected in
the description). Numeric requirements in tags are also checked directly. Version-1 records
are stale and refreshed in batches from their stored job text.
The Python scorer remains the version-1 compatibility reference.

### 1.5 Regexes (verbatim, `re.I` unless noted)

```python
_SENIORITY_RE = re.compile(r"\b(senior|staff|principal|lead)\b", re.I)

_COUNTRY_LIMIT_RE = re.compile(
    r"\b(?:only\s+(?:applicants?|candidates?|employees?|residents?)\s+"
    r"(?:located|based|residing)?\s*(?:in|from)|"
    r"(?:applicants?|candidates?|employees?)\s+(?:must\s+be\s+)?"
    r"(?:located|based|resident|residing)\s+in|"
    r"(?:must\s+be\s+)?(?:located|based|resident|reside)\s+in)"
    r"\s+([^.;\n]+)",
    re.I,
)

_COUNTRY_SUFFIX_RE = re.compile(
    r"\b((?-i:[A-Z]{2,3})|United States|United Kingdom|South Africa|"
    r"New Zealand|European Union|Europe|Canada|Australia|India|Ireland|"
    r"Nigeria|Kenya|Singapore|Japan|Brazil|Mexico|France|Germany|Spain|"
    r"Portugal|Netherlands)\s+only\b",
    re.I,
)

_TIMEZONE_LIMIT_RE = re.compile(
    r"\b(?:time[\s-]?zones?|timezone|working hours|business hours|overlap with)"
    r"\b[^.;\n]{0,50}",
    re.I,
)

_TIMEZONE_RE = re.compile(
    r"\b(?:UTC|GMT)\s*[+-]\s*\d{1,2}(?::?\d{2})?\b|"
    r"\b(?:PST|PDT|MST|MDT|CST|CDT|EST|EDT|AKST|AKDT|"
    r"HST|GMT|UTC|BST|CET|CEST|EET|EEST|IST|JST|"
    r"WAT|CAT|EAT|SAST|"
    r"AEST|AEDT|NZST|NZDT)\b",
    re.I,
)

_AUTH_LIMIT_RE = re.compile(
    r"\b(?:must\s+be\s+)?(?:legally\s+)?authorized\s+to\s+work\s+in\s+"
    r"([^.;\n]+)|"
    r"\bwork\s+authorization\s+(?:for|in)\s+([^.;\n]+)|"
    r"\bright\s+to\s+work\s+in\s+([^.;\n]+)|"
    r"\b(United States|United Kingdom|South Africa|New Zealand|Canada|"
    r"Australia|India|Ireland|Nigeria|Kenya|Singapore|Japan|Brazil|Mexico|"
    r"France|Germany|Spain|Portugal|Netherlands|USA|US|UK)\s+"
    r"(?:work\s+authorization|work\s+eligibility)\s+"
    r"(?:is\s+)?(?:required|needed|mandatory)\b",
    re.I,
)

_SEPARATORS_RE = re.compile(r"[\s-]+")
```

Notes that matter for reproduction:

- `_COUNTRY_LIMIT_RE` has three alternatives and **one shared** tail
  `\s+([^.;\n]+)`. Group 1 is the text after "in"/"from" up to the next `.`, `;` or newline
  (can include leading "the", trailing spaces, commas, etc.).
- `_COUNTRY_SUFFIX_RE` requires `"<region> only"`. `(?-i:[A-Z]{2,3})` makes the 2-3 letter
  code alternative case-sensitive even though the whole regex is `re.I`; full region names
  are case-insensitive.
- `_TIMEZONE_LIMIT_RE` has no capture group, so `findall` returns whole match strings: the
  keyword plus up to 50 following characters excluding `.`, `;`, newline. It can include
  trailing spaces.
- `_TIMEZONE_RE` has no capture groups either; zone text is `match.group(0).casefold()`.
  `UTC+3`, `UTC + 3`, `GMT-05:00` etc. all match. Bare `UTC`/`GMT` also match.
- `_AUTH_LIMIT_RE` has four alternatives. The first three capture the region after
  "in"/"for"; the fourth captures a country name/code before "work authorization" /
  "work eligibility ... required|needed|mandatory". The extractor takes the **first truthy
  group** (`next(value for value in match.groups() if value)`), so group numbers do not
  matter downstream.
- `_SEPARATORS_RE` is `[\s-]+` (all whitespace plus literal hyphen), used by `_norm_term`.

### 1.6 Combined skill vocabulary regex (`_TERMS_RE`)

```python
def _norm_term(value: str) -> str:
    return _SEPARATORS_RE.sub(" ", value.strip().casefold())


_TERMS_RE = re.compile(
    r"(?<![\w+#])("
    + "|".join(
        re.escape(label).replace(r"\ ", r"[\s-]+")
        for label in sorted(SKILL_LABELS, key=len, reverse=True)
    )
    + r")(?![\w+#])",
    re.I,
)
```

- `SKILL_LABELS` comes from `app.services.cv`; there are **132** labels. They are the
  `_SKILLS` tokens after replacing `-` with a space (see section 4). Examples:
  `Python`, `C++`, `C#`, `.NET`, `Node.js`, `React Native`, `Next.js`,
  `Machine Learning`, `CI/CD`, `ASP.NET`.
- Alternation is sorted by **label length descending** (ties keep `SKILL_LABELS` order,
  because Python sort is stable). This makes longer/more specific labels win, e.g.
  `"React Native"` is matched as one term and `"React"` is not separately extracted from
  that span; `"Machine Learning"` wins over a hypothetical shorter overlap.
- Boundaries: the character before must not be `\w`, `+`, or `#`; the character after must
  not be `\w`, `+`, or `#`. This prevents `Java` inside `JavaScript`, `C++` inside `C++17`,
  `Go` inside `Good`, etc.
- Spaces inside labels match one or more whitespace **or hyphen** (`[\s-]+`), so
  `React-Native` and `React Native` both normalize to `react native`.
- Flags: `re.I` only, no `MULTILINE`, no `DOTALL`.
- The regex runs over the **raw description only** (not title/location), including HTML
  markup/attributes. There is no HTML stripping before term extraction.

### 1.7 `extract_signals(title, location, description)` - exact algorithm

```python
def extract_signals(title: str | None, location: str | None, description: str | None) -> dict[str, Any]:
    """The user-independent facts scoring needs, found with the slow regular expressions."""
    text = f"{title or ''}\n{location or ''}\n{description or ''}"

    country = [match.group(1) for match in _COUNTRY_LIMIT_RE.finditer(text)]
    country.extend(match.group(1) for match in _COUNTRY_SUFFIX_RE.finditer(text))

    timezone_clauses = []
    for clause in _TIMEZONE_LIMIT_RE.findall(text):
        zones = sorted({match.group(0).casefold() for match in _TIMEZONE_RE.finditer(clause)})
        timezone_clauses.append({"c": clause[:_MAX_CLAUSE_CHARS], "z": zones})

    authorization = []
    for match in _AUTH_LIMIT_RE.finditer(text):
        region = next((value for value in match.groups() if value), "")
        if region:
            authorization.append(region)

    terms = sorted({_norm_term(match.group(1)) for match in _TERMS_RE.finditer(description or "")})

    return {
        "v": SIGNALS_VERSION,
        "country": [item[:_MAX_CLAUSE_CHARS] for item in country[:_MAX_ITEMS]],
        "tz": timezone_clauses[:_MAX_ITEMS],
        "auth": [item[:_MAX_CLAUSE_CHARS] for item in authorization[:_MAX_ITEMS]],
        "terms": terms,
    }
```

Operation order and edge semantics:

1. Build `text` as `title\nlocation\ndescription`, substituting `""` for `None`.
   No trimming, no lowercasing, no HTML stripping.
2. Country clauses: all `_COUNTRY_LIMIT_RE` matches first, then all `_COUNTRY_SUFFIX_RE`
   matches appended. Duplicates are kept; raw group text is kept (no `.strip()`).
   Then keep the first 30 and truncate each to 400 chars (in that order: slice list first,
   then per-item truncation).
3. Timezone clauses: for each `_TIMEZONE_LIMIT_RE` whole match, collect zones from
   `_TIMEZONE_RE` into a **set**, casefold them, sort the set, store `{"c": clause[:400],
   "z": zones}`. Keep the first 30 clauses. `clause` is not normalized otherwise.
4. Authorization: for each `_AUTH_LIMIT_RE` match, take the first truthy group; skip if
   empty; keep raw text; first 30, each truncated to 400.
5. Terms: run `_TERMS_RE` over `description or ""` only; take capture group 1; normalize
   each with `_norm_term` (strip -> casefold -> collapse `[\s-]+` to one space); put in a
   set; sort ascending. **No 30-item or character cap on terms.**
6. Returned dict insertion order is exactly `v`, `country`, `tz`, `auth`, `terms`.
   JSON safety: all values are strings/lists/dicts; the test requires
   `len(json.dumps(signals)) < 6000` for a description repeated 5x.

Empty / `None` inputs:

- `extract_signals(None, None, None)` => `{"v":1,"country":[],"tz":[],"auth":[],"terms":[]}`.
- Empty description => `terms=[]`; title/location still scanned for the other three rules.

Stored JSON payload (`jobs.signals`, JSONB, `none_as_null=True`):

```json
{
  "v": 1,
  "country": ["the United States"],
  "tz": [{"c": "overlap with EST business hours", "z": ["est"]}],
  "auth": ["the United States"],
  "terms": [".net", "c#", "c++", "fastapi", "node.js", "postgresql", "react native"]
}
```

**Signals vectors** (computed with the Python oracle; title `Backend Engineer`,
location `Remote` unless noted):

| description | expected payload (abridged; `v` is `1`) |
|---|---|
| `Only applicants located in the United States. Must overlap with EST business hours. Must be authorized to work in the United States.` | `country=["the United States"]`, `tz=[{"c":"overlap with EST business hours","z":["est"]}]`, `auth=["the United States"]`, `terms=[]` |
| `This role is Europe only. Kenyan candidates welcome.` | `country=["Europe"]`, `tz=[]`, `auth=[]`, `terms=[]` |
| `We are a remote-first company. Please overlap with Pacific time zones (PST). Working hours: 9-5 CET. Timezone: UTC+3 preferred.` | `country=[]`, `tz=[{"c":"overlap with Pacific time zones (PST)","z":["pst"]},{"c":"Working hours: 9-5 CET","z":["cet"]},{"c":"Timezone: UTC+3 preferred","z":["utc+3"]}]`, `auth=[]`, `terms=[]` |
| `US work authorization required. Right to work in Canada.` | `country=[]`, `tz=[]`, `auth=["US","Canada"]`, `terms=[]` |
| `Experience with PostgreSQL, FastAPI, React Native, Node.js, C++, C# and .NET.` | `terms=[".net","c#","c++","fastapi","node.js","postgresql","react native"]` (sorted; note `react` is not also present) |

`signals_are_current(signals)` is:

```python
return isinstance(signals, Mapping) and signals.get("v") == SIGNALS_VERSION
```

Only the version is checked; malformed/missing other keys are tolerated downstream via
`.get(...) or []`. (`True == 1` in Python, so a JSON `true` would also satisfy this check.)

The Rust implementation recognizes only version `2` as current. On extraction it additionally
stores explicitly described seniority levels and numeric years-of-experience minimums. Its
years parser recognizes common numeric forms such as `5+ years of experience`, `at least 5
years' experience`, and `3-5 years of professional experience` (using the lower end of a
range). These are text heuristics, not semantic interpretation; unrecognized wording is left
unchecked.

### 1.8 `_signals_for(job)` - stored vs computed vs unknown

```python
def _signals_for(job: object) -> tuple[Mapping[str, Any], str]:
    stored = _field(job, "signals", None)
    if signals_are_current(stored):
        return stored, ""
    description = _field(job, "description", None)
    if description is None:
        return {}, ""
    location = _field(job, "location", "") or _field(job, "location_text", "") or ""
    signals = extract_signals(_field(job, "title", ""), location, description)
    return signals, description.lower()
```

Three cases:

1. **Current stored signals** (`v == 1`): use them verbatim; `extra_text = ""`. The
   description is *not* consulted for the mention bonus; only `signals["terms"]` is used.
2. **No current signals, description present**: compute signals now from
   `title`, `location` (prefers `location`, falls back to `location_text`, then `""`),
   and `description`; return the computed signals plus `description.lower()` as
   `extra_text`.
3. **No current signals and `description is None`**: return `({}, "")`. All text-based
   rules are unknown: country/timezone/auth lists are empty, terms empty. Only title,
   seniority, tags, location and remote flag can affect the result. Dashboard list rows
   (which do not load descriptions) normally land here until backfilled or a detail view
   stores signals.

Note the asymmetry: `description == ""` (empty string) is **not** `None`, so it triggers
recomputation and yields empty signals with `extra_text = ""`; `description is None` skips
recomputation. Dashboard list passes no `description` key at all => `None` => unknown.

### 1.9 Eligibility (stage one) - exact order and strings

```python
def _eligibility_reasons(job, profile, signals) -> list[str]:
    title = _field(job, "title", "") or ""
    reasons: list[str] = []

    if not matches_roles(title, profile.preferred_roles, profile.custom_title_keywords):
        reasons.append("excluded: title does not match your selected role types")

    allowed_seniority = _normalized_values(profile.allowed_seniority)
    title_levels = {match.casefold() for match in _SENIORITY_RE.findall(title)}
    job_seniority = (_field(job, "seniority", None) or "").strip().casefold()
    if job_seniority in {"senior", "staff", "principal", "lead"}:
        title_levels.add(job_seniority)
    disallowed_levels = title_levels - allowed_seniority
    if disallowed_levels:
        reasons.append(
            "excluded: seniority not allowed (" + ", ".join(sorted(disallowed_levels)) + ")"
        )

    if profile.country:
        clauses = signals.get("country") or []
        if clauses and not _contains_configured_value(" ".join(clauses), {profile.country}):
            reasons.append("excluded: country restriction does not include your country")

    if profile.timezones:
        configured_zones = _normalized_values(profile.timezones)
        for item in signals.get("tz") or []:
            clause = item["c"]
            mentioned_zones = set(item["z"])
            mentioned_zones.update(
                zone
                for zone in configured_zones
                if re.search(rf"(?<!\w){re.escape(zone)}(?!\w)", clause, re.I)
            )
            if mentioned_zones and not mentioned_zones.intersection(configured_zones):
                reasons.append("excluded: timezone restriction does not match your timezones")
                break

    if profile.work_authorizations:
        configured_authorizations = _normalized_values(profile.work_authorizations)
        for required_region in signals.get("auth") or []:
            if not _contains_configured_value(required_region, configured_authorizations):
                reasons.append("excluded: work-authorization requirement is not in your profile")
                break

    return reasons
```

Helpers:

```python
def _normalized_values(values: set[str]) -> set[str]:
    return {re.sub(r"\s+", " ", value.strip().casefold()) for value in values if value.strip()}


def _contains_configured_value(text: str, values: set[str]) -> bool:
    normalized_text = re.sub(r"\s+", " ", text.casefold())
    return any(
        re.search(rf"(?<!\w){re.escape(value)}(?!\w)", normalized_text)
        for value in _normalized_values(values)
    )
```

Exact behaviour:

- **Title role check** uses the original-case title (not lowercased) and is the first
  reason if it fails. See section 3 for `matches_roles`.
- **Seniority**: `_SENIORITY_RE.findall` returns the four words, casefolded into a set.
  `job.seniority` is stripped and casefolded; it is added only if it is exactly one of
  `senior|staff|principal|lead` (e.g. `"mid"` is ignored). Allowed values are normalized
  (strip, collapse whitespace, casefold) and subtracted. If the difference is non-empty,
  one reason lists the **sorted disallowed levels**.
- **Rust extension**: seniority signals extracted from explicit description wording and exact
  `senior`, `staff`, `principal`, or `lead` tags join the title/structured-field levels. Numeric
  years requirements in tags are checked alongside the extracted description minimum. When both
  candidate years and a listing minimum are known, the job is excluded if the minimum exceeds
  the candidate value.
- **Country**: only if `profile.country` is truthy. If no country clauses were extracted,
  the job passes. Otherwise all raw clauses are joined with a single space, then
  casefolded/whitespace-collapsed and searched for each configured country using
  `(?<!\w)<escaped>(?!\w)`. A configured `"United States"` matches the extracted clause
  `"the United States"`; `"Kenya"` does not. If no configured value matches => reason.
- **Timezone**: only if `profile.timezones` is non-empty. For each stored clause in order:
  start with the clause's extracted zone set; also add any configured zone that appears
  literally (word-bounded, case-insensitive) in the clause. If the resulting set is
  non-empty and has no intersection with the configured zones => one reason and stop at the
  first bad clause. A clause with no zones and no configured zone literally present does
  **not** exclude. `_normalized_values` is recomputed inside the loop in Python; result is
  identical.
- **Work authorization**: only if the profile set is non-empty. For each required region
  (in extraction order), if `_contains_configured_value(region, configured)` is false =>
  one reason and stop. Empty regions are never stored by extraction.
- Reason order is fixed: title, seniority, (Rust extension) experience, country, timezone,
  work authorization. Only the
  first timezone/auth failure produces a reason.
- If any reason exists, `score_job` returns `(0, reasons)` immediately; no positive reasons
  are added, and no additive scoring runs.
- `_contains_configured_value` does not strip the text. It collapses `\s+` to one space, so a
  region with trailing spaces still matches a configured value without them. The configured
  value is stripped. Boundaries are Unicode `\w`.

### 1.10 Additive scoring - exact formulas and reason strings

```python
def score_job(job: object, profile: Profile) -> tuple[int, list[str]]:
    signals, extra_text = _signals_for(job)
    eligibility_reasons = _eligibility_reasons(job, profile, signals)
    if eligibility_reasons:
        return 0, eligibility_reasons

    title = (_field(job, "title", "") or "").lower()
    location = (
        _field(job, "location", "")
        or _field(job, "location_text", "")
        or ""
    ).lower()
    remote = bool(_field(job, "remote", False))
    skills = {skill.lower() for skill in _field(job, "skills", None) or []}

    score = 0
    reasons: list[str] = []

    if matches_roles(title, profile.preferred_roles, profile.custom_title_keywords):
        score += 35
        reasons.append("role match")

    overlap = sorted(profile.tech_stack & skills)
    if overlap:
        score += min(30, 10 * len(overlap))
        reasons.append(f"tech overlap: {', '.join(overlap)}")

    if profile.remote_only and (remote or "remote" in location):
        score += 15
        reasons.append("remote-friendly")

    # Small bonus for each of the user's own skills the description mentions.
    terms = set(signals.get("terms") or [])
    mentioned = [
        skill
        for skill in sorted(profile.tech_stack)
        if skill and (_norm_term(skill) in terms or (extra_text and skill in extra_text))
    ]
    score += min(10, 2 * len(mentioned))

    score = max(0, min(100, score))
    return score, reasons
```

Critical exact behaviour:

1. **Role points** re-run `matches_roles` on `title.lower()` (not casefold). It is the same
   set of families for ASCII titles. Reason literal: `"role match"`.
2. **Tech overlap** is a case-sensitive set intersection between `profile.tech_stack` and
   `skills`, where `skills = {tag.lower() for tag in job.skills or []}`. Dashboard profile
   skill values are already `.casefold()`ed; the default profile is lowercase. A raw
   `Profile(tech_stack={"Python"})` will not intersect a job skill `"python"` unless the job
   tag is also `"Python"` -- preserve this if exposing the service directly.
   - `n = len(overlap)`, points `min(30, 10 * n)`: 1 -> 10, 2 -> 20, 3 -> 30, 4+ -> 30.
   - `overlap` is sorted ascending with Python string ordering; reason is
     `"tech overlap: " + ", ".join(overlap)`.
   - No reason when `n == 0`.
3. **Remote points**: `profile.remote_only` must be true and either `bool(job.remote)` is true
   or the substring `"remote"` appears in the lowercased location. The location prefers
   `job.location` then `job.location_text` then `""`. Description is never checked here.
   - Dashboard passes a dict with **no `remote` key**, so `remote=False`; only
     `"remote" in location_text` can earn the points.
   - Job parser sets `remote=True` if `"remote" or "remote-first"` occurs anywhere in the raw
     text (case-insensitive), so the parsed-job path can earn it from the description too.
   - Reason literal: `"remote-friendly"`.
4. **Description mention bonus (silent)**:
   - `terms = set(signals["terms"])` (empty set if missing/null).
   - Iterate `sorted(profile.tech_stack)` (all skills, including empty strings; empty strings
     are excluded by `if skill`). A skill counts when:
     * `_norm_term(skill) in terms`, **or**
     * `extra_text` is non-empty and the raw skill string is a substring of it.
   - `extra_text` is `description.lower()` only on the recompute path (no stored signals).
     On the stored-signals path it is `""`, so only exact normalized terms count.
   - Points `min(10, 2 * n)`: 1 -> 2, 5+ -> 10. No reason is appended.
   - Important equivalence nuance: the frozen reference scorer awards this bonus for
     `skill in description.lower()` (plain substring, no boundaries). The fast scorer is
     byte-equivalent when it recomputes (because it also has `extra_text`), but with stored
     signals it uses boundary-aware `terms`. For ordinary skill vocabulary the test corpus
     treats these as equivalent; an adversarial description such as `"good"` containing
     `"go"` could differ between the two paths. Do **not** "fix" this by adding substring
     matching to the stored path: the stored path must use terms only.
5. **Clamp** `max(0, min(100, score))`. Maximum possible: 35 + 30 + 15 + 10 = 90, so 100 is
   unreachable via normal additive scoring but the clamp is still applied.
6. **Reason list** contains only the three positive strings, in the order role, overlap,
   remote. The mention bonus is silent. If excluded, the list contains only eligibility
   reasons, in the eligibility order.
7. **No tie-breaking**, no comparison between jobs, no percentile normalization, no score
   stored by `score_job`. `jobs.score`/`score_reason` columns exist but are not written by
   the dashboard scorer.

### 1.11 Golden scoring vectors (computed with the Python oracle)

`Profile()` below means the dataclass defaults (backend + full-stack, default five-skill
stack, `remote_only=True`, no country/timezones/auth, no allowed seniority).

| # | Job fields | Profile | Expected `(score, reasons)` |
|---|---|---|---|
| S1 | `parse_job_description` of the "Senior Backend Engineer / Lantern Cloud / Remote / FastAPI + PostgreSQL + SQLAlchemy + TypeScript" text. Parsed: title `Senior Backend Engineer`, location `Remote`, remote `True`, skills `['fastapi','sqlalchemy','postgresql','typescript']`, description = raw text truncated to 2000. | `preferred_roles=['backend','full-stack']`, `tech_stack={'python','fastapi','postgresql','typescript','react'}`, `remote_only=True`, `allowed_seniority={'senior'}` | `(86, ['role match', 'tech overlap: fastapi, postgresql, typescript', 'remote-friendly'])` |
| S2 | `iOS Engineer`, location `On-site`, skills `[]`, description contains Swift/Apple | `preferred_roles=['backend','full-stack']`, `tech_stack={'python','fastapi','postgresql','react'}`, `remote_only=True` | `(0, ['excluded: title does not match your selected role types'])` |
| S3 | `Backend Engineer`, desc `Build FastAPI services`, location `Remote`, skills `['python']` | `Profile(tech_stack={'python','fastapi'})` | `(62, ['role match', 'tech overlap: python', 'remote-friendly'])` |
| S4 | `Backend Engineer`, desc `Build services in Rust and Kafka`, location `Remote`, skills `[]` | `Profile(tech_stack={'rust','kafka'})` | `(54, ['role match', 'remote-friendly'])` |
| S5 | same as S4 but desc `Build services` | `Profile(tech_stack={'rust','kafka'})` | `(50, ['role match', 'remote-friendly'])` |
| S6 | `Technical Recruiter`, desc `Hire engineers`, location `Remote`, skills `[]` | `Profile(preferred_roles=[])` | `(0, ['excluded: title does not match your selected role types'])` |
| S7 | same as S6 | `Profile(preferred_roles=[], custom_title_keywords=['recruiter'])` | `(50, ['role match', 'remote-friendly'])` |
| S8 | `Staff Backend Engineer`, desc `Build APIs`, location `Remote`, skills `['python']` | `Profile()` | `(0, ['excluded: seniority not allowed (staff)'])` |
| S9 | same as S8 | `Profile(allowed_seniority={'staff'})` | `(60, ['role match', 'tech overlap: python', 'remote-friendly'])` |
| S10 | `Backend Engineer`, desc `Only applicants located in Kenya. Must overlap with EAT. Must be authorized to work in Kenya.`, location `Remote`, skills `['python']` | `Profile(country='Kenya', timezones={'EAT'}, work_authorizations={'Kenya'})` | `(60, ['role match', 'tech overlap: python', 'remote-friendly'])` |
| S11 | `Backend Engineer`, desc `Only applicants located in the United States. Must overlap with EST business hours. Must be authorized to work in the United States.`, location `Remote`, skills `['python']` | `Profile(country='Kenya', timezones={'EAT'}, work_authorizations={'Kenya'})` | `(0, ['excluded: country restriction does not include your country', 'excluded: timezone restriction does not match your timezones', 'excluded: work-authorization requirement is not in your profile'])` |
| S12 | `Backend Engineer`, desc `Only applicants located in Germany. Python.`, location_text `Remote`, skills `[]`, stored signals from `extract_signals(...)` | `Profile(country='Kenya')` | `(0, ['excluded: country restriction does not include your country'])` |
| S13 | `Backend Engineer`, `description=None`, location_text `Remote`, skills `[]`, `signals=None` | `Profile(country='Kenya', work_authorizations={'Kenya'}, timezones={'EAT'})` | `(50, ['role match', 'remote-friendly'])` |
| S14 | `Frontend Engineer`, desc `React`, location `Remote`, skills `[]` | `Profile(preferred_roles=[])` | `(52, ['role match', 'remote-friendly'])` |
| S15 | `DevOps Engineer`, desc `Kubernetes`, location `Remote`, skills `[]` | `Profile(preferred_roles=[])` | `(50, ['role match', 'remote-friendly'])` |
| S16 | `Account Executive`, desc `Sell things`, location `Remote`, skills `[]` | `Profile(preferred_roles=[])` | `(0, ['excluded: title does not match your selected role types'])` |

S14 gets 35 + 15 + 2 because the default stack contains `react` and the description mentions
it. S15 gets no mention bonus because `kubernetes` is not in the default stack.

Additional invariant from the equivalence suite: for any job dict with a description, these
must be equal:

```python
slow.score_job(job, old_profile)
fast.score_job(job, new_profile)                                 # text available
fast.score_job({**job_without_description, "signals": json_roundtrip(extract_signals(...))},
               new_profile)                                      # stored signals
```

Also: outdated signals (`{"v": 0, ...}`) must be ignored and recomputed from text. If
`description is None`, outdated signals go to the unknown `{}` path, so text rules stop
applying until backfill. Jobs with neither signals nor text are scored on title rules only
and can still earn `"role match"` / remote points.

### 1.12 Dashboard ranking, tie-breaking and score cache (`routes/dashboard.py`)

Only the parts that affect the ordering/returned score:

- Query selects **light columns only** (`id,title,source,url,company_id,location_text,
  seniority,tags,posted_at,first_seen_at`) plus `md5(cast(job.signals as text))` and joins
  company/application. It never selects `description`.
- Candidate score cache key:

```python
key = (
    fingerprint,
    row.id,
    row.title,
    row.seniority,
    row.location_text,
    tuple(row.tags or ()),
    row.signals_key,          # md5(CAST(signals AS text)), or NULL
)
```

- Cache value is `(score, tuple(reasons))`. Cache is process-global, limit
  `_SCORE_CACHE_LIMIT = 60_000`. Before adding missing entries, if
  `len(cache) + len(missing) > 60_000`, the **whole cache is cleared**.
- Missing signals are loaded in chunks of `_SIGNAL_CHUNK = 500` job ids:
  `select(Job.id, Job.signals).where(Job.id.in_(chunk))`.
- Score input for a list row:

```python
{
    "title": row.title,
    "location_text": row.location_text or "",
    "seniority": row.seniority,
    "skills": row.tags or [],
    "signals": signals.get(row.id),   # may be None
}
```

  No `description`, no `remote` key. If signals were never computed, text rules are unknown
  and scoring is title/tags/location only.
- Detail endpoint scores a fully loaded `Job` via:

```python
if not signals_are_current(job.signals):
    job.signals = extract_signals(job.title, job.location_text, job.description)
score_job({
    "title": job.title,
    "location_text": job.location_text or "",
    "seniority": job.seniority,
    "skills": job.tags or [],
    "signals": job.signals,
}, profile)
```

  Then commits, persisting newly computed signals. This is why opening a detail endpoint can
  change later list scores.
- Filtering: if `include_excluded` is false and `tracked` is false, drop rows with score 0.
  `tracked=true` implies keeping excluded rows (`keep_excluded = include_excluded or tracked`).
  `X-Excluded-Count` counts **all** scored rows with score 0 before this filter;
  `X-Total-Count` is the length after the filter (before paging).
- Sort: `sorted(rows, key=lambda row: (-score, -row.first_seen_at.timestamp()))`.
  Primary: score descending. Secondary: `first_seen_at` descending as a float Unix
  timestamp. If both are equal, Python's stable sort preserves the SQL result order, and the
  SQL query has **no `ORDER BY`**, so exact tie order is undefined. Do not invent a
  different secondary key if strict behavioural parity matters; an id tie-breaker is a
  deterministic extension, not Python behaviour.
- Paging: `page = ranked[offset : offset + (limit or (500 if tracked else 50))]`.
  `limit` query validation is `ge=1, le=500`; default `None`. `offset` is `ge=0`.
- `include_excluded=true` still returns records (score 0) sorted last, not hidden.
- Cache correctness: profile change changes `fingerprint`; signals change changes
  `signals_key`; tags/title/seniority/location are explicit key parts. A repeat request does
  no scoring and no description load.

---

## 2. SIGNALS SERVICE (`signals.py`)

```python
def backfill_signals(db: Session, *, limit: int = 3000, batch_size: int = 200) -> int:
    """Fill in missing or outdated signals, oldest first. Returns how many jobs were updated."""
    done = 0
    while done < limit:
        rows = db.execute(
            select(Job.id, Job.title, Job.location_text, Job.description)
            # Matches SQL NULL, JSON null, and rows analysed by an older version of the rules.
            .where(func.coalesce(Job.signals["v"].astext, "") != str(SIGNALS_VERSION))
            .order_by(Job.id)
            .limit(min(batch_size, limit - done))
        ).all()
        if not rows:
            break
        for row in rows:
            db.execute(
                update(Job)
                .where(Job.id == row.id)
                .values(signals=extract_signals(row.title, row.location_text, row.description))
            )
        db.commit()
        done += len(rows)
    if done:
        logger.info("Computed signals for %s jobs", done)
    return done
```

Exact semantics:

- Python reference selection predicate: `coalesce(signals->>'v', '') != '1'`. This matches SQL NULL, JSON
  null, a missing `v`, and any version other than the current string `"1"`.
- Order: `jobs.id` ascending ("oldest first" in practice, ids increasing).
- Batch size: `min(200, limit - done)`; default overall `limit=3000`. If `limit <= 0`, the
  loop never runs and returns 0.
- Updates are individual `UPDATE ... WHERE id = ...` statements, then **one commit per
  batch**. There is no bulk upsert and no row locking.
- `done` increments by the number of selected rows (all of which were outdated, so all were
  updated). Returns total updated.
- The Rust dashboard refreshes stale version-1 records in batches of 100 when ranking jobs and
  stores version-2 signals for subsequent requests.
- Idempotent: rerunning immediately selects no rows (`0`). A version bump would select all
  old-version rows and rewrite them.
- Uses `title`, `location_text`, `description` exactly as stored; a NULL description yields
  empty terms and still stores `{"v":1,...}`.
- Callers: CLI `python -m app.cli backfill-signals --limit N` (default 100_000), worker
  `run_once.py signals` (default 3000), tests.
- Concurrency: no `FOR UPDATE` / advisory lock; parallel workers may compute the same row;
  last writer wins, result is deterministic.
- Cache reuse at collection time (`collectors/base.py`):

```python
def _signals_for_values(row, values):
    if (
        row is not None
        and signals_are_current(row.signals)
        and row.description == values["description"]
        and row.title == values["title"]
        and row.location_text == values["location_text"]
    ):
        return row.signals
    return extract_signals(values["title"], values["location_text"], values["description"])
```

  Signals are recomputed only when title, location text or description changes (or version
  is old/missing). Exact string equality, no normalization.
- First detail view and backfill both persist; list views do not.

---

## 3. ROLES (`roles.py`)

### 3.1 Catalog structure

There are **no aliases** in the code. A family is exactly:

```python
@dataclass(frozen=True)
class RoleFamily:
    key: str
    label: str
    pattern: re.Pattern[str]
    search_phrases: tuple[str, ...]
```

`ROLE_FAMILIES` is an ordered tuple; `FAMILIES_BY_KEY` preserves that insertion order;
`ALL_FAMILY_KEYS = ('backend', 'frontend', 'full-stack', 'software-engineer', 'mobile',
'devops', 'data', 'ml-ai', 'qa', 'security', 'design', 'product',
'engineering-management', 'support', 'devrel-docs', 'embedded', 'game', 'web3')` (18 keys).
`catalog()` returns `[{"key": key, "label": label}, ...]` in that exact order. Labels are
listed in the table below.

Pattern compiler:

```python
def _compile(*alternatives: str) -> re.Pattern[str]:
    return re.compile("|".join(f"(?:{item})" for item in alternatives), re.IGNORECASE)
```

So each family pattern is `(?:alt1)|(?:alt2)|...`, unanchored, `re.IGNORECASE` only.
Matching uses `.search` (not `match`/`fullmatch`). A title can match **multiple families**;
matching is not exclusive and there is no precedence beyond "all families whose pattern
matches". Family order is only used for output order (`matching_families`).

### 3.2 Shared fragments

```python
_LANGUAGES = (
    r"python|java|javascript|typescript|ruby|php|golang|rust|scala|kotlin|swift|c\+\+|c#|\.net|"
    r"node(?:\.?js)?|elixir|salesforce|wordpress|shopify|sap|laravel|django|rails|react|angular|vue"
)
_AI_TERM = (
    r"(?:ai|ml|machine learning|deep learning|nlp|llm|computer vision|generative ai|genai|"
    r"data science)"
)
_PERSON = r"(?:engineer|developer|scientist|researcher|architect|specialist|lead)"
```

### 3.3 Every family (verbatim patterns, labels, phrases)

| key | label | alternatives passed to `_compile` | search phrases |
|---|---|---|---|
| `backend` | `Backend` | `r"\bback[\s-]*end\b"`, `r"\bserver[\s-]*side\b"`, `r"\bapi (?:engineer|developer)\b"` | `("backend engineer", "backend developer")` |
| `frontend` | `Frontend` | `r"\bfront[\s-]*end\b"`, `r"\bui (?:engineer|developer)\b"`, `r"\bweb developer\b"`, `r"\b(?:react|angular|vue|javascript|typescript) (?:engineer|developer)\b"` | `("frontend engineer", "frontend developer")` |
| `full-stack` | `Full-stack` | `r"\bfull[\s-]*stack\b"` | `("full stack engineer", "full stack developer")` |
| `software-engineer` | `Software engineer (general)` | `r"\bsoftware\b[\w\s,/&()-]{0,25}?\b(?:engineer|developer)\b"`, `r"\bswe\b"`, `r"\bprogrammer\b"`, `r"\bapplication (?:engineer|developer)\b"`, `rf"\b(?:{_LANGUAGES})\s+(?:engineer|developer)\b"` | `("software engineer", "software developer")` |
| `mobile` | `Mobile` | `r"\bmobile\s+(?:\w+\s+)?(?:engineer|developer|architect)\b"`, `r"\bios\s+(?:\w+\s+)?(?:engineer|developer)\b"`, `r"\bandroid\s+(?:\w+\s+)?(?:engineer|developer)\b"`, `r"\breact native\b"`, `r"\bflutter\b"` | `("mobile engineer", "ios developer")` |
| `devops` | `DevOps, SRE and cloud` | `r"\bdevops\b"`, `r"\bdevsecops\b"`, `r"\bsre\b"`, `r"\bsite reliability\b"`, `r"\bplatform engineer"`, `r"\binfrastructure engineer"`, `r"\bcloud (?:engineer|architect|developer)\b"`, `r"\bsystems? (?:engineer|administrator|admin)\b"`, `r"\bsysadmin\b"`, `r"\brelease engineer"`, `r"\bbuild engineer"`, `r"\bnetwork engineer"` | `("devops engineer", "site reliability engineer")` |
| `data` | `Data and analytics` | `r"\bdata (?:engineer|analyst|scientist|architect|analytics|platform)"`, `r"\banalytics engineer"`, `r"\bbi (?:developer|analyst|engineer)\b"`, `r"\bbusiness intelligence\b"`, `r"\bdatabase (?:administrator|engineer|developer)\b"`, `r"\bdba\b"`, `r"\betl (?:developer|engineer)\b"`, `r"\bdata warehouse\b"` | `("data engineer", "data analyst")` |
| `ml-ai` | `Machine learning and AI` | `rf"\b{_AI_TERM}\b[\w\s/,&-]{{0,20}}?\b{_PERSON}\b"`, `rf"\b(?:engineer|scientist|researcher)\b[\w\s/,&-]{{0,15}}?\b{_AI_TERM}\b"`, `r"\bapplied scientist\b"`, `r"\bresearch (?:scientist|engineer)\b"`, `r"\bmlops\b"`, `r"\bprompt engineer"` | `("machine learning engineer", "ai engineer")` |
| `qa` | `QA and testing` | `r"\bqa\b"`, `r"\bquality assurance\b"`, `r"\bsdet\b"`, `r"\btest (?:engineer|automation|analyst)"`, `r"\bsoftware tester\b"`, `r"\bautomation (?:engineer|tester)\b"`, `r"\bquality engineer"` | `("qa engineer", "sdet")` |
| `security` | `Security` | `r"\bsecurity (?:engineer|analyst|architect|researcher|specialist|consultant|operations)"`, `r"\bappsec\b"`, `r"\binfosec\b"`, `r"\bcyber\s*security\b"`, `r"\bpenetration test"`, `r"\bpentest"`, `r"\bsoc analyst\b"`, `r"\bthreat (?:intelligence|hunter|analyst)"` | `("security engineer", "application security")` |
| `design` | `Product design and UX` | `r"\bux\b"`, `r"\bui/ux\b"`, `r"\bproduct designer\b"`, `r"\bui designer\b"`, `r"\buser experience\b"`, `r"\buser interface\b"`, `r"\binteraction designer\b"`, `r"\bdesign systems?\b"`, `r"\bvisual designer\b"`, `r"\bweb designer\b"` | `("product designer", "ux designer")` |
| `product` | `Product and project management` | `r"\bproduct (?:manager|owner|lead|analyst)\b"`, `r"\btechnical product\b"`, `r"\bprogram manager\b"`, `r"\bproject manager\b"`, `r"\bscrum master\b"`, `r"\bdelivery manager\b"`, `r"\bagile coach\b"`, `r"\bbusiness analyst\b"` | `("product manager", "technical program manager")` |
| `engineering-management` | `Engineering management` | `r"\bengineering manager\b"`, `r"\bhead of engineering\b"`, `r"\bvp (?:of )?engineering\b"`, `r"\bdirector of engineering\b"`, `r"\bcto\b"`, `r"\bchief technology officer\b"`, `r"\btech(?:nical)? lead\b"` | `("engineering manager", "technical lead")` |
| `support` | `Technical support and solutions` | `r"\b(?:technical|customer|it|application|product|desktop) support\b"`, `r"\bsupport engineer"`, `r"\bsolutions? (?:engineer|architect|consultant)"`, `r"\bsales engineer"`, `r"\bcustomer success engineer"`, `r"\btechnical account manager\b"`, `r"\b(?:implementation|integration) (?:engineer|specialist|consultant)"`, `r"\bit (?:administrator|specialist|technician)\b"`, `r"\bhelp ?desk\b"` | `("support engineer", "solutions engineer")` |
| `devrel-docs` | `Developer relations and technical writing` | `r"\bdeveloper (?:advocate|relations|evangelist|experience|educator)\b"`, `r"\bdevrel\b"`, `r"\btechnical writer\b"`, `r"\bdocumentation (?:engineer|writer)\b"` | `("developer advocate", "technical writer")` |
| `embedded` | `Embedded and hardware` | `r"\bembedded\b"`, `r"\bfirmware\b"`, `r"\bfpga\b"`, `r"\bhardware engineer\b"`, `r"\brobotics\b"`, `r"\biot (?:engineer|developer)"`, `r"\bverification engineer\b"` | `("embedded engineer", "firmware engineer")` |
| `game` | `Game development` | `r"\bgame (?:developer|engineer|designer|programmer)\b"`, `r"\bgameplay\b"`, `r"\bgraphics (?:engineer|programmer)\b"`, `r"\bunity (?:developer|engineer)\b"`, `r"\bunreal\b"` | `("game developer", "gameplay engineer")` |
| `web3` | `Blockchain and web3` | `r"\bblockchain\b"`, `r"\bweb3\b"`, `r"\bsmart contract\b"`, `r"\bsolidity\b"`, `r"\bcrypto (?:engineer|developer)\b"`, `r"\bprotocol engineer\b"` | `("blockchain engineer", "smart contract developer")` |

Trailing-boundary quirks to preserve exactly:

- `devops`: `\bplatform engineer`, `\binfrastructure engineer`, `\brelease engineer`,
  `\bbuild engineer`, `\bnetwork engineer`, `\bprompt engineer`, `\bsupport engineer` have
  **no trailing `\b`**. They therefore match prefixes such as "Platform Engineering".
- `data`: `\bdata (...|platform)` has no trailing `\b`; matches "Data Platform Team".
- `qa`: `\btest (...)` and `\bquality engineer` have no trailing `\b`.
- `security`: the first `\bsecurity (...)` group has no trailing `\b`.
- `support`: several alternatives have no trailing `\b`.
- `embedded`: `\biot (?:engineer|developer)` has no trailing `\b`.
- Do not add boundaries "for cleanliness"; that changes match sets.

### 3.4 Match precedence / families returned

```python
@lru_cache(maxsize=16384)
def _families_of(title: str) -> tuple[str, ...]:
    return tuple(family.key for family in ROLE_FAMILIES if family.pattern.search(title))


def matching_families(title: str) -> list[str]:
    return list(_families_of(title or ""))


def is_tech_title(title: str) -> bool:
    return bool(_families_of(title or ""))
```

- Evaluate **all 18 patterns**, in declaration order, and return every match. This is not
  first-match-wins.
- Cache key is the raw title string (case-sensitive, no normalization), `maxsize=16384`.
  `title or ""` is passed from the public functions. Because the cache is on the raw title,
  `"Backend Engineer"` and `"backend engineer"` are separate entries.
- `is_tech_title` is true for any non-empty match set.
- Examples (verified): `"Gameplay Programmer"` -> `["software-engineer", "game"]`;
  `"Technical Programmer"` -> software-engineer; `"AI Sales Manager"` -> `[]`;
  `"React Native Engineer"` -> `["mobile"]`; `"Software Engineer, Payments"` ->
  `["software-engineer"]`; `"Python Developer"` -> `["software-engineer"]`.

### 3.5 Role-value splitting and `matches_roles`

```python
def split_role_values(values: list[str] | None) -> tuple[list[str], list[str]]:
    """Separate known family keys from free text kept from older profiles."""
    keys: list[str] = []
    custom: list[str] = []
    for value in values or []:
        normalized = value.strip().casefold()
        if not normalized:
            continue
        if normalized in FAMILIES_BY_KEY:
            if normalized not in keys:
                keys.append(normalized)
        elif normalized not in custom:
            custom.append(normalized)
    return keys, custom


def matches_roles(title, role_values, custom_keywords=None) -> bool:
    keys, free_text = split_role_values(role_values)
    keywords = free_text + [item.strip().casefold() for item in custom_keywords or [] if item.strip()]
    lowered = (title or "").casefold()
    if any(keyword in lowered for keyword in keywords):
        return True
    if keys:
        return not set(keys).isdisjoint(_families_of(title or ""))
    return False if keywords else bool(_families_of(title or ""))
```

Exact semantics:

- `split_role_values`: strip + casefold each value; skip empties; known keys go to `keys`
  deduped in first-seen order; everything else goes to `custom` deduped in first-seen order.
  Case is folded for both, so `"Backend"` becomes `"backend"` and is a known key;
  `"Wizard"` becomes `"wizard"` free text.
- `keywords`: legacy free text first, then `custom_keywords` in input order, each
  `strip().casefold()`, empties skipped. Duplicates are not removed here.
- Keyword match is a **plain substring** test against the casefolded title, not a regex and
  not word-bounded. `"wizard"` matches `"Cloud Wizard"`; `"recruiter"` matches
  `"Technical Recruiter"`. A one-letter keyword matches almost anything.
- Order of checks:
  1. If any keyword is a substring of the title -> `True`.
  2. Else if at least one known family key is selected -> `True` only if the title's matched
     families intersect the selected keys. Keywords cannot force a `True` here beyond step 1,
     and a non-matching keyword does not suppress a family match.
  3. Else (no keys): if any keywords exist (none matched) -> `False`; if no keywords at all
     -> `True` only when the title matches at least one tech family.
- Consequences:
  - `matches_roles("Backend Engineer", [])` -> True (any tech family).
  - `matches_roles("Account Executive", [])` -> False.
  - `matches_roles("DevOps Engineer", ["backend","full-stack"])` -> False.
  - `matches_roles("Technical Recruiter", [], ["recruiter"])` -> True.
  - `matches_roles("Backend Engineer", [], ["recruiter"])` -> False: custom words replace
    the "all tech" fallback when they do not match.
  - `matches_roles("Cloud Wizard", ["wizard"])` -> True: free text from legacy profiles.
- Title case: keyword checks use `.casefold()`; family patterns use the original title with
  `re.IGNORECASE`. In `score_job` the title passed here has already been `.lower()`ed, which
  is equivalent for ASCII.

### 3.6 Search phrases

```python
def search_phrases_for(role_values: list[str] | None) -> list[str]:
    keys, _custom = split_role_values(role_values)
    chosen = keys or list(ALL_FAMILY_KEYS)
    phrases: list[str] = []
    for key in chosen:
        for phrase in FAMILIES_BY_KEY[key].search_phrases:
            if phrase not in phrases:
                phrases.append(phrase)
    return phrases
```

- Known keys only; free text is ignored. No keys => all 18 families => 36 unique phrases.
- Phrases preserve family order then tuple order; duplicates across families are removed
  (none currently duplicate).
- `search_phrases_for(["backend"])` => `["backend engineer", "backend developer"]`.

### 3.7 Role vectors

| title | expected families |
|---|---|
| `Senior Backend Engineer` | `backend` |
| `Front-End Developer` | `frontend` |
| `Full Stack Engineer` | `full-stack` |
| `Software Engineer, Payments` | `software-engineer` |
| `Python Developer` | `software-engineer` |
| `iOS Engineer` | `mobile` |
| `Site Reliability Engineer` | `devops` |
| `Platform Engineer` | `devops` |
| `Data Analyst` | `data` |
| `Machine Learning Engineer` | `ml-ai` |
| `AI Engineer` | `ml-ai` |
| `Senior Product Designer` | `design` |
| `Technical Program Manager` | `product` |
| `QA Automation Engineer` | `qa` |
| `Application Security Engineer` | `security` |
| `Technical Writer` | `devrel-docs` |
| `Solutions Engineer` | `support` |
| `Engineering Manager` | `engineering-management` |
| `Firmware Engineer` | `embedded` |
| `Gameplay Programmer` | `game` (and `software-engineer`) |
| `Solidity Developer` | `web3` |

Non-tech: `Account Executive`, `Sales Manager`, `Marketing Manager`, `Recruiter`,
`Business Developer`, `AI Sales Manager`, `Designer`, `Office Manager`, `""` -> no families.

---

## 4. CV SERVICE (`cv.py` + `routes/cv.py`)

### 4.1 Limits, types and constants

```python
MAX_TEXT_CHARS = 60_000
MAX_PDF_PAGES = 12
MAX_DOCX_XML_BYTES = 15_000_000

PDF_TYPE = "application/pdf"
DOCX_TYPE = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
TEXT_TYPE = "text/plain; charset=utf-8"
```

- Upload size cap: `settings.cv_max_bytes`, default **3_000_000** bytes (3 MB).
- Minimum readable content: `len(text.strip()) < 40` => HTTP 422 with
  `"No readable text was found. Scanned images are not supported; upload a text-based PDF or a .docx."`
- Empty body => HTTP 422 `"The file is empty."`.
- Accepted kinds: `pdf`, `docx`, `text`. No images, no legacy `.doc`, no RTF.
- The upload body is the **raw request body**, not multipart. Original filename comes from
  the `X-Filename` header (`request.headers.get("x-filename")`).
- Max stored field sizes: filename 255 (schema), content type 100, size int, extracted text
  `Text`; file bytes are stored in Postgres `bytea` (`LargeBinary`), one row per user
  (`user_id` unique). There is no disk/blob storage and no signed URL.
- The service performs no AI/network calls.

### 4.2 Kind detection (content, never filename/declared type)

```python
class CvError(ValueError):
    """The file is not a CV we can read. The message is safe to show to the user."""


def detect_kind(data: bytes) -> str:
    """Identify the file from its content, not its name or declared type."""
    if data.startswith(b"%PDF-"):
        return "pdf"
    if data.startswith(b"PK\x03\x04"):
        return "docx"
    if b"\x00" not in data[:4096]:
        return "text"
    raise CvError("Upload a PDF, a Word (.docx) file, or a plain text file.")
```

- PDF check is the first 5 bytes `%PDF-`. ZIP check is `PK\x03\x04`; any such ZIP is treated
  as DOCX and later rejected if `word/document.xml` is missing.
- Text is "anything with no NUL byte in the first 4096 bytes". A binary without NUL in that
  window is misclassified as text (then likely fails later decoding/text checks).
- Otherwise the exact error above.
- `content_type_for(kind)`: `pdf` -> PDF_TYPE, `docx` -> DOCX_TYPE, `text` -> TEXT_TYPE
  (`text/plain; charset=utf-8`).

### 4.3 Text extraction

```python
def extract_text(kind: str, data: bytes) -> str:
    if kind == "pdf":
        text = _pdf_text(data)
    elif kind == "docx":
        text = _docx_text(data)
    else:
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            text = data.decode("latin-1")
    text = re.sub(r"[ \t\r\f\v]+", " ", text)
    text = re.sub(r" ?\n ?", "\n", text)
    text = re.sub(r"\n{3,}", "\n\n", text).strip()
    return text[:MAX_TEXT_CHARS]
```

Normalization order is exact:

1. Runs of space, tab, CR, form-feed, vertical-tab -> single space. **Newlines are not
   collapsed here.**
2. Optional single space before/after a newline -> newline (removes indentation/spacing
   adjacent to line breaks).
3. Three or more newlines -> exactly two.
4. `.strip()` then truncate to 60,000 chars (Unicode code points, Python string indexing).

`\f` and `\v` are removed within the first regex; Unicode spaces (e.g. NBSP) are not matched.

PDF (`pypdf` imported lazily):

```python
def _pdf_text(data: bytes) -> str:
    from pypdf import PdfReader
    from pypdf.errors import PyPdfError

    try:
        reader = PdfReader(io.BytesIO(data))
        if reader.is_encrypted:
            raise CvError("This PDF is password protected. Remove the password and upload it again.")
        pages = reader.pages[:MAX_PDF_PAGES]
        return "\n".join((page.extract_text() or "") for page in pages)
    except CvError:
        raise
    except (PyPdfError, ValueError, KeyError, TypeError, OSError, RecursionError) as error:
        raise CvError("Could not read this PDF. Try exporting it again or upload a .docx.") from error
```

- Only the **first 12 pages** are read; pages joined with `"\n"`.
- `is_encrypted` (password-protected) is rejected with the exact message above.
- Other listed exception types -> exact generic PDF error. Any other exception type would
  propagate (not converted).
- Empty extraction is allowed (`""`); the 40-char route check may reject it later.

DOCX:

```python
def _docx_text(data: bytes) -> str:
    try:
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            info = archive.getinfo("word/document.xml")
            if info.file_size > MAX_DOCX_XML_BYTES:
                raise CvError("This Word file is too large to read.")
            xml = archive.read(info).decode("utf-8", errors="replace")
    except KeyError as error:
        raise CvError("This does not look like a Word (.docx) document.") from error
    except zipfile.BadZipFile as error:
        raise CvError("Could not read this Word file.") from error
    xml = re.sub(r"</w:p>|<w:br\s*/>", "\n", xml)
    xml = re.sub(r"<w:tab\s*/>", "\t", xml)
    return html.unescape(re.sub(r"<[^>]+>", "", xml))
```

- Size check is on the **uncompressed** `word/document.xml` (`ZipInfo.file_size`), limit
  15,000,000 bytes.
- Missing entry -> exact "does not look like a Word" error; bad ZIP -> exact "Could not read
  this Word file.".
- `</w:p>` and `<w:br .../>` -> newline; `<w:tab .../>` -> tab; all remaining tags removed
  (empty string replacement, so text can concatenate across elements); then HTML entity
  unescape. No XML parser, so malformed XML is handled by regex only.

Plain text: UTF-8 strict, falling back to **latin-1** (which never fails for arbitrary
bytes). Then the same normalization.

### 4.4 Skill vocabulary and suggestion patterns

```python
_SKILLS = (
    "Python JavaScript TypeScript Java Kotlin Swift Go Golang Rust Ruby PHP Scala Elixir Dart Perl Lua Haskell "
    "C++ C# .NET Bash PowerShell SQL NoSQL GraphQL HTML CSS Sass "
    "React Next.js Vue Nuxt Angular Svelte Redux Tailwind Bootstrap jQuery "
    "Node.js Express NestJS Django Flask FastAPI Spring Laravel Rails Symfony ASP.NET "
    "React-Native Flutter Android iOS SwiftUI Jetpack "
    "PostgreSQL MySQL SQLite MongoDB Redis Cassandra DynamoDB Elasticsearch Kafka RabbitMQ Snowflake BigQuery Redshift "
    "AWS Azure GCP Docker Kubernetes Terraform Ansible Jenkins GitHub-Actions GitLab-CI CI/CD Linux Nginx Prometheus Grafana "
    "Pandas NumPy SciPy Scikit-learn TensorFlow PyTorch Keras OpenCV MediaPipe Spark Hadoop Airflow dbt Tableau Power-BI "
    "Machine-Learning Deep-Learning NLP LLM Computer-Vision MLOps "
    "Git REST gRPC WebSockets OAuth JWT Microservices Agile Scrum Jira Figma Selenium Cypress Playwright Jest Pytest "
    "Unity Unreal Godot GDScript Blender OpenGL Vulkan Arduino Raspberry-Pi Embedded FPGA Solidity"
).split()


def _skill_label(token: str) -> str:
    return token.replace("-", " ")


def _skill_pattern(label: str) -> re.Pattern[str]:
    escaped = re.escape(label).replace(r"\ ", r"[\s-]+")
    return re.compile(rf"(?<![\w+#]){escaped}(?![\w+#])", re.IGNORECASE)


_SKILL_PATTERNS = [(_skill_label(token), _skill_pattern(_skill_label(token))) for token in _SKILLS]
SKILL_LABELS: tuple[str, ...] = tuple(label for label, _pattern in _SKILL_PATTERNS)
```

- There are 132 tokens/labels. Token order is preserved; this is the order of suggestions.
- Hyphens in tokens become spaces in labels (e.g. `React-Native` -> `React Native`,
  `Machine-Learning` -> `Machine Learning`, `Power-BI` -> `Power BI`, `Raspberry-Pi` ->
  `Raspberry Pi`, `GitHub-Actions` -> `GitHub Actions`). `.NET`, `C++`, `C#`, `Node.js`,
  `Next.js`, `ASP.NET`, `CI/CD` are unchanged.
- Label escaped, then escaped spaces become `[\s-]+`; boundaries forbid `\w`, `+`, `#` on
  both sides; `re.IGNORECASE`; unanchored search.
- Consequence: `React Native` and `React-Native` match the same pattern; `Java` will not
  match inside `JavaScript`; `Go` will not match inside `Good` or `Django`; `C++` will not
  match inside `C++17`.
- This is the same `SKILL_LABELS` vocabulary used by `job_scorer._TERMS_RE` (section 1.6).

```python
_NOT_NAMES = {"curriculum vitae", "resume", "résumé", "cv", "profile", "summary", "contact"}
_NAME_RE = re.compile(r"[A-Z][A-Za-z'’.-]+(?: [A-Z][A-Za-z'’.-]+){1,3}")


def suggest_profile(text: str) -> CvSuggestions:
    skills = [label for label, pattern in _SKILL_PATTERNS if pattern.search(text)]
    return CvSuggestions(full_name=_guess_name(text), skills=skills)


def _guess_name(text: str) -> str | None:
    lines = [line.strip() for line in text.splitlines() if line.strip()][:6]
    for line in lines:
        candidate = line.title() if line.isupper() else line
        if (
            _NAME_RE.fullmatch(candidate)
            and candidate.casefold() not in _NOT_NAMES
            and not any(character.isdigit() for character in candidate)
        ):
            return candidate
    return None
```

Exact name algorithm:

- Consider the first 6 non-empty lines after `.strip()` of each line, in order.
- If a line is all uppercase (`str.isupper()`), apply `.title()` first (`"JANE EXAMPLE"` ->
  `"Jane Example"`). Note `.title()` lowercases the rest and capitalizes after punctuation.
- Candidate must **fullmatch** the name regex: 2-4 capitalized words (first char `A-Z`,
  subsequent chars `A-Za-z`, apostrophes `'’`, dot, hyphen; words separated by a single
  ASCII space). Names with more than 4 words, digits, accents outside `A-Za-z`, or non-ASCII
  capitals will not match.
- Rejected if casefolded candidate is in `_NOT_NAMES` (so `"Curriculum Vitae"`,
  `"Resume"`, `"Résumé"`, `"CV"`, `"Profile"`, `"Summary"`, `"Contact"`).
- Rejected if any character `isdigit()`.
- Returns the first accepted line, else `None`.
- The route recomputes `suggest_profile(document.extracted_text)` on every GET/PUT response;
  suggestions are not stored.

Contact redaction:

```python
_EMAIL_RE = re.compile(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+")
_PHONE_RE = re.compile(r"(?<!\w)\+?\d[\d\s().-]{7,}\d(?!\w)")


def redact_contact_details(text: str) -> str:
    """Remove emails and phone numbers before text is sent to any outside service."""
    return _PHONE_RE.sub("[phone]", _EMAIL_RE.sub("[email]", text))
```

- Email replaced first, then phone. Phone requires 9+ digits total (`\d` + 7.. + `\d`),
  optional `+`, allows spaces/dots/parentheses/hyphens; not adjacent to word chars.
- Replacements are literal `[email]` and `[phone]`.

### 4.5 Upload / read / download / delete algorithm

Upload (`PUT /profile/cv`):

1. If `Content-Length` header is all digits and `> cv_max_bytes`, immediately HTTP 413
   `"The file is too large."` (before reading).
2. Stream the body; after each chunk, if cumulative `> cv_max_bytes`, HTTP 413 same message.
   No `Content-Length` is trusted beyond this pre-check; the streamed total is authoritative.
3. Empty body -> `CvError("The file is empty.")` -> HTTP 422.
4. `detect_kind` -> `extract_text`; any `CvError` -> HTTP 422 with its message verbatim.
5. If `len(text.strip()) < 40` -> HTTP 422 "No readable text was found. Scanned images are
   not supported; upload a text-based PDF or a .docx."
6. Select `CvDocument` by `user_id`; create one if absent. Overwrite filename, content type,
   size, bytes, extracted text. Commit + refresh.
7. Response `CvRead`: filename, content_type, size_bytes, uploaded_at, `text_characters =
   len(extracted_text)`, suggestions (name + vocabulary-ordered skills).
8. The extraction/store work runs in a threadpool (`run_in_threadpool`); the DB session is
   the request session.

Filename sanitization:

```python
_EXTENSIONS = {"pdf": ".pdf", "docx": ".docx", "text": ".txt"}


def _safe_filename(raw: str | None, kind: str) -> str:
    name = PurePosixPath(unquote(raw or "").replace("\\", "/")).name
    name = re.sub(r"[^A-Za-z0-9._ -]", "_", name).strip(" .")[:120]
    extension = _EXTENSIONS[kind]
    if not name:
        name = "cv"
    if not name.lower().endswith(extension):
        name = f"{name.rsplit('.', 1)[0] if '.' in name else name}{extension}"
    return name
```

- URL-decode with `unquote`, treat backslashes as separators, take the basename only.
- Replace every char not `[A-Za-z0-9._ -]` with `_`; strip leading/trailing spaces and dots;
  truncate to 120 chars.
- Empty -> `"cv"`.
- If the lowercased name does not already end with the kind's extension, replace the last
  extension (text after the last dot is dropped) or append the extension if there is no dot.
  Examples: `report.pdf` for kind `text` -> `report.txt`; `cv.tar.gz` for pdf ->
  `cv.tar.pdf`; `NOTES.PDF` for pdf stays `NOTES.PDF`.

Download (`GET /profile/cv/download`):

- No row -> 404 `"No CV uploaded"`.
- Returns the **original uploaded bytes** (`document.data`) and stored `content_type`.
  There is **no DOCX/TXT generation** and no PDF rendering anywhere in the codebase.
- Headers exact:

```
Content-Disposition: attachment; filename*=UTF-8''{quote(document.filename)}
X-Content-Type-Options: nosniff
Cache-Control: private, no-store
```

`urllib.parse.quote` with its default safe `'/'`; filenames are sanitized so contain no
slash. Existing middleware would set `nosniff` anyway; the handler sets it explicitly.

Read (`GET /profile/cv`): no row -> `None` (200 null body per response model); otherwise
same `CvRead` shape and recomputed suggestions.

Delete (`DELETE /profile/cv`): delete the row if present, commit, always 204 (even when no
row existed).

### 4.6 CV vectors

- `detect_kind(b"%PDF-1.7 ...") == "pdf"`.
- Any ZIP with `word/document.xml` -> `"docx"`.
- `detect_kind(b"plain words") == "text"`.
- `detect_kind(b"\x89PNG\r\n\x1a\n\x00\x00binary")` raises `CvError`.
- `extract_text("text", "Résumé of Jane".encode("utf-8")) == "Résumé of Jane"`.
- DOCX paragraphs produce newlines; no `<w:` remains.
- A ZIP with only `other.txt` raises `CvError` whose message contains `"Word"`.
- `extract_text("pdf", synthetic one-page PDF)` contains the text.
- Garbage starting `%PDF-1.4` raises `CvError`.
- For the CV text in `test_cv.py`, `suggest_profile` returns
  `full_name == "Jane Example"` and skills in **vocabulary order**:
  `['Python', 'Rust', 'C++', 'React', 'Next.js', 'Node.js', 'FastAPI', 'PostgreSQL',
  'AWS', 'Docker', 'Kubernetes', 'Terraform']`.
  `"Java"` and `"Go"` are absent (no partial matches).
- `suggest_profile("Curriculum Vitae\nAda Lovelace\nEngineer").full_name == "Ada Lovelace"`.
- `suggest_profile("RESUME\n2020-2024 Experience\nsome text").full_name is None`.
- `redact_contact_details(CV_TEXT)` removes `jane@example.com` and `555`, inserts
  `[email]` and `[phone]`, and leaves `FastAPI` intact.

---

## 5. COMPANIES / BOARDS

There is no `companies.py` service. Company logic is the route + model constraints + the
discovery/collector helpers below.

### 5.1 Model and uniqueness

```python
class Company(Base):
    __tablename__ = "companies"
    __table_args__ = (UniqueConstraint("ats_type", "ats_slug", name="uq_companies_ats_type_slug"),)

    id: Mapped[int] = mapped_column(primary_key=True)
    name: Mapped[str] = mapped_column(String(255), unique=True, nullable=False)
    website: Mapped[str | None] = mapped_column(String(2048))
    ats_type: Mapped[str] = mapped_column(String(32), nullable=False)
    ats_slug: Mapped[str] = mapped_column(String(255), nullable=False)
    created_at: Mapped[datetime] = mapped_column(server_default=func.now(), nullable=False)
```

Two independent DB uniqueness rules:

1. `name` is globally unique (case-sensitive in Postgres unless a CI collation is used).
2. `(ats_type, ats_slug)` is unique; `ats_slug` comparison is case-sensitive at the DB level.

Creation validation (`CompanyCreate`):

- `name`: string, min length 1, max 255.
- `ats_type`: literal one of `greenhouse`, `lever`, `ashby`, `workable`.
- `ats_slug`: regex `^[A-Za-z0-9._-]{1,255}$`.
- `website`: optional string max 2048; no URL validation.

### 5.2 Create / list algorithm

```python
@router.get("", response_model=list[CompanyRead])
def list_companies(_user=Depends(get_current_user), db=Depends(get_db)):
    return list(db.scalars(select(Company).order_by(Company.name)).all())


@router.post("", response_model=CompanyRead, status_code=status.HTTP_201_CREATED)
def create_company(payload: CompanyCreate, _admin=Depends(require_admin), db=Depends(get_db)):
    company = Company(**payload.model_dump())
    db.add(company)
    try:
        db.commit()
        db.refresh(company)
    except IntegrityError as error:
        db.rollback()
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail="A company with this name or ATS board slug already exists",
        ) from error
    return company
```

- List: any authenticated (active) user; ordered by `name` ascending; no pagination/filter.
- Create: admin only. No pre-check query; relies on DB constraints. Any `IntegrityError`
  (name or ats pair) -> 409 with exactly
  `"A company with this name or ATS board slug already exists"`. Roll back first.
- No update/delete endpoints.
- `workable` is accepted by the API but has **no collector** (only greenhouse/lever/ashby are
  enabled; get_collector returns `CollectorUnavailableError`), so such companies are stored
  and skipped by the worker.

### 5.3 Default discovery sources / board set

`default_sources(db)`:

```python
wanted: list[str] = []
for roles in db.scalars(select(Profile.target_roles)).all():
    wanted.extend(roles or [])
queries = build_search_queries(wanted or None)
sources: list[UrlSource] = [
    SearchSource(provider, budget, queries, settings.discovery_max_queries_per_run)
    for provider, budget in configured_search_providers()
]
if settings.commoncrawl_enabled:
    sources.append(CommonCrawlSource())
return sources
```

- Targets are the **union of all users' `Profile.target_roles`**, in DB row order and list
  order. Duplicates are not removed, but `build_search_queries` uses only `split_role_values`
  known keys and dedupes phrases, so duplicates collapse.
- Empty union -> `build_search_queries([])` -> all families.
- One `SearchSource` per configured provider (serpapi, then serper), then CommonCrawl if
  enabled. Provider order is fixed by `configured_search_providers()`.
- If no providers configured and CommonCrawl disabled: sources list is empty; discovery runs
  with 0 URLs and still records a completion event.

### 5.4 Dedupe in discovery and collection

Discovery candidate dedupe (section 7):

- URL -> candidate key is `(ats_type, slug.casefold())`; first spelling seen for a key wins
  via `dict.setdefault`.
- Existing companies are compared as `(company.ats_type, company.ats_slug.casefold())`.
  Thus `Acme` and `acme` are treated as the same known company for discovery purposes, even
  though the DB unique constraint is exact-case.
- `_create_company` tries two names in order: `display_name(slug)` and
  `display_name(slug) + " (" + ats_type + ")"`, each in its own savepoint; an
  `IntegrityError` on either name/ATS pair moves to the next; both failing returns `None`
  (candidate status becomes `rejected`, reason `"name already in use"` when the board
  validated OK).

```python
def display_name(slug: str) -> str:
    words = slug.replace("_", " ").replace("-", " ").replace(".", " ").split()
    return " ".join(word.capitalize() for word in words) or slug
```

- `capitalize()` lowercases the rest of each word: `"ACME"` -> `"Acme"`, `"big_co.io"` ->
  `"Big Co Io"`, `"acme-labs"` -> `"Acme Labs"`. Empty/symbol-only slug -> original slug
  (which would fail validation/other rules elsewhere).

Collector-level dedupe (`collectors/base.py`):

- `dedupe_snapshot(jobs)` maps `url -> job`, first wins via `setdefault`; any job with an
  empty URL raises `CollectorError("collector normalized a job without a URL")`.
- For company sync, existing rows are all jobs with `company_id == company.id`, keyed by URL.
  For board sync, existing rows are all jobs with `source == source`, keyed by URL.
- If a snapshot URL is not already keyed, a global lookup by URL is done. If it exists for a
  different company -> `CollectorError("job URL is already assigned to a different company: <url>")`;
  for board sync, different source ->
  `CollectorError("job URL is already assigned to a different source: <url>")`.
- Rows absent from a complete snapshot are deactivated (`is_active = False`); company sync is
  always treated as a complete snapshot; board sync only when `snapshot.complete`.
- Signals are reused/recomputed by `_signals_for_values` (section 2).

---

## 6. GMAIL SERVICE (`gmail.py`)

Constants:

```python
GOOGLE_AUTHORIZE_URL = "https://accounts.google.com/o/oauth2/v2/auth"
GOOGLE_TOKEN_URL = "https://oauth2.googleapis.com/token"
GOOGLE_USERINFO_URL = "https://openidconnect.googleapis.com/v1/userinfo"
GMAIL_API = "https://gmail.googleapis.com/gmail/v1/users/me"
GMAIL_SCOPE = "https://www.googleapis.com/auth/gmail.metadata"
STATE_TTL = timedelta(minutes=10)
```

Errors: `GmailError(RuntimeError)`, `GmailValidationError(GmailError)`.

### 6.1 Encryption / token storage

```python
def _fernet() -> Fernet:
    key = base64.urlsafe_b64encode(hashlib.sha256(settings.secret_key.encode()).digest())
    return Fernet(key)


def _encrypt(value: str) -> str:
    return _fernet().encrypt(value.encode()).decode()


def _decrypt(value: str) -> str:
    try:
        return _fernet().decrypt(value.encode()).decode()
    except InvalidToken as error:
        raise GmailError("Stored Gmail credentials cannot be decrypted; check SECRET_KEY.") from error
```

- Fernet key derives from SHA-256 of `SECRET_KEY` bytes, urlsafe-base64 encoded.
- Ciphertext is stored as a base64 string in `Text` columns.
- A different `SECRET_KEY` makes existing credentials undecryptable with the exact error
  above. Rotating the key invalidates connections.

### 6.2 OAuth start

```python
def start_oauth(db: Session, user: User) -> str:
    _ensure_oauth_configured()     # client_id AND client_secret AND redirect_uri
    state = secrets.token_urlsafe(32)
    connection = db.scalar(select(GmailConnection).where(GmailConnection.user_id == user.id))
    if connection is None:
        connection = GmailConnection(
            user_id=user.id,
            gmail_address="pending",
            access_token_encrypted="pending",
            refresh_token_encrypted="pending",
            access_token_expires_at=_now(),
        )
        db.add(connection)
    connection.oauth_state_hash = hashlib.sha256(state.encode()).hexdigest()
    connection.oauth_state_expires_at = _now() + STATE_TTL
    db.commit()
    params = {
        "client_id": settings.gmail_client_id,
        "redirect_uri": settings.gmail_redirect_uri,
        "response_type": "code",
        "scope": f"openid email {GMAIL_SCOPE}",
        "access_type": "offline",
        "prompt": "consent",
        "include_granted_scopes": "true",
        "state": state,
    }
    return f"{GOOGLE_AUTHORIZE_URL}?{urlencode(params)}"
```

- Reuses the existing connection row if present; overwrites only the OAuth state hash/expiry
  (placeholder tokens/address remain until callback).
- State is 32 random bytes from `secrets.token_urlsafe` (43-char URL-safe text); only its
  SHA-256 hex digest is persisted, and it expires after **10 minutes**.
- `urlencode` preserves the parameter insertion order shown; scope is
  `openid email https://www.googleapis.com/auth/gmail.metadata` with spaces encoded as `+`.
- Missing any of client id/secret/redirect URI -> `GmailError("Gmail OAuth is not
  configured on this server.")` before any DB write.
- Commit happens before the URL is returned.

### 6.3 OAuth callback (`finish_oauth`)

1. Re-check OAuth configuration.
2. `state_hash = sha256(state)`; look up `GmailConnection.oauth_state_hash == state_hash`.
3. Reject unless a row exists, `oauth_state_expires_at` is non-null, and
   `oauth_state_expires_at >= now` (comparison failure is `< _now()` -> reject). Error:
   `"Gmail authorization expired; please try again."`.
4. Clear `oauth_state_hash` and `oauth_state_expires_at`, then **commit immediately** (state
   is single-use even if token exchange later fails).
5. POST to the token endpoint with
   `{code, client_id, client_secret, redirect_uri, grant_type: "authorization_code"}`;
   timeout `settings.api_timeout_seconds`. Any `httpx.HTTPError`/JSON error ->
   `"Google OAuth request failed."`; non-dict or payload with `error` ->
   `"Google OAuth returned an invalid token response."`.
6. Require a non-empty string `access_token`, else
   `"Google OAuth did not return an access token."`.
7. `refresh_token`: require non-empty string; if missing, try to decrypt the existing stored
   refresh token. If that also fails:
   `"Google did not provide a refresh token; authorize Gmail again."`.
8. GET userinfo with `Authorization: Bearer <access_token>`; errors ->
   `"Could not verify the connected Google account."`.
9. Require `identity["email"]` to be a string containing `@` and
   `identity["email_verified"] is True`; otherwise
   `"Google did not verify the connected Gmail address."`.
10. If the previously stored `gmail_address` is neither `"pending"` nor already the new
    address casefolded, delete all `TrackedGmailThread` rows and all `Email` rows for this
    user (switching accounts wipes tracking and imported replies), then set the casefolded
    address.
11. Encrypt and store access/refresh tokens. Access expiry:
    `_now() + timedelta(seconds=max(60, int(tokens.get("expires_in", 3600))))`.
    - Missing `expires_in` -> 3600 seconds. A value of `0`/negative becomes 60.
    - `int(...)` is called directly: `None` or non-numeric would raise (not converted).
12. Commit.

Only the `gmail.metadata` scope is requested: no message bodies/snippets, no `q` search.

### 6.4 Access token refresh

```python
def _access_token(db, connection, *, force_refresh: bool = False) -> str:
    _ensure_oauth_configured()
    if not force_refresh and connection.access_token_expires_at > _now() + timedelta(seconds=60):
        return _decrypt(connection.access_token_encrypted)
    tokens = _post_token({
        "client_id": ..., "client_secret": ...,
        "refresh_token": _decrypt(connection.refresh_token_encrypted),
        "grant_type": "refresh_token",
    })
    token = tokens.get("access_token")
    if not isinstance(token, str) or not token:
        raise GmailError("Google did not return a refreshed access token.")
    connection.access_token_encrypted = _encrypt(token)
    if isinstance(tokens.get("refresh_token"), str):
        connection.refresh_token_encrypted = _encrypt(tokens["refresh_token"])
    connection.access_token_expires_at = _now() + timedelta(
        seconds=max(60, int(tokens.get("expires_in", 3600)))
    )
    db.flush()
    return token
```

- Reuse only if expiry is **more than 60 seconds in the future**. Otherwise refresh.
- Rotated refresh tokens are stored when the response contains a string one.
- `flush` only; the caller's commit persists (or its rollback discards).
- Token/refresh failures use the exact `_post_token` messages above.

### 6.5 API request wrapper and thread helpers

```python
def _gmail_request(db, connection, path, *, params=None) -> dict:
    for attempt in range(2):
        token = _access_token(db, connection, force_refresh=bool(attempt))
        try:
            response = httpx.get(
                f"{GMAIL_API}/{path.lstrip('/')}",
                params=params,
                headers={"Authorization": f"Bearer {token}"},
                timeout=settings.api_timeout_seconds,
            )
        except httpx.HTTPError as error:
            raise GmailError("Gmail API request failed.") from error
        if response.status_code == 401 and attempt == 0:
            continue
        try:
            response.raise_for_status()
            payload = response.json()
        except (httpx.HTTPError, ValueError) as error:
            raise GmailError(f"Gmail API returned HTTP {response.status_code}.") from error
        if not isinstance(payload, dict):
            raise GmailError("Gmail API returned an invalid response.")
        return payload
    raise GmailError("Gmail authorization expired; reconnect the account.")
```

- Exactly 2 attempts. Attempt 0 uses the cached token; on HTTP 401 it retries once with
  `force_refresh=True`. Any other non-2xx raises with the HTTP code; non-JSON likewise.
- Transport failure is **not retried** here (`"Gmail API request failed."`).
- If both attempts end in 401, the final error is
  `"Gmail authorization expired; reconnect the account."`.

```python
def _thread(db, connection, thread_id) -> dict:
    payload = _gmail_request(
        db, connection, f"threads/{thread_id}",
        params={
            "format": "metadata",
            "metadataHeaders": ["From", "To", "Subject", "Date", "Message-ID"],
        },
    )
    if not isinstance(payload.get("messages"), list):
        raise GmailError("Gmail returned a thread without messages.")
    return payload
```

Header/sender/date helpers:

```python
def _headers(message) -> dict[str, str]:
    payload = message.get("payload")
    headers = payload.get("headers", []) if isinstance(payload, dict) else []
    return {
        str(item.get("name", "")).casefold(): str(item.get("value", ""))
        for item in headers
        if isinstance(item, dict)
    }


def _sender(message) -> str:
    return parseaddr(_headers(message).get("from", ""))[1].casefold()


def _internal_date(message) -> int:
    try:
        return int(message.get("internalDate", 0))
    except (TypeError, ValueError):
        return 0


def _sent_by_user(thread, gmail_address) -> bool:
    return any(
        gmail_address == _sender(message)
        and isinstance(message.get("labelIds"), list)
        and "SENT" in message["labelIds"]
        for message in thread["messages"]
    )
```

- Header names are casefolded; duplicate names: later header wins.
- `_sender` uses `email.utils.parseaddr` and takes the address part, casefolded (so
  `"Hiring Team <Recruiter@Example.com>"` -> `"recruiter@example.com"`).
- `_internal_date` is Gmail's **milliseconds since epoch**, 0 on missing/malformed.
- A thread "was sent by the user" if **any** message has sender equal to the connected
  address (already casefolded) and a `labelIds` list containing `"SENT"`.

### 6.6 `recent_sent_threads` (thread listing)

```python
def recent_sent_threads(db, connection, limit: int = 25) -> list[dict]:
    response = _gmail_request(
        db, connection, "threads",
        params={"labelIds": "SENT", "maxResults": min(max(limit, 1), 50)},
    )
    found_threads = response.get("threads", [])
    thread_ids = [
        item["id"]
        for item in (found_threads if isinstance(found_threads, list) else [])
        if isinstance(item, dict)
        and isinstance(item.get("id"), str)
        and item["id"].isalnum()
    ]
    tracked_rows = db.scalars(
        select(TrackedGmailThread).where(TrackedGmailThread.user_id == connection.user_id)
    ).all()
    tracked_by_thread = {item.thread_id: item for item in tracked_rows}
    results = []
    for thread_id in thread_ids:
        thread = _thread(db, connection, thread_id)
        if not _sent_by_user(thread, connection.gmail_address):
            continue
        messages = sorted(thread["messages"], key=_internal_date)
        headers = _headers(messages[-1])
        results.append({
            "thread_id": thread_id,
            "subject": headers.get("subject") or "(No subject)",
            "last_message_at": _internal_date(messages[-1]),
            "tracked": thread_id in tracked_by_thread,
            "tracked_id": tracked_by_thread[thread_id].id if thread_id in tracked_by_thread else None,
            "application_id": tracked_by_thread[thread_id].application_id
                              if thread_id in tracked_by_thread else None,
        })
    db.commit()
    return results
```

- Because the metadata scope forbids `q`, it asks for `labelIds=SENT`, `maxResults=clamp
  (limit,1,50)`, then still verifies a SENT-labeled message from the connected address.
- `limit` route validation is 1..50, default 25; the service additionally clamps.
- Thread ids must be strings and `.isalnum()` (Python Unicode alnum) to be used.
- Messages sorted ascending by `internalDate` (stable). Newest = last. Subject falls back to
  the literal `"(No subject)"`.
- An empty `messages` list cannot reach `messages[-1]`: `_sent_by_user` is a `any(...)` over
  the same list, so it returns `False` and the thread is skipped first. Do **not** mimic a
  guard by returning a placeholder row; the correct behaviour is to skip the thread.
- `last_message_at` is the newest `internalDate` in **milliseconds**, not a datetime.
- `tracked`/`tracked_id`/`application_id` come from all tracked rows of the user (not just
  SENT threads).
- One Gmail API call per thread (N+1 by design), plus the initial list call.
- Commits at the end (persists any token refresh).
- Route adds: no connected account (`gmail_address != "pending"` required) -> 409
  `"Connect a Gmail account first."`; `GmailError` -> 502.

### 6.7 `track_thread`

```python
def track_thread(db, connection, user_id, application_id, thread_id) -> TrackedGmailThread:
    application = db.scalar(
        select(Application).where(
            Application.id == application_id, Application.user_id == user_id
        )
    )
    if application is None:
        raise GmailValidationError("Application not found for this account.")
    existing = db.scalar(
        select(TrackedGmailThread).where(
            TrackedGmailThread.user_id == user_id,
            TrackedGmailThread.thread_id == thread_id,
        )
    )
    if existing is not None:
        existing.application_id = application.id
        db.commit()
        return existing
    thread = _thread(db, connection, thread_id)
    if not _sent_by_user(thread, connection.gmail_address):
        raise GmailValidationError(
            "Only a thread containing mail sent from this Gmail account can be tracked."
        )
    last_seen = max((_internal_date(message) for message in thread["messages"]), default=0)
    tracked = TrackedGmailThread(
        user_id=user_id,
        application_id=application.id,
        thread_id=thread_id,
        last_seen_internal_date=last_seen,
    )
    db.add(tracked)
    db.commit()
    db.refresh(tracked)
    return tracked
```

- Ownership of the application is verified first.
- The `(user_id, thread_id)` unique row is checked **before** fetching the thread; if it
  exists it is reassigned to the new application and committed (even if the thread no
  longer contains sent mail).
- New tracking verifies sent mail, sets `last_seen_internal_date` to the max internal date
  (0 for an empty message list, though `_thread` rejects a non-list `messages`; an empty list
  is allowed).
- `Thread_id` request validation is `^[A-Za-z0-9_-]+$`, 1..255, application id > 0
  (see SPEC_API).
- Unique constraint: `(user_id, thread_id)`.

### 6.8 `poll_gmail_replies` (reply sync)

```python
def poll_gmail_replies(db: Session) -> int:
    connections = db.scalars(select(GmailConnection)).all()
    found = 0
    for connection in connections:
        if connection.gmail_address == "pending":
            continue
        tracked_ids = db.scalars(
            select(TrackedGmailThread.id).where(
                TrackedGmailThread.user_id == connection.user_id
            )
        ).all()
        for tracked_id in tracked_ids:
            tracked = db.scalar(
                select(TrackedGmailThread)
                .where(
                    TrackedGmailThread.id == tracked_id,
                    TrackedGmailThread.user_id == connection.user_id,
                )
                .with_for_update(skip_locked=True)
            )
            if tracked is None:
                continue
            try:
                thread = _thread(db, connection, tracked.thread_id)
                if not _sent_by_user(thread, connection.gmail_address):
                    logger.warning("Tracked Gmail thread no longer contains a sent message.")
                    continue
                application = db.get(Application, tracked.application_id)
                job = db.get(Job, application.job_id) if application else None
                company = db.get(Company, job.company_id) if job and job.company_id else None
                if application is None or job is None:
                    continue
                current_max = tracked.last_seen_internal_date
                messages = sorted(thread["messages"], key=_internal_date)
                for message in messages:
                    internal_date = _internal_date(message)
                    if internal_date <= tracked.last_seen_internal_date:
                        continue
                    current_max = max(current_max, internal_date)
                    sender = _sender(message)
                    message_id = message.get("id")
                    if (
                        sender == connection.gmail_address
                        or not isinstance(message_id, str)
                        or db.scalar(
                            select(Email.id).where(
                                Email.user_id == connection.user_id,
                                Email.gmail_message_id == message_id,
                            )
                        )
                        is not None
                    ):
                        continue
                    headers = _headers(message)
                    received_at = datetime.fromtimestamp(internal_date / 1000, tz=timezone.utc)
                    db.add(
                        Email(
                            gmail_message_id=message_id,
                            gmail_thread_id=tracked.thread_id,
                            user_id=connection.user_id,
                            application_id=application.id,
                            from_address=sender,
                            subject=headers.get("subject"),
                            received_at=received_at,
                            classification="application_reply",
                            snippet=None,
                        )
                    )
                    if application.status not in (
                        ApplicationStatus.REPLIED,
                        ApplicationStatus.INTERVIEW,
                        ApplicationStatus.REJECTED,
                        ApplicationStatus.OFFER,
                    ):
                        application.status = ApplicationStatus.REPLIED
                    enqueue_reply(db, connection.user_id, job, company.name if company else None)
                    db.flush()
                    found += 1
                tracked.last_seen_internal_date = current_max
                db.commit()
            except GmailError as error:
                db.rollback()
                logger.warning(
                    "Gmail polling failed for tracked thread %s (%s)",
                    tracked.id, str(error),
                )
            except Exception:
                db.rollback()
                logger.exception("Unexpected Gmail polling failure for tracked thread %s", tracked.id)
    return found
```

Exact semantics:

- Iterates all `gmail_connections`; skips placeholders (`gmail_address == "pending"`).
- For each user, loads all tracked-thread ids, then locks each row in its own transaction
  with `FOR UPDATE SKIP LOCKED`; a concurrently locked row is skipped (`None`).
- A thread that no longer contains a sent message logs a warning and is skipped (no state
  update, no error).
- Missing application or job: skip.
- Only messages with `internal_date > tracked.last_seen_internal_date` (strict) are
  considered. `current_max` starts at the stored last-seen and is updated for every newer
  message, **including skipped self/duplicate messages**.
- Skip a message when: sender is the connected account (casefolded), `id` is not a string,
  or an `Email` row already exists for `(user_id, gmail_message_id)`.
- New reply row fields exactly: `gmail_message_id=id`, `gmail_thread_id=tracked.thread_id`,
  `user_id`, `application_id`, `from_address=sender`, `subject` or NULL,
  `received_at = datetime.fromtimestamp(internal_date / 1000, tz=UTC)`,
  `classification="application_reply"`, `snippet=None`.
- Status becomes `REPLIED` unless it is already one of `REPLIED`, `INTERVIEW`, `REJECTED`,
  `OFFER` (so `NEW`, `SHORTLISTED`, `DRAFTED`, `APPLIED`, `SKIPPED` all become `REPLIED`).
- Enqueues a Telegram notification (only if enabled), flushes to get ids, increments
  `found`.
- After processing, writes `last_seen_internal_date = current_max` and commits **per tracked
  thread**, even when no new mail. On `GmailError` or any exception: rollback that thread and
  continue. `found` counts inserted emails, not threads.
- Duplicate protection relies on `(user_id, gmail_message_id)` uniqueness plus the explicit
  pre-check; a race can still hit the DB constraint and roll back the thread.
- `gmail_message_id` is unique per user, not globally (test inserts the same id for two
  users).

### 6.9 Sync intervals / callers

Worker (`worker/main.py`), APScheduler `BlockingScheduler`:

- `collect_configured_companies`: interval `settings.job_fetch_interval_minutes` (default 30),
  `max_instances=1`, `coalesce=True`; also one immediate `date` run.
- `poll_gmail`: interval `settings.gmail_poll_interval_minutes` (default **10**),
  `max_instances=1`, `coalesce=True`; also one immediate `date` run.
- `send_telegram_notifications`: every 1 minute, max_instances=1, coalesce; immediate run.
- Each public board source: same 30-minute interval, plus immediate run.
- No Gmail polling inside the API process. The API only performs OAuth, listing and tracking
  on request. `run_once.py gmail` also calls `poll_gmail()` once.

---

## 7. DISCOVERY

### 7.1 Search queries (verbatim format)

```python
ATS_SEARCH_HOSTS = (
    "jobs.lever.co",
    "jobs.ashbyhq.com",
    "boards.greenhouse.io",
    "job-boards.greenhouse.io",
)

_MODIFIERS = ("remote", "junior remote")


def build_search_queries(target_roles: list[str] | None) -> list[str]:
    phrases = search_phrases_for(target_roles)
    return [
        f'site:{host} "{phrase}" {modifier}'
        for phrase in phrases
        for modifier in _MODIFIERS
        for host in ATS_SEARCH_HOSTS
    ]


def rotate(items: list[str], cursor: int, count: int) -> list[str]:
    if not items or count <= 0:
        return []
    count = min(count, len(items))
    return [items[(cursor + offset) % len(items)] for offset in range(count)]
```

- Loop nesting is **phrase -> modifier -> host**. Order: for each phrase, `remote` across
  the 4 hosts, then `junior remote` across the 4 hosts.
- Query text has no escaping beyond the quotes; a phrase with a quote would produce invalid
  search syntax (none currently do).
- For `["backend","full-stack"]`: 4 phrases x 2 x 4 = 32 unique queries. For `[]`: 36 x 2 x
  4 = 288.
- Examples: `site:jobs.lever.co "backend engineer" remote`,
  `site:boards.greenhouse.io "full stack developer" junior remote`.
- `rotate`: wraps around by modulo; count is capped at list length; empty list or count <= 0
  returns `[]`. Example: `rotate(queries, len(queries)-1, 2) == [queries[-1], queries[0]]`.

### 7.2 Search providers and quotas

```python
class SerpApiSearchProvider:
    name = "serpapi"
    endpoint = "https://serpapi.com/search.json"

    # GET params:
    {"engine": "google", "q": query, "api_key": self.api_key, "num": 20}
    # headers: {"Accept": "application/json", "User-Agent": settings.user_agent}


class SerperSearchProvider:
    name = "serper"
    endpoint = "https://google.serper.dev/search"

    # POST json: {"q": query, "num": 20}
    # headers: {"X-API-KEY": self.api_key, "User-Agent": settings.user_agent}
```

- Both call the global `rate_limiter.acquire()` before the HTTP request and use
  `timeout=settings.api_timeout_seconds` (20 s default).
- SerpApi transport error -> `DiscoveryError("SerpApi request failed")`; Serper ->
  `DiscoveryError("Serper request failed")`.
- HTTP mapping (`_raise_for_status`):
  - 429 -> `QuotaExhaustedError("<provider> rate limit or quota reached (HTTP 429)")`.
  - 401/402/403 -> `QuotaExhaustedError("<provider> rejected the request (HTTP <code>);
    check the API key and remaining credit")`.
  - other non-2xx -> `DiscoveryError("<provider> request failed: HTTP <code>")`.
- Invalid JSON -> `DiscoveryError("<provider> returned invalid JSON")`.
- SerpApi body with truthy `error` -> `DiscoveryError("SerpApi returned an error")`.
- Result extraction: SerpApi `payload["organic_results"]` (or `[]`), keep dict items with
  truthy `link`, return `item["link"]`; Serper `payload["organic"]` (or `[]`), same rule.
  Non-dict SerpApi payload -> `[]`; Serper assumes a dict (caller's `_json` returns whatever
  JSON was, then `.get` is called).
- Provider order: serpapi first, then serper. Configuration requires a non-empty key:
  - SerpApi: `Budget(monthly=settings.serpapi_monthly_cap)`, default **250**, no daily/total
    caps.
  - Serper: `Budget(daily=settings.serper_daily_cap, total=settings.serper_total_cap)`,
    defaults **20/day** and **2000 total**, no monthly cap.
- CommonCrawl uses a `Budget()` with all fields `None` (unlimited).
- `num=20` results requested per query.

### 7.3 `Budget`, usage accounting and reservation (`usage.py`)

```python
@dataclass(frozen=True)
class UsageTotals:
    day: int
    month: int
    total: int


@dataclass(frozen=True)
class Budget:
    daily: int | None = None
    monthly: int | None = None
    total: int | None = None
```

- `get_usage(db, provider, today)`: loads all `api_usage` rows for the provider, sums:
  - `day`: rows whose `day == today` (UTC date).
  - `month`: rows with `month_start <= day <= today`, where `month_start = today.replace(day=1)`.
  - `total`: all rows.
- `remaining`: build a list of `cap - used` for each non-None cap; no caps -> `10**9`;
  otherwise `max(0, min(limits))`.
- `record_usage`: PostgreSQL upsert on constraint `uq_api_usage_provider_day`, adding
  `amount` (default 1) to `count`; `flush` only. Counts attempts, including failed calls.
- `reserve_request`:

```python
db.execute(select(func.pg_advisory_xact_lock(func.hashtext(provider))))
if remaining(db, provider, budget) <= 0:
    db.commit()
    return False
record_usage(db, provider)
db.commit()
return True
```

  The advisory lock is transaction-scoped; both the check and increment happen under it, then
  commit. The caller makes the external request after this reservation.
- `total_requests_today` sums all providers for the UTC day, coalescing NULL to 0.

### 7.4 `SearchSource.fetch_urls` - exact budget/rotation behaviour

```python
def fetch_urls(self, db: Session) -> list[str]:
    allowed = min(self.max_queries, remaining(db, self.name, self.budget))
    if allowed <= 0:
        self.errors.append(f"{self.name}: free-tier budget used up for now")
        return []
    cursor = get_usage(db, self.name).total
    urls: list[str] = []
    for query in rotate(self.queries, cursor, allowed):
        if not reserve_request(db, self.name, self.budget):
            self.errors.append(f"{self.name}: free-tier budget used up for now")
            break
        try:
            urls.extend(self.provider.search(query))
        except QuotaExhaustedError as error:
            self.errors.append(str(error))
            break
        except DiscoveryError as error:
            self.errors.append(str(error))
    return urls
```

- `max_queries` = `settings.discovery_max_queries_per_run`, default **4**.
- Start offset is the provider's **all-time total usage** (`get_usage(...).total`), so each
  run continues where the previous left off, wrapping around the query list.
- Reserve one request **before** each external call. If reservation fails mid-loop, append
  the budget message and stop.
- Quota error: append message and stop immediately. Other `DiscoveryError`: append and
  continue to the next query (no break). Results from successful calls are kept.
- Attempts are counted even when the provider rejects the request (e.g. a 429 still
  increments the counter). This is asserted by tests: two calls attempted -> `day == 2`,
  only the first produced a URL.
- `allowed` can be larger than the query list; `rotate` caps.
- `errors` accumulate for the lifetime of the source object (one run normally).

### 7.5 Common Crawl source

```python
COLLINFO_URL = "https://index.commoncrawl.org/collinfo.json"
_PREFIX_ALPHABET = string.ascii_lowercase + string.digits   # "abcdefghijklmnopqrstuvwxyz0123456789"
```

- `parse_collinfo(payload)`: must be a non-empty list; take `payload[0]["cdx-api"]`; must be
  a string starting with `https://`; else `DiscoveryError("Common Crawl collinfo.json had no
  crawls")` / `"Common Crawl collinfo.json had no cdx-api endpoint"`. Returns the newest crawl
  endpoint (first entry).
- `parse_cdx_lines(body)`: one JSON object per line; skip blank lines and invalid JSON; keep
  records that are dicts with a string `url`; return in file order.
- `CommonCrawlSource.name = "commoncrawl"`; hosts default `ATS_SEARCH_HOSTS`.
- `fetch_urls`:

```python
cursor = get_usage(db, self.name).total
character = _PREFIX_ALPHABET[(cursor // max(1, len(self.hosts))) % len(_PREFIX_ALPHABET)]
endpoint = self._latest_endpoint()   # one collinfo request per run
urls = []
for host in self.hosts:
    record_usage(db, self.name)
    db.commit()
    try:
        urls.extend(self._query(endpoint, f"{host}/{character}*"))
    except DiscoveryError as error:
        self.errors.append(str(error))
return urls
```

- With 4 hosts, each run uses one prefix character for all four hosts; the character advances
  every 4 recorded requests (i.e. every run), cycling a-z then 0-9. This is how the
  alphabetical CDX slices rotate.
- Usage is recorded and committed **before** each host request, so failed requests still
  count. Errors for one host do not stop the others.
- Collinfo failure: append error and return `[]` (no host requests).
- `_latest_endpoint`: rate-limited GET with `User-Agent`; any `httpx.HTTPError` or JSON
  `ValueError` -> `DiscoveryError("Could not read Common Crawl collinfo.json")`.
- `_query` params exactly:
  `{"url": url_pattern, "output": "json", "fl": "url", "filter": "=status:200",
    "limit": settings.commoncrawl_max_urls_per_host}`
  with default limit **500** per host. HTTP 404 means "no captures" -> `[]` (not an error).
  Other HTTP errors -> `DiscoveryError("Common Crawl returned HTTP <code> for <pattern>")`.
  Transport error -> `DiscoveryError("Common Crawl request failed for <pattern>")`.
- Rate limiter applies to both collinfo and each CDX request.

### 7.6 Candidate extraction from URLs

```python
SUPPORTED_ATS = {"greenhouse", "lever", "ashby"}
_RESERVED_SLUGS = {
    "embed", "jobs", "api", "v1", "static", "assets", "apply", "favicon.ico",
    "robots.txt", "sitemap.xml", "login", "careers", "about", "privacy", "terms",
}
```

`detect_ats_from_url` (collector helper) exact rules:

- Parse with `urlsplit(value.strip())`; hostname lowercased; path split on `/` with empty
  segments removed. `ValueError` -> `(None, None)`.
- greenhouse: hostname `greenhouse.io` or ending `.greenhouse.io`; slug is the segment after
  the first `"boards"` or `"job-boards"` marker (must have a following segment), else the
  first path segment. Returns `("greenhouse", slug)` even if slug is None.
- lever: hostname `lever.co` or `*.lever.co`, and hostname starts with `jobs.` or `api.`;
  slug = first path segment.
- ashby: hostname `ashbyhq.com` or `*.ashbyhq.com`, and hostname starts with `jobs.` or
  `api.`; slug = first path segment.
- workable: hostname `workable.com` or `*.workable.com`, and hostname starts with `apply.` or
  `www.`; slug = first path segment.
- Otherwise `(None, None)`.

`extract_candidates`:

```python
def extract_candidates(urls) -> dict[tuple[str, str], str]:
    found = {}
    for url in urls:
        detection = detect_ats_from_url(url)
        if detection.ats_type not in SUPPORTED_ATS:
            continue
        slug = detection.ats_slug
        if detection.ats_type == "greenhouse" and slug and slug.casefold() == "embed":
            values = parse_qs(urlsplit(url).query).get("for")
            slug = values[0] if values else None
        if not slug or slug.casefold() in _RESERVED_SLUGS:
            continue
        found.setdefault((detection.ats_type, slug.casefold()), slug)
    return found
```

- Workable URLs are detected but excluded because workable is not in `SUPPORTED_ATS`.
- Greenhouse `/embed/...` uses the `for` query parameter's first value; if absent, skip.
  `/embed/job_app` has no `for` -> skip.
- Reserved slugs are compared casefolded; `"Embed"` also skipped.
- Result key is `(ats_type, lowercase_slug)`, value is the **first spelling** seen (via
  `setdefault`); later URLs with different casing do not overwrite.
- Test vector:

```python
urls = [
    "https://jobs.lever.co/acme-labs/1111",
    "https://jobs.lever.co/acme-labs/2222/apply",
    "https://boards.greenhouse.io/embed/job_board?for=WidgetCo",
    "https://boards.greenhouse.io/embed/job_app",
    "https://job-boards.greenhouse.io/Gadget-Inc/jobs/42",
    "https://jobs.ashbyhq.com/Orbit/abc",
    "https://apply.workable.com/some-co/",
    "https://example.com/jobs",
]
# ->
{
    ("lever", "acme-labs"): "acme-labs",
    ("greenhouse", "widgetco"): "WidgetCo",
    ("greenhouse", "gadget-inc"): "Gadget-Inc",
    ("ashby", "orbit"): "Orbit",
}
```

`display_name` vectors: `"acme-labs"` -> `"Acme Labs"`; `"big_co.io"` -> `"Big Co Io"`.

### 7.7 `validate_board` - exact outcome flow

```python
@dataclass
class BoardCheck:
    outcome: str  # ok | no_match | dead | transient | unsupported
    detail: str


def validate_board(ats_type: str, slug: str) -> BoardCheck:
    company = Company(name=slug, ats_type=ats_type, ats_slug=slug)
    try:
        collector = get_collector(ats_type)
    except CollectorUnavailableError as error:
        return BoardCheck("unsupported", str(error))
    try:
        payloads = collector.fetch(company)
    except CollectorError as error:
        cause = error.__cause__
        if isinstance(cause, httpx.HTTPStatusError) and cause.response.status_code in (404, 410):
            return BoardCheck("dead", REASON_NOT_FOUND)
        return BoardCheck("transient", str(error))

    titles = []
    for payload in payloads:
        try:
            titles.append(collector.normalize(company, payload).title)
        except CollectorError:
            continue
    matching = [title for title in titles if is_tech_title(title)]
    if not matching:
        return BoardCheck("no_match", REASON_NO_MATCH)
    return BoardCheck("ok", f"{len(matching)} of {len(titles)} jobs are tech roles")
```

Constants:

```python
REASON_NO_MATCH = "no matching tech roles"
REASON_NOT_FOUND = "board not found"
_RETRY_NO_MATCH_AFTER = timedelta(days=30)
_RETRY_OTHER_AFTER = timedelta(days=90)
```

- Unsupported ATS: `CollectorUnavailableError` message is
  `f"No public collector is enabled for ATS type {ats_type!r}"` (Python repr, e.g.
  `'workable'`), returned as detail.
- Fetch error with a direct `__cause__` that is `httpx.HTTPStatusError` and status 404 or
  410 -> `dead`, detail exactly `"board not found"`.
- Any other `CollectorError` -> `transient`, detail = `str(error)`. (A 503 status error is
  transient.)
- Per-payload normalize errors are skipped; remaining titles are counted.
- No tech titles (including zero payloads / all normalize failures) -> `no_match`, detail
  `"no matching tech roles"`.
- Otherwise `ok`, detail `f"{matching_count} of {total_normalized} jobs are tech roles"`
  (denominator excludes normalize failures).
- Vectors: `["Senior Backend Engineer","Designer"]` -> ok; `["Full-Stack Developer"]` -> ok;
  `["Account Executive","Marketing Manager"]` -> no_match; `[]` -> no_match; 404 -> dead;
  timeout -> transient; 503 -> transient; `workable` -> unsupported.

### 7.8 `DiscoveryReport` and `run_discovery` exact flow

```python
@dataclass
class DiscoveryReport:
    urls_seen: int = 0
    candidates: int = 0
    already_known: int = 0
    validated: int = 0
    added: int = 0
    rejected: int = 0
    deferred: int = 0
    sources: dict[str, int] = field(default_factory=dict)
    added_companies: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
```

`run_discovery(db, sources=None, *, max_validations=None, validator=validate_board,
now=None)`:

1. `now = now or datetime.now(timezone.utc)`.
   `limit = settings.discovery_max_validations_per_run if max_validations is None else
   max_validations` (default **15**).
   `sources = default_sources(db) if sources is None else sources`; empty `sources` list is
   respected (does not fall back).
2. For each source in order:
   - `source.fetch_urls(db)`; if it raises `DiscoveryError`, append `str(error)` to
     `report.errors` and **continue** (source.errors not added in this branch).
   - Otherwise extend `report.errors` with `source.errors`.
   - `report.sources[source.name] = len(urls)`; `report.urls_seen += len(urls)`; remember
     `(source.name, urls)`.
3. Build `ordered`: iterate sources in order, then `extract_candidates(urls).items()` in URL
   insertion order. Keep a key `(ats_type, lowercase_slug)` only once across all sources;
   the first source/URL wins. Each entry is `(source_name, ats_type, key, slug)`.
   `report.candidates = len(ordered)`.
4. Load all companies and all discovery candidates into memory:
   - `known_companies = {(ats_type, ats_slug.casefold()) ...}`
   - `rows = {(ats_type, ats_slug.casefold()): row ...}`
5. For each ordered candidate:
   - If `(ats_type, key)` in `known_companies`: `already_known += 1`, continue (no
     validation).
   - If a candidate row exists and `_is_retryable(row, now)` is false:
     `already_known += 1`, continue.
   - If `report.validated >= limit`: `deferred += 1`, continue.
   - `validated += 1`; call `validator(ats_type, slug)`.
   - `transient` -> `deferred += 1`; append `f"{ats_type}/{slug}: {check.detail}"` to errors;
     **do not create/update a candidate row**; continue. (Thus the same flaky board is
     retried on the next run, as tests assert.)
   - If outcome `ok`, attempt `_create_company`; otherwise `company=None`.
   - `status = "added" if company is not None else "rejected"`.
   - `reason = check.detail` if (company is not None or outcome != "ok"), else
     `"name already in use"` (ok board but both names conflicted).
   - If no row: create `DiscoveryCandidate(ats_type, ats_slug=slug, source=source_name)`,
     add, and put it in `rows`.
   - Set `row.status`, `row.reason`, `row.source`, `row.company_id` (company id or None),
     `row.found_at = now`. **`found_at` is reset on every retry/validation**, so retry
     windows restart from the latest attempt.
   - Company created -> `added += 1`, append `company.name`, add key to known companies.
     Else -> `rejected += 1`.
   - `db.commit()` after each candidate (per-candidate transaction).
6. Add `Event(entity_type="discovery", entity_id=None, action="run_completed",
   details=asdict(report))`; commit.
7. Log a one-line summary and return the report.

`_is_retryable`:

```python
def _is_retryable(row: DiscoveryCandidate, now: datetime) -> bool:
    if row.status == "added":
        return False
    age = now - row.found_at
    if row.reason == REASON_NO_MATCH:
        return age > _RETRY_NO_MATCH_AFTER
    return age > _RETRY_OTHER_AFTER
```

- `"added"` is never retried.
- Rejected with reason exactly `"no matching tech roles"`: retry only when
  `age > 30 days` (strict).
- Any other rejected reason (e.g. `"board not found"`, `"name already in use"`): retry when
  `age > 90 days`.
- `found_at` is timezone-aware; comparisons use the passed `now`.
- Test: after 31 days only the `no_match` candidate is rechecked; `added` and `dead` are not
  (dead would need 90+ days). Transient candidates have no row, so they are checked every
  run.

`Event.details` keys are exactly the dataclass fields, in this order:
`urls_seen, candidates, already_known, validated, added, rejected, deferred, sources,
added_companies, errors`. `sources` is a JSON object `{source_name: url_count}` (only
successful sources); lists preserve insertion order.

Validation-limit vector: five unique ashby candidates, `max_validations=2`, validator always
`ok` -> `validated=2, added=2, deferred=3` (the remaining three are deferred, not rejected,
and no rows are written for them).

### 7.9 Unmatched board handling (two distinct cases)

1. **Discovery**: only the three supported ATS hosts are candidates. Unsupportable/unknown
   URLs are silently dropped by `extract_candidates`. A supported board whose fetch fails
   404/410 is remembered as `rejected` / `"board not found"` and retried after 90 days. A
   supported board with no tech titles is remembered as `rejected` /
   `"no matching tech roles"` and retried after 30 days. Transient failures are never
   remembered and are retried next run.
2. **Public board collection** (`sync_board_jobs`, sources remotiko / trulyremotework /
   dynamitejobs): each job may carry `raw_payload["apply_url"]`. The collector detects the
   ATS from that URL and looks for a `Company` with the same `ats_type` and a casefolded
   `ats_slug`. If **no company matches**, the job is still inserted/updated with
   `company_id = NULL` (no rejection, no auto-creation of a company). If the apply URL is
   missing/not a supported ATS, also `company_id = NULL`. URL collisions across sources raise
   `CollectorError` (see 5.4). This is how jobs from boards whose company is not configured
   remain visible; they simply have no company link.

---

## 8. AI DRAFTING (`ai/client.py`, `ai/providers.py`, `ai/drafting.py`)

### 8.1 Provider catalog and budgets

`configured_ai_providers()` returns providers with credentials, in this exact order:

| order | name | base_url | default model | daily cap | no_training |
|---|---|---|---|---|---|
| 1 | `groq` | `https://api.groq.com/openai/v1` | `openai/gpt-oss-120b` (`groq_model`) | 200 (`groq_daily_cap`) | `True` |
| 2 | `cloudflare` | `https://api.cloudflare.com/client/v4/accounts/{cloudflare_account_id}/ai/v1` | `@cf/meta/llama-3.3-70b-instruct-fp8-fast` | 100 (`cloudflare_daily_cap`) | `True` |
| 3 | `gemini` | `https://generativelanguage.googleapis.com/v1beta/openai` | `gemini-2.5-flash-lite` (`gemini_model`) | 100 (`gemini_daily_cap`) | `False` |

- Groq is included when `groq_api_key` is non-empty.
- Cloudflare is included only when **both** `cloudflare_api_token` and
  `cloudflare_account_id` are non-empty.
- Gemini is included when `gemini_api_key` is non-empty.
- Usage key is `f"ai:{name}"` (`ai:groq`, `ai:cloudflare`, `ai:gemini`).
- `no_training=True` is a hard promise used to gate sensitive prompts (CV text, letters).
- `settings.ai_requests_per_minute` default **10**; each provider gets its own in-process
  `RateLimiter(10, min_interval_seconds=0)` cached by name. Raises at construction if the
  limit is < 1.
- Timeouts: `settings.api_timeout_seconds * 3` (default 60 s) for chat completion calls.

### 8.2 `complete()` - fallback / retry algorithm

```python
def complete(db, messages, *, sensitive=False, max_tokens=900, temperature=0.4,
             providers=None) -> AIResult:
    candidates = configured_ai_providers() if providers is None else providers
    if sensitive:
        candidates = [provider for provider in candidates if provider.no_training]
    if not candidates:
        raise AIUnavailableError(
            "no AI provider is configured for this request"
            + (" (sensitive requests need a no-training provider)" if sensitive else "")
        )

    reasons = []
    for provider in candidates:
        if remaining(db, provider.usage_key, Budget(daily=provider.daily_cap)) <= 0:
            reasons.append(f"{provider.name}: daily free-tier cap reached")
            continue
        for attempt in range(2):
            _limiter(provider).acquire()
            record_usage(db, provider.usage_key)
            db.commit()
            try:
                text = _call(provider, messages, max_tokens, temperature)
                return AIResult(text=text, provider=provider.name, model=provider.model)
            except _Retry as error:
                reasons.append(f"{provider.name}: {error}")
                if attempt == 0:
                    time.sleep(1.5)
                    continue
            except _Skip as error:
                reasons.append(f"{provider.name}: {error}")
            except httpx.HTTPError as error:
                reasons.append(f"{provider.name}: {type(error).__name__}")
                if attempt == 0:
                    time.sleep(1.5)
                    continue
            break
    raise AIUnavailableError("; ".join(reasons))
```

Provider selection / retries:

- Sensitive filtering happens before the budget check; if none remain, the sensitive variant
  of the "no provider" message is raised.
- Budget: `Budget(daily=provider.daily_cap)` only; `remaining <= 0` skips the provider with
  reason `"<name>: daily free-tier cap reached"`. Zero used today with cap 100 -> 100.
- Each provider gets **2 attempts** maximum. Every attempt (including retries) acquires the
  rate limiter, records usage (`count += 1`), and commits before the HTTP call. Failed
  attempts still consume quota.
- `_Retry` and generic `httpx.HTTPError` sleep **1.5 s** after the first failure, then retry
  the same provider once. On the second failure, record the reason and move to the next
  provider.
- `_Skip` never retries the provider; immediately move on.
- On any success, return immediately; later providers are not tried.
- If all fail, `AIUnavailableError` with all reasons joined by `"; "` in the order recorded.
- `record_usage` is synchronous and commits; no transaction spans the external call.

`_call` exact request and error mapping:

```python
response = httpx.post(
    f"{provider.base_url}/chat/completions",
    json={
        "model": provider.model,
        "messages": messages,
        "max_tokens": max_tokens,
        "temperature": temperature,
    },
    headers={"Authorization": f"Bearer {provider.api_key}"},
    timeout=settings.api_timeout_seconds * 3,
)
if response.status_code == 429:
    raise _Skip("rate limited (HTTP 429)")
if response.status_code in (401, 403):
    raise _Skip(f"credentials rejected (HTTP {response.status_code})")
if response.status_code >= 500:
    raise _Retry(f"server error (HTTP {response.status_code})")
response.raise_for_status()
try:
    content = response.json()["choices"][0]["message"]["content"]
except (ValueError, KeyError, IndexError, TypeError) as error:
    raise _Skip("unexpected response shape") from error
if not isinstance(content, str) or not content.strip():
    raise _Skip("empty response")
return content.strip()
```

- 429 -> skip reason `"rate limited (HTTP 429)"`.
- 401/403 -> skip reason `"credentials rejected (HTTP 401|403)"`.
- 5xx -> retry reason `"server error (HTTP <code>)"`.
- Other 4xx (except 401/403/429) raise `httpx.HTTPStatusError` (an `HTTPError`), which
  `complete` treats as retryable once and records `"HTTPStatusError"` as the reason.
- Response content is stripped; empty/whitespace -> `"empty response"`.
- Non-string content -> `"unexpected response shape"`.

### 8.3 JSON parsing and `complete_json()`

```python
_JSON_BLOCK = re.compile(r"\{.*\}", re.DOTALL)


def parse_json_object(text: str) -> Any:
    cleaned = text.strip()
    cleaned = re.sub(r"^```(?:json)?\s*|\s*```$", "", cleaned, flags=re.IGNORECASE)
    try:
        return json.loads(cleaned)
    except ValueError:
        match = _JSON_BLOCK.search(cleaned)
        if match is None:
            raise
        return json.loads(match.group(0))
```

- First strip whitespace.
- Remove a leading ```json / ``` fence and a trailing ``` fence. The regex has two
  alternatives and only `IGNORECASE`; it strips one occurrence at each end. `\s*` after the
  opening fence consumes the newline; `\s*` before the closing fence consumes trailing
  whitespace.
- Try strict `json.loads` on the cleaned text.
- On `ValueError`, search for the **greedy** first `{` through the last `}` (`.*` with
  DOTALL) and parse that substring. If no braces, re-raise the original `ValueError`.
- This accepts prose around an object; it does not repair quotes/commas.

`complete_json(db, messages, schema, *, sensitive=False, max_tokens=700, providers=None)`:

- Two attempts, each calls `complete(..., temperature=0.1, max_tokens=700)` (temperature is
  hardcoded 0.1; caller cannot change it).
- On success, `schema.model_validate(parse_json_object(result.text))` and return the model.
- On `ValueError`/pydantic `ValidationError`: `last_error = str(error)[:200]`; append to the
  conversation:
  - `{"role": "assistant", "content": result.text}`
  - `{"role": "user", "content": "That was not valid JSON for the requested shape. Reply again with only the JSON object."}`
- After two bad answers raise
  `AIUnavailableError(f"model did not return valid JSON: {last_error}")`.
- A provider-level `AIUnavailableError` is not caught here (propagates).

### 8.4 `strip_html` (draft input cleaning)

```python
_TAG_RE = re.compile(r"<[^>]+>")
_SPACE_RE = re.compile(r"[ \t\r\f\v]+")
_BLANK_LINES_RE = re.compile(r"\n{3,}")
MAX_DESCRIPTION_CHARS = 3500


def strip_html(value: str | None) -> str:
    if not value:
        return ""
    text = html.unescape(value)
    text = re.sub(r"(?i)<br\s*/?>|</p>|</li>|</h[1-6]>", "\n", text)
    text = _TAG_RE.sub(" ", text)
    text = _SPACE_RE.sub(" ", text)
    text = re.sub(r" ?\n ?", "\n", text)
    return _BLANK_LINES_RE.sub("\n\n", text).strip()
```

Order: HTML entity unescape -> block/line-break tags to newline (local `(?i)` flag) -> all
remaining tags to a single space -> collapse spaces/tabs/CR/FF/VT -> remove single spaces
adjacent to newlines -> collapse 3+ newlines to 2 -> strip. `None`/empty -> `""`.
No truncation here; callers truncate.

### 8.5 `DraftProfile`, facts and warnings

```python
@dataclass
class DraftProfile:
    full_name: str | None = None
    headline: str | None = None
    summary: str | None = None
    skills: list[str] = field(default_factory=list)
    target_roles: list[str] = field(default_factory=list)
    projects: list[dict[str, str]] = field(default_factory=list)
    cv_excerpt: str = ""

    def facts(self) -> dict[str, Any]:
        facts = {
            "full_name": self.full_name,
            "headline": self.headline,
            "summary": self.summary,
            "skills": self.skills,
            "target_roles": self.target_roles,
            "projects": self.projects,
        }
        if self.cv_excerpt:
            # Emails and phone numbers never leave the server.
            facts["cv_excerpt"] = redact_contact_details(self.cv_excerpt)[:4000]
        return facts
```

- Facts key insertion order is exactly `full_name, headline, summary, skills, target_roles,
  projects`, then `cv_excerpt` only when the excerpt is truthy. `None` values are included
  as JSON `null`.
- `cv_excerpt` is redacted first, then truncated to 4000 chars. `skills`/`target_roles`
  preserve order; projects are `{name, description, url}` dicts.
- `profile_warnings(profile)` appends, in order, exactly:
  1. `"Add your full name in Profile so the letter can be signed."` if no full name.
  2. `"Add a short summary in Profile to make the letter more specific."` if neither summary
     nor headline is truthy.
  3. `"Add one or two projects in Profile so the letter can point to real work."` if the
     projects list is empty.

Draft route profile construction (`routes/drafts.py`):

- No profile row -> `DraftProfile(cv_excerpt=cv_text)`.
- Otherwise `full_name/headline/summary = preferences.get(...) or None`; `skills` and
  `target_roles` are DB lists; projects are mapped only when the item is a dict **and**
  `item.get("name")` is truthy, with each field coerced via `str(item.get(key, ""))`.
- `cv_text` is the user's `CvDocument.extracted_text` or `""`.
- Job description is passed through `strip_html` and truncated for AI, but the template uses
  the full stripped text.

### 8.6 Template draft - exact strings and limits

```python
def _matched_skills(profile, text) -> list[str]:
    lowered = text.casefold()
    return [
        skill
        for skill in profile.skills
        if skill.strip()
        and re.search(rf"(?<!\w){re.escape(skill.casefold())}(?!\w)", lowered)
    ]


def _project_line(project: dict[str, str]) -> str:
    name = project.get("name", "").strip()
    description = project.get("description", "").strip()
    url = project.get("url", "").strip()
    parts = [name]
    if description:
        parts.append(f"- {description}")
    line = " ".join(part for part in parts if part)
    return f"{line} ({url})" if url and line else line
```

- Matched skills preserve `profile.skills` order, are casefolded only inside the regex, and
  require word boundaries on both sides. The searched text is `f"{title}\n{plain}"`
  (casefolded).
- Project line: `name`, then `" - description"` if present; if a URL and a non-empty line,
  append `" (url)"`. Blank name/description/url are stripped first.

`template_draft(title, company, description, profile)`:

1. `plain = strip_html(description)`.
2. `matched = _matched_skills(profile, f"{title}\n{plain}")`.
3. `at_company = f" at {company}"` if company is truthy, else `""`.
4. Greeting paragraph: `f"Dear Hiring Team{at_company},"` if company, else
   `"Dear Hiring Team,"`.
5. Intro: `f"I am writing to apply for the {title} role{at_company}."`; if
   `profile.summary or profile.headline` is truthy, append `" " + that.strip()`.
6. If matched: `"The role mentions " + ", ".join(matched[:6]) +
   ", which are part of the stack I work with."` (max 6 skills, no "and").
7. Projects: `[_project_line(p) for p in profile.projects[:2]]`, drop empty lines; if any:
   `"Work I would point to: " + "; ".join(lines) + "."` (max 2 projects).
8. Always: `"I would welcome the chance to talk about how I can contribute to your team. "
   "Thank you for your time and consideration."`
9. Signature: `"Best regards," + (f"\n{profile.full_name}" if full_name else "")`.
10. Cover letter = all paragraphs joined with `"\n\n"` (greeting, intro, optional matched,
    optional projects, closing, signature).

Answers:

```python
answers = {}
if profile.target_roles or about:
    focus = ", ".join(profile.target_roles) if profile.target_roles else None
    sentence = f"I am drawn to the {title} role{at_company}"
    if focus:
        sentence += f" because it fits my focus on {focus} work"
    answers["why_this_role"] = sentence + "."
experience = []
if matched:
    experience.append("Relevant skills: " + ", ".join(matched) + ".")
if project_lines:
    experience.append("Projects: " + "; ".join(project_lines) + ".")
if experience:
    answers["relevant_experience"] = " ".join(experience)
```

- `about = profile.summary or profile.headline`.
- `why_this_role` is emitted when target roles exist **or** about is truthy; focus is all
  target roles joined with `", "` (not limited).
- `relevant_experience` includes **all** matched skills (not capped at 6) and up to 2 project
  lines, joined by a single space.
- `generated_by = "template"`; `warnings = profile_warnings(profile)`.

Worked vector (`test_ai.py`):

Profile: full_name `Ada Example`, headline `Backend developer focused on Python APIs.`,
skills `["Python","FastAPI","PostgreSQL","Rust"]`, target_roles `["backend","full-stack"]`,
projects `[{"name":"Shop Sys","description":"inventory app with live sync","url":"https://example.com/shop"},
{"name":"QueryLang","description":"SQL-like query engine","url":""}]`.

Job: `Backend Engineer`, company `Acme`, description
`<p>We build APIs with <b>Python</b> and FastAPI on PostgreSQL.</p><ul><li>Docker</li></ul>`.

Actual cover letter:

```
Dear Hiring Team at Acme,

I am writing to apply for the Backend Engineer role at Acme. Backend developer focused on Python APIs.

The role mentions Python, FastAPI, PostgreSQL, which are part of the stack I work with.

Work I would point to: Shop Sys - inventory app with live sync (https://example.com/shop); QueryLang - SQL-like query engine.

I would welcome the chance to talk about how I can contribute to your team. Thank you for your time and consideration.

Best regards,
Ada Example
```

Answers:

```json
{
  "why_this_role": "I am drawn to the Backend Engineer role at Acme because it fits my focus on backend, full-stack work.",
  "relevant_experience": "Relevant skills: Python, FastAPI, PostgreSQL. Projects: Shop Sys - inventory app with live sync (https://example.com/shop); QueryLang - SQL-like query engine."
}
```

`Rust` is absent (not in the job text), `Docker` is not a profile skill, warnings are `[]`.

Empty-profile vector: `template_draft("Backend Engineer", None, None, DraftProfile())` ->
letter starts `"Dear Hiring Team,"`, contains no `"years"`, ends `"Best regards,"`, answers
`{}`, warnings exactly the 3 messages above.

### 8.7 AI draft prompts (verbatim)

System prompt for the cover letter:

```
You write short, honest cover letters for job applicants. Use ONLY the facts in the APPLICANT FACTS JSON. Never invent employers, years of experience, degrees, numbers, or skills that are not listed. If a fact is missing, leave it out. Write 150-230 words in plain text with no markdown, no placeholders in brackets, and no subject line. Start with a greeting and end with a sign-off using the applicant's name when it is provided.
```

User payload (JSON, `ensure_ascii=False`):

```python
json.dumps(
    {
        "APPLICANT FACTS": profile.facts(),
        "JOB": {"title": title, "company": company, "description": plain},
    },
    ensure_ascii=False,
)
```

- `plain = strip_html(description)[:MAX_DESCRIPTION_CHARS]` with
  `MAX_DESCRIPTION_CHARS = 3500`.
- `company` may be `null`.
- Call: `complete(db, [system, user], max_tokens=700, temperature=0.4, sensitive=True)`.
- Only `no_training` providers may serve it; if none, `AIUnavailableError` is caught and
  `ai_draft` returns `None` (template fallback).
- On success, `generated_by = f"{result.provider}:{result.model}"`,
  `cover_letter = result.text` (already stripped by `_call`), `answers = {}` initially.

Fact-check prompt (system):

```
You check cover letters for unsupported claims. Reply with only a JSON object {"unsupported_claims": [strings]} listing any statement in the LETTER that is not supported by the APPLICANT FACTS or the JOB. Use an empty list when everything is supported.
```

Fact-check user payload:

```python
json.dumps(
    {"APPLICANT FACTS": profile.facts(), "JOB": title, "LETTER": result.text},
    ensure_ascii=False,
)
```

Note `"JOB"` is only the job **title** string here, not an object.

Fact-check result: pydantic model `_Verification` with `unsupported_claims: list[str]`
default empty. Warnings start from `profile_warnings(profile)`; for each claim in
`check.unsupported_claims[:5]` append exactly
`f"Check this claim, it is not in your profile: {claim}"` (max 5). If the check raises
`AIUnavailableError`, append exactly
`"The automatic fact check could not run. Read the letter carefully."`.

### 8.8 `generate_draft` fallback and composition

```python
def generate_draft(db, title, company, description, profile, *, use_ai=True) -> Draft:
    base = template_draft(title, company, description, profile)
    if not use_ai:
        return base
    written = ai_draft(db, title, company, description, profile)
    if written is None:
        return base
    # Keep the template's fact-only answers; they never contain invented claims.
    written.answers = base.answers
    return written
```

- Template is always computed first, even when AI succeeds (guarantees answers/warnings).
- `use_ai=False` returns the template immediately and makes no network calls.
- If AI is unavailable (no provider, caps, all errors, sensitive with no suitable provider),
  return the template unchanged.
- If AI succeeds, keep the AI cover letter and generated_by, but **replace answers with the
  template's fact-only answers**. AI warnings (profile warnings + claim warnings) are kept.
- The fact-check call is made even if the AI letter is empty? `_call` refuses empty text, so
  a successful result is non-empty.
- Draft persistence stores `answers` JSONB as
  `{"items": <answers>, "generated_by": <string>, "warnings": <list>}`; the cover letter is
  a separate text column. `PUT` saves user text with `generated_by="edited"` and preserves
  previous warnings only. `POST` sets application status `DRAFTED` only from `NEW` or
  `SHORTLISTED`; later statuses are not downgraded.

---

## 9. MATH / HELPER SEMANTICS

There are **no percentile, median, quantile, z-score, or normalization helpers** anywhere in
the services. Ranking is a raw additive integer score sorted descending. There is also no
`round()` call in the scoring path. The following are the only arithmetic/None conventions to
replicate.

### 9.1 Clamps and caps

| expression | meaning |
|---|---|
| `max(0, min(100, score))` | final score clamp, inclusive 0..100 |
| `min(30, 10 * overlap_count)` | tech overlap cap (3+ skills saturate) |
| `min(10, 2 * mention_count)` | silent description bonus cap (5+ skills saturate) |
| `max(0, min(limits))` in `remaining` | budget cannot go negative; smallest headroom wins |
| `10**9` | returned when a `Budget` has no caps at all |
| `min(max(limit,1),50)` | Gmail `maxResults`; at least 1, at most 50 |
| `min(self.max_queries, remaining(...))` | discovery queries per run |
| `min(batch_size, limit - done)` | backfill batch |
| `max(60, int(expires_in))` | token lifetime floor, 60 s |
| `min(2 ** min(attempt_count, 6), 60)` | Telegram retry delay in minutes: 2,4,8,16,32,64->60, then 60 |
| `matched[:6]`, `projects[:2]`, `claims[:5]`, `cv_excerpt[:4000]`, `description[:3500]` | output caps |

### 9.2 `None` semantics

- `Budget.daily/monthly/total is None` means **unlimited for that period**, not zero. All
  three None -> unlimited (`10**9` remaining).
- `settings.*_cap` are always ints; provider budgets are built from them.
- `_field(job, name, default)`: missing key/attribute -> default; present `None` -> `None`.
  Then `or ""`, `or []`, `or 0` decide empty behaviour.
- `description is None` is the "unknown text" sentinel. Empty string is known-empty and
  triggers recomputation.
- Stored signals `None` / missing / wrong version -> recompute (if text known) or unknown.
- `remote` defaults false; `skills` defaults empty; `location` prefers non-empty
  `location` then non-empty `location_text`, else `""`.
- Profile fields: `country=None`, empty sets mean "no restriction configured" (the
  corresponding rule is skipped entirely). An empty `preferred_roles` means "all tech
  families", not "none".
- `remaining` returns `None` only at the API-response layer for uncapped providers
  (`_provider_budget` maps unlimited to `remaining_now=None`); the service itself returns an
  int.
- `Activity`/usage rows with no data sum to 0; SQL `coalesce` used for counts.

### 9.3 Division-by-zero / empty-collection guards

- `rotate`: returns `[]` if `items` empty or `count <= 0`; modulo only after both guards;
  `count = min(count, len(items))`.
- CommonCrawl prefix: `cursor // max(1, len(self.hosts))`, so an empty host tuple cannot
  divide by zero (it would also perform no requests).
- `remaining`: no division; min over a possibly empty list is guarded by `if not limits`.
- `max((_internal_date(m) for m in messages), default=0)` handles empty threads.
- `min(batch_size, limit - done)` with `limit <= 0` never enters the loop.
- Page slicing with `offset`/`limit` is Python slice semantics and cannot divide.
- Gmail `internal_date / 1000` is float division for `fromtimestamp`; milliseconds may be 0
  (epoch) or negative, producing a valid datetime.
- `_internal_date` catches `TypeError`/`ValueError` -> 0; it does not catch overflow from
  absurdly large ints (`fromtimestamp` may raise later, which poll's broad `except Exception`
  rolls back the thread).
- Token expiry `int(tokens.get("expires_in", 3600))`: missing -> 3600; JSON `null`/string
  non-numeric raises (not guarded). `max(60, ...)` only applies after a successful int.

### 9.4 Sorting semantics

- Python `sorted(str)` is lexicographic by Unicode code point; uppercase sorts before
  lowercase. `tech overlap` skills are lowercased by the job path, so expected output is
  lowercase order.
- `sorted(set)` for timezone zones; casefolded strings.
- `sorted(rows, key=(-score, -timestamp))` for ranking; stable, with unspecified SQL tie
  order.
- Python `sorted(..., key=len, reverse=True)` is stable for equal lengths (preserves
  `SKILL_LABELS` order).
- `Application` lists order `applied_at DESC NULLS LAST, job.title ASC` (see SPEC_API).

---

## 10. DB INTERACTION PATTERNS (algorithm-relevant)

### 10.1 Batching / chunk sizes

| operation | batch/chunk |
|---|---|
| `backfill_signals` | select/update 200 rows per batch, default total 3000; commit per batch |
| CLI backfill | default total 100,000 |
| dashboard signal load | 500 job ids per `IN (...)` query |
| dashboard score cache | 60,000 entries; clear all when exceeded |
| dashboard list page | 50 default, 500 if `tracked=true`, hard max 500 |
| discovery | all companies + all candidates loaded at once (no pagination) |
| Gmail thread list | 25 default, 50 max (one API call per thread) |
| Telegram outbox | 50 pending notifications per dispatch |
| trackable applications | 200 rows max |

### 10.2 Transactions and commits

- **Backfill**: per-row `UPDATE` statements, one commit per 200-row batch. No explicit
  transaction wrapping the whole run; a crash leaves earlier batches committed.
- **Dashboard list**: read-only (plus `_load_signals` reads); no commit. **Detail**: computes
  and assigns missing signals, then `db.commit()` before returning.
- **Discovery**: per-candidate `db.commit()`; company creation uses `with
  db.begin_nested()` (SAVEPOINT) so an `IntegrityError` on one name can be caught without
  invalidating the outer transaction. Final Event commit. A failed candidate could leave the
  session needing rollback only if an error escapes (not caught per candidate).
- **Collectors** (`sync_company_jobs`, `sync_board_jobs`): all changes staged, one `flush()`,
  caller (`worker`) commits. `enqueue_new_matching_jobs` adds outbox rows before that commit.
- **Gmail**: `start_oauth` commits state; `finish_oauth` commits state-clear then token
  storage; `_access_token` only flushes; each `_gmail_request` caller commits at a natural
  boundary (thread list end, track, poll per tracked thread). Poll rolls back the current
  tracked thread on any error and continues.
- **Usage reservation**: `pg_advisory_xact_lock(hashtext(provider))` + check + upsert +
  commit inside `reserve_request`; the HTTP request happens after the commit. AI `complete`
  records usage and commits before each attempt.
- **Telegram dispatch**: lock each outbox row (`FOR UPDATE SKIP LOCKED`), send, then commit
  per row; failures update attempt_count/next_attempt_at and commit.
- **Draft POST/PUT**: stages application status/document and commits once at the end.

### 10.3 N+1 avoidance / intentional N+1

- Dashboard list: one query for light job columns with `outerjoin` company and the user's
  application; scores cached in memory; no description column, no per-job query. Missing
  signals loaded in chunks of 500.
- Dashboard stats: one grouped query over jobs joined to the user's applications.
- Discovery: loads all companies and all candidates once, then validates; candidate inserts
  are per-candidate commits (write N+1 by design).
- Company sync: one query for all existing jobs of the company; one global URL lookup only
  for unknown URLs; bulk add then flush.
- Board sync: same, plus one in-memory `companies` list to match `apply_url` ATS by
  `(ats_type, casefold(slug))`; no per-job company query.
- Gmail thread list: one Gmail API call per thread (remote N+1, unavoidable with metadata
  format); tracked rows fetched once. Poll: one Gmail call per tracked thread, one row lock
  and one commit per thread.
- Telegram `enqueue_new_matching_jobs`: loads all profiles once, then per matching job does
  `db.get(Company, ...)` (N+1 on companies); only runs when Telegram is enabled.

### 10.4 Locking / concurrency

- `TrackedGmailThread` poll: `SELECT ... FOR UPDATE SKIP LOCKED` per row; concurrent workers
  skip locked rows.
- `NotificationOutbox` dispatch: same `SKIP LOCKED` pattern.
- `reserve_request`: transaction-scoped advisory lock keyed by provider name; serializes
  budget checks.
- Backfill and dashboard signal writes use no locks; duplicate computation is possible,
  result is deterministic.
- Unique constraints are the final dedupe guard for companies, candidates, tracked threads
  and per-user Gmail message ids.

### 10.5 Ordering assumptions

- Backfill explicitly `ORDER BY jobs.id`.
- Discovery candidate ordering is source order then URL order; candidate status rows are
  keyed by `(ats_type, casefold(slug))`.
- Dashboard list has **no SQL ORDER BY**; Python sorts by score/timestamp. Do not assume an
  id order.
- Company list `ORDER BY name`.
- Gmail messages sorted by `internalDate` (stable); thread ids keep Gmail's response order.
- Discovery status candidates `ORDER BY found_at DESC LIMIT 50`.

### 10.6 JSON / SQL details

- `jobs.signals` is JSONB with `none_as_null=True`; SQL NULL and JSON `null` both map to
  Python `None`. Backfill uses `signals->>'v'` (`astext`) with `coalesce(..., '')` and
  compares to `'1'` (text, not number).
- Dashboard cache key uses `md5(cast(jobs.signals as text))`; SQL NULL -> `NULL` key part.
- Upsert usage uses `insert(...).on_conflict_do_update(constraint="uq_api_usage_provider_day",
  set_={"count": ApiUsage.count + amount})`.
- `Event.details` and draft `answers` are JSONB; key order is not semantically significant
  for storage, but reproduce the documented shapes.

### 10.7 Worker schedule (algorithm triggers)

- `collect_configured_companies` every `job_fetch_interval_minutes` (30), plus immediately.
- `poll_gmail` every `gmail_poll_interval_minutes` (10), plus immediately.
- `send_telegram_notifications` every 1 minute, plus immediately.
- Each public board source (remotiko, trulyremotework, dynamitejobs) every 30 minutes, plus
  immediately.
- `run_once.py` order is fixed: `discovery`, `companies`, `boards` (dict order), `signals`,
  `gmail`, then always `send_telegram_notifications()`.
- Discovery runs before company/board collection in `run_once` so newly added boards are
  collected in the same pass.

---

## 11. Quick constants index

| constant | value |
|---|---|
| Python reference `SIGNALS_VERSION` | `1` |
| Rust API `SIGNALS_VERSION` | `2` |
| signals max items (country/tz/auth) | 30 |
| signals clause chars | 400 |
| `MAX_TEXT_CHARS` | 60,000 |
| `MAX_PDF_PAGES` | 12 |
| `MAX_DOCX_XML_BYTES` | 15,000,000 |
| CV max upload (`cv_max_bytes`) | 3,000,000 |
| CV minimum stripped text | 40 chars |
| score role / overlap / remote / mention | 35 / 30 / 15 / 10 |
| overlap step / mention step | 10 per skill / 2 per skill |
| discovery queries per run | 4 |
| discovery validations per run | 15 |
| serpapi monthly cap | 250 |
| serper daily / total caps | 20 / 2000 |
| commoncrawl URLs per host | 500 |
| discovery retry (no tech roles) | 30 days, strict `>` |
| discovery retry (other rejection) | 90 days, strict `>` |
| Gmail OAuth state TTL | 10 minutes |
| Gmail access-token reuse margin | 60 seconds |
| Gmail default token lifetime | 3600 s, floor 60 s |
| Gmail poll interval | 10 minutes |
| job fetch / board collect interval | 30 minutes |
| Telegram delivery interval | 1 minute |
| AI per-minute limit | 10 |
| AI daily caps | groq 200, cloudflare 100, gemini 100 |
| AI request attempts per provider | 2 |
| AI retry sleep | 1.5 s |
| AI default max_tokens / temperature | 900 / 0.4 (draft completion 700 / 0.4, JSON 700 / 0.1) |
| draft description cap | 3500 chars |
| draft CV excerpt cap | 4000 chars |
| dashboard score cache | 60,000 |
| dashboard signal load chunk | 500 |
| dashboard page size | 50 normal, 500 tracked |
| notifications per dispatch | 50 |
| Telegram backoff | `min(2**min(attempts,6),60)` minutes |

