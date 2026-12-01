//! Job scoring — direct port of `app/services/job_scorer.py`
//! (the oracle in `api/tests/reference_scorer.py` must produce identical output).
//!
//! Two-phase design kept exactly as in Python:
//! * [`extract_signals`] — slow, user-independent regex pass over the job text;
//!   the result is stored on `jobs.signals` (JSONB) at collection time.
//! * [`score_job`] — fast, compares stored signals with one user's profile.
//!
//! Exactness notes:
//! * Lookarounds (`(?<![\w+#])`, `(?!\w)`) are not supported by the `regex`
//!   crate, so the term/boundary matchers use `fancy-regex` (same leftmost-first
//!   alternation semantics as Python's `re`).
//! * Python `casefold()` is approximated with `to_lowercase()`; identical for the
//!   ASCII data this service handles.
//! * Scoring only ever adds non-negative integers and clamps to 0..=100, so no
//!   rounding (and no banker's-rounding caveat) applies here.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::services::roles;

pub const SIGNALS_VERSION: u32 = 2;
const MAX_ITEMS: usize = 30;
const MAX_CLAUSE_CHARS: usize = 400;

// ---------------------------------------------------------------------------
// Regexes — copied verbatim from `job_scorer.py`.
// ---------------------------------------------------------------------------

static SENIORITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\b(senior|staff|principal|lead)\b")
        .case_insensitive(true)
        .build()
        .expect("seniority regex")
});
static DESCRIPTION_SENIORITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b(senior|staff|principal|lead)(?:[- ]level|[- ]role|[- ]position)\b|\b(?:seniority(?:\s+level)?|role\s+level|experience\s+level)\s*[:=-]\s*(senior|staff|principal|lead)\b|\b(senior|staff|principal|lead)\s+(?:[a-z-]+\s+){0,2}(?:engineer|developer|designer|architect|scientist|analyst|manager)\b",
    )
    .case_insensitive(true)
    .build()
    .expect("description seniority regex")
});
static EXPERIENCE_YEARS_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b(?:(?:at\s+least|minimum(?:\s+of)?|a\s+minimum\s+of)\s+)?(\d{1,2})(?:\s*(?:\+|plus))?(?:\s*(?:-|–|—|to)\s*\d{1,2})?\s*(?:years?|yrs?)\b[^.;\n]{0,60}\bexperience\b",
    )
    .case_insensitive(true)
    .build()
    .expect("experience years regex")
});
static OPTIONAL_EXPERIENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"\b(?:preferred|preferably|nice\s+to\s+have|bonus|advantage)\b")
        .case_insensitive(true)
        .build()
        .expect("optional experience regex")
});
// Compiled with re.I; `(?-i:...)` keeps the short country codes uppercase-only.
static COUNTRY_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b(?:only\s+(?:applicants?|candidates?|employees?|residents?)\s+(?:located|based|residing)?\s*(?:in|from)|(?:applicants?|candidates?|employees?)\s+(?:must\s+be\s+)?(?:located|based|resident|residing)\s+in|(?:must\s+be\s+)?(?:located|based|resident|reside)\s+in)\s+([^.;\n]+)",
    )
    .case_insensitive(true)
    .build()
    .expect("country limit regex")
});
static COUNTRY_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b((?-i:[A-Z]{2,3})|United States|United Kingdom|South Africa|New Zealand|European Union|Europe|Canada|Australia|India|Ireland|Nigeria|Kenya|Singapore|Japan|Brazil|Mexico|France|Germany|Spain|Portugal|Netherlands)\s+only\b",
    )
    .case_insensitive(true)
    .build()
    .expect("country suffix regex")
});
static TIMEZONE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b(?:time[\s-]?zones?|timezone|working hours|business hours|overlap with)\b[^.;\n]{0,50}",
    )
    .case_insensitive(true)
    .build()
    .expect("timezone limit regex")
});
static TIMEZONE_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b(?:UTC|GMT)\s*[+-]\s*\d{1,2}(?::?\d{2})?\b|\b(?:PST|PDT|MST|MDT|CST|CDT|EST|EDT|AKST|AKDT|HST|GMT|UTC|BST|CET|CEST|EET|EEST|IST|JST|WAT|CAT|EAT|SAST|AEST|AEDT|NZST|NZDT)\b",
    )
    .case_insensitive(true)
    .build()
    .expect("timezone regex")
});
static AUTH_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"\b(?:must\s+be\s+)?(?:legally\s+)?authorized\s+to\s+work\s+in\s+([^.;\n]+)|\bwork\s+authorization\s+(?:for|in)\s+([^.;\n]+)|\bright\s+to\s+work\s+in\s+([^.;\n]+)|\b(United States|United Kingdom|South Africa|New Zealand|Canada|Australia|India|Ireland|Nigeria|Kenya|Singapore|Japan|Brazil|Mexico|France|Germany|Spain|Portugal|Netherlands|USA|US|UK)\s+(?:work\s+authorization|work\s+eligibility)\s+(?:is\s+)?(?:required|needed|mandatory)\b",
    )
    .case_insensitive(true)
    .build()
    .expect("auth limit regex")
});
static SEPARATORS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s-]+").expect("separators regex"));
static WHITESPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("whitespace regex"));

/// `_TERMS_RE` — every skill label, longest first, word-char/+ /# boundaries,
/// compiled with re.IGNORECASE like Python.
static TERMS_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    let body = crate::services::skills::term_alternation();
    FancyRegex::new(&format!(r"(?i)(?<![\w+#])({body})(?![\w+#])")).expect("terms regex")
});

// ---------------------------------------------------------------------------
// Signals — the JSONB payload stored on `jobs.signals`.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimezoneClause {
    /// Clause excerpt (max 400 chars).
    #[serde(default)]
    pub c: String,
    /// Mentioned zones, lowercased and sorted.
    #[serde(default)]
    pub z: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signals {
    pub v: u32,
    #[serde(default)]
    pub country: Vec<String>,
    #[serde(default)]
    pub tz: Vec<TimezoneClause>,
    #[serde(default)]
    pub auth: Vec<String>,
    #[serde(default)]
    pub terms: Vec<String>,
    #[serde(default)]
    pub seniority: Vec<String>,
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
    pub fn is_current(&self) -> bool {
        self.v == SIGNALS_VERSION
    }
}

/// `signals_are_current` for JSON straight out of the database:
/// `isinstance(signals, Mapping) and signals.get("v") == SIGNALS_VERSION`.
pub fn signals_are_current(value: &Value) -> bool {
    value.as_object().map_or(false, |object| {
        object.get("v").and_then(Value::as_u64) == Some(SIGNALS_VERSION as u64)
    })
}

// ---------------------------------------------------------------------------
// Profile — mirrors the Python dataclass (scoring-relevant fields only).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    /// Role family keys; empty means every tech role.
    pub preferred_roles: Vec<String>,
    pub custom_title_keywords: Vec<String>,
    pub tech_stack: BTreeSet<String>,
    pub years_experience: Option<i32>,
    pub remote_only: bool,
    pub allowed_seniority: BTreeSet<String>,
    pub country: Option<String>,
    pub timezones: BTreeSet<String>,
    pub work_authorizations: BTreeSet<String>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            preferred_roles: vec!["backend".into(), "full-stack".into()],
            custom_title_keywords: Vec::new(),
            tech_stack: ["python", "fastapi", "postgresql", "typescript", "react"]
                .into_iter()
                .map(String::from)
                .collect(),
            years_experience: None,
            remote_only: true,
            allowed_seniority: BTreeSet::new(),
            country: None,
            timezones: BTreeSet::new(),
            work_authorizations: BTreeSet::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Job input — works for dashboard rows (dicts in Python) and parser objects,
// including the "no description loaded" listing case.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct JobInput<'a> {
    pub title: Option<&'a str>,
    pub description: Option<&'a str>,
    /// `location` takes precedence over `location_text` when truthy.
    pub location: Option<&'a str>,
    pub location_text: Option<&'a str>,
    pub seniority: Option<&'a str>,
    pub remote: bool,
    pub skills: &'a [String],
    pub signals: Option<&'a Signals>,
}

impl<'a> JobInput<'a> {
    fn location_value(&self) -> &'a str {
        match self.location {
            Some(value) if !value.is_empty() => value,
            _ => match self.location_text {
                Some(value) if !value.is_empty() => value,
                _ => "",
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `_norm_term`: whitespace/hyphens collapsed to one space, trimmed, lowercased.
fn norm_term(value: &str) -> String {
    SEPARATORS_RE
        .replace_all(&value.trim().to_lowercase(), " ")
        .into_owned()
}

/// `_normalized_values`: strip + lowercase + collapse whitespace; empties dropped.
fn normalized_values<'a, I>(values: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    values
        .into_iter()
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            WHITESPACE_RE
                .replace_all(&value.trim().to_lowercase(), " ")
                .into_owned()
        })
        .collect()
}

/// `(?<!\w){escaped}(?!\w)` search used by `_contains_configured_value`.
fn boundary_match(text: &str, value: &str) -> bool {
    let pattern = format!(r"(?<!\w){}(?!\w)", regex::escape(value));
    match FancyRegex::new(&pattern) {
        Ok(regex) => regex.is_match(text).unwrap_or(false),
        Err(_) => false,
    }
}

/// `_contains_configured_value`.
fn contains_configured_value(text: &str, values: &BTreeSet<String>) -> bool {
    let normalized_text = WHITESPACE_RE
        .replace_all(&text.to_lowercase(), " ")
        .into_owned();
    values
        .iter()
        .any(|value| boundary_match(&normalized_text, value))
}

fn truncate_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn experience_clause_is_optional(text: &str, start: usize, end: usize) -> bool {
    let clause_start = text[..start]
        .rfind(|character| matches!(character, '.' | ';' | '!' | '\n'))
        .map_or(0, |index| index + 1);
    let clause_end = text[end..]
        .find(|character| matches!(character, '.' | ';' | '!' | '\n'))
        .map_or(text.len(), |index| end + index);
    OPTIONAL_EXPERIENCE_RE.is_match(&text[clause_start..clause_end])
}

fn minimum_experience_years(text: &str) -> Option<i32> {
    EXPERIENCE_YEARS_RE
        .captures_iter(text)
        .filter_map(|captures| {
            let whole_match = captures.get(0)?;
            if experience_clause_is_optional(text, whole_match.start(), whole_match.end()) {
                return None;
            }
            captures.get(1)?.as_str().parse::<i32>().ok()
        })
        .max()
}

// ---------------------------------------------------------------------------
// Signal extraction (the slow, cached part)
// ---------------------------------------------------------------------------

/// `extract_signals` — user-independent facts found with the slow regexes.
pub fn extract_signals(
    title: Option<&str>,
    location: Option<&str>,
    description: Option<&str>,
) -> Signals {
    let text = format!(
        "{}\n{}\n{}",
        title.unwrap_or(""),
        location.unwrap_or(""),
        description.unwrap_or("")
    );

    let mut country: Vec<String> = COUNTRY_LIMIT_RE
        .captures_iter(&text)
        .filter_map(|captures| captures.get(1).map(|m| m.as_str().to_string()))
        .collect();
    country.extend(
        COUNTRY_SUFFIX_RE
            .captures_iter(&text)
            .filter_map(|captures| captures.get(1).map(|m| m.as_str().to_string())),
    );

    let mut tz: Vec<TimezoneClause> = TIMEZONE_LIMIT_RE
        .find_iter(&text)
        .map(|clause| {
            let clause = clause.as_str();
            let mut zones: Vec<String> = TIMEZONE_RE
                .find_iter(clause)
                .map(|zone| zone.as_str().to_lowercase())
                .collect();
            zones.sort();
            zones.dedup();
            TimezoneClause {
                c: truncate_chars(clause, MAX_CLAUSE_CHARS),
                z: zones,
            }
        })
        .collect();

    let authorization: Vec<String> = AUTH_LIMIT_RE
        .captures_iter(&text)
        .filter_map(|captures| {
            // `next((value for value in match.groups() if value), "")`
            captures
                .iter()
                .skip(1)
                .flatten()
                .next()
                .map(|m| m.as_str().to_string())
                .filter(|region| !region.is_empty())
        })
        .collect();

    let terms: BTreeSet<String> = match description {
        Some(description) => TERMS_RE
            .captures_iter(description)
            .filter_map(|capture| capture.ok())
            .filter_map(|captures| captures.get(1).map(|m| norm_term(m.as_str())))
            .collect(),
        None => BTreeSet::new(),
    };
    let seniority: BTreeSet<String> = DESCRIPTION_SENIORITY_RE
        .captures_iter(&text)
        .filter_map(|captures| {
            captures
                .iter()
                .skip(1)
                .flatten()
                .next()
                .map(|value| value.as_str().to_lowercase())
        })
        .collect();
    let experience_years_required = minimum_experience_years(&text);

    country.truncate(MAX_ITEMS);
    tz.truncate(MAX_ITEMS);

    Signals {
        v: SIGNALS_VERSION,
        country: country
            .into_iter()
            .map(|item| truncate_chars(&item, MAX_CLAUSE_CHARS))
            .collect(),
        tz,
        auth: authorization
            .into_iter()
            .take(MAX_ITEMS)
            .map(|item| truncate_chars(&item, MAX_CLAUSE_CHARS))
            .collect(),
        terms: terms.into_iter().collect(),
        seniority: seniority.into_iter().collect(),
        experience_years_required,
    }
}

// ---------------------------------------------------------------------------
// Scoring
// ---------------------------------------------------------------------------

/// `_eligibility_reasons`.
fn eligibility_reasons(job: &JobInput<'_>, profile: &Profile, signals: &Signals) -> Vec<String> {
    let title = job.title.unwrap_or("");
    let mut reasons: Vec<String> = Vec::new();

    if !roles::matches_roles(
        title,
        &profile.preferred_roles,
        &profile.custom_title_keywords,
    ) {
        reasons.push("excluded: title does not match your selected role types".into());
    }

    let allowed_seniority = normalized_values(profile.allowed_seniority.iter().map(String::as_str));
    let mut title_levels: BTreeSet<String> = SENIORITY_RE
        .captures_iter(title)
        .filter_map(|captures| captures.get(1).map(|m| m.as_str().to_lowercase()))
        .collect();
    let job_seniority = job.seniority.unwrap_or("").trim().to_lowercase();
    if matches!(
        job_seniority.as_str(),
        "senior" | "staff" | "principal" | "lead"
    ) {
        title_levels.insert(job_seniority);
    }
    title_levels.extend(signals.seniority.iter().cloned());
    for tag in job.skills {
        let level = tag.trim().to_lowercase();
        if matches!(level.as_str(), "senior" | "staff" | "principal" | "lead") {
            title_levels.insert(level);
        }
    }
    let disallowed: Vec<String> = title_levels
        .difference(&allowed_seniority)
        .cloned()
        .collect();
    if !disallowed.is_empty() {
        reasons.push(format!(
            "excluded: seniority not allowed ({})",
            disallowed.join(", ")
        ));
    }
    let required_experience = signals
        .experience_years_required
        .into_iter()
        .chain(
            job.skills
                .iter()
                .filter_map(|tag| minimum_experience_years(tag)),
        )
        .max();
    if let (Some(required), Some(available)) = (required_experience, profile.years_experience) {
        if required > available {
            reasons.push(format!(
                "excluded: experience requirement exceeds your experience ({required} years required, {available} years available)"
            ));
        }
    }

    if let Some(country) = profile.country.as_deref().filter(|value| !value.is_empty()) {
        if !signals.country.is_empty()
            && !contains_configured_value(&signals.country.join(" "), &normalized_values([country]))
        {
            reasons.push("excluded: country restriction does not include your country".into());
        }
    }

    if !profile.timezones.is_empty() {
        let configured_zones = normalized_values(profile.timezones.iter().map(String::as_str));
        for item in &signals.tz {
            let mut mentioned_zones: BTreeSet<String> =
                item.z.iter().map(|zone| zone.to_lowercase()).collect();
            for zone in &configured_zones {
                // `re.search(rf"(?<!\w){re.escape(zone)}(?!\w)", clause, re.I)`
                let pattern = format!(r"(?i)(?<!\w){}(?!\w)", regex::escape(zone));
                if let Ok(regex) = FancyRegex::new(&pattern) {
                    if regex.is_match(&item.c).unwrap_or(false) {
                        mentioned_zones.insert(zone.clone());
                    }
                }
            }
            if !mentioned_zones.is_empty() && mentioned_zones.is_disjoint(&configured_zones) {
                reasons.push("excluded: timezone restriction does not match your timezones".into());
                break;
            }
        }
    }

    if !profile.work_authorizations.is_empty() {
        let configured_authorizations =
            normalized_values(profile.work_authorizations.iter().map(String::as_str));
        for required_region in &signals.auth {
            if !contains_configured_value(required_region, &configured_authorizations) {
                reasons
                    .push("excluded: work-authorization requirement is not in your profile".into());
                break;
            }
        }
    }

    reasons
}

/// `score_job` — returns `(score, reasons)` exactly as the Python implementation.
pub fn score_job(job: &JobInput<'_>, profile: &Profile) -> (i32, Vec<String>) {
    // `_signals_for`: stored signals win; otherwise compute from text; if the
    // description was never loaded, only title-level rules apply.
    let computed_signals: Signals;
    let computed_extra: String;
    let (signals, extra_text): (&Signals, &str) = match job.signals {
        Some(stored) if stored.is_current() => (stored, ""),
        Some(stored) if stored.v == 1 && job.description.is_none() => (stored, ""),
        _ => match job.description {
            None => {
                computed_signals = Signals::default();
                (&computed_signals, "")
            }
            Some(description) => {
                computed_signals =
                    extract_signals(job.title, Some(job.location_value()), Some(description));
                computed_extra = description.to_lowercase();
                (&computed_signals, computed_extra.as_str())
            }
        },
    };

    let eligibility = eligibility_reasons(job, profile, signals);
    if !eligibility.is_empty() {
        return (0, eligibility);
    }

    let title = job.title.unwrap_or("").to_lowercase();
    let location = job.location_value().to_lowercase();
    let skills: BTreeSet<String> = job
        .skills
        .iter()
        .map(|skill| skill.to_lowercase())
        .collect();

    let mut score: i32 = 0;
    let mut reasons: Vec<String> = Vec::new();

    if roles::matches_roles(
        &title,
        &profile.preferred_roles,
        &profile.custom_title_keywords,
    ) {
        score += 35;
        reasons.push("role match".into());
    }

    let overlap: Vec<&String> = profile.tech_stack.intersection(&skills).collect();
    if !overlap.is_empty() {
        score += std::cmp::min(30, 10 * overlap.len() as i32);
        reasons.push(format!(
            "tech overlap: {}",
            overlap
                .iter()
                .map(|skill| skill.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    if profile.remote_only && (job.remote || location.contains("remote")) {
        score += 15;
        reasons.push("remote-friendly".into());
    }

    // Small bonus per profile skill mentioned in the description; for the
    // no-signals path the raw (lowercased) text is also searched, exactly like
    // Python (`skill in description` — skills are *not* lowercased here).
    let terms: BTreeSet<&str> = signals.terms.iter().map(String::as_str).collect();
    let mentioned = profile
        .tech_stack
        .iter()
        .filter(|skill| {
            if skill.is_empty() {
                return false;
            }
            let normalized = norm_term(skill);
            terms.contains(normalized.as_str())
                || (!extra_text.is_empty() && extra_text.contains(skill.as_str()))
        })
        .count();
    score += std::cmp::min(10, 2 * mentioned as i32);

    (score.clamp(0, 100), reasons)
}

// ---------------------------------------------------------------------------
// Tests — vectors copied from `api/tests/test_scorer_equivalence.py`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PHRASES: &[&str] = &[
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
    ];

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn skill_vec(items: &[&str]) -> Vec<String> {
        strings(items)
    }

    #[test]
    fn signals_extraction_matches_python() {
        let description = PHRASES.join(" ");
        let signals = extract_signals(Some("Backend Engineer"), Some("Remote"), Some(&description));

        assert_eq!(signals.v, SIGNALS_VERSION);
        assert!(signals
            .country
            .contains(&"the United States will be considered".to_string()));
        assert!(signals.country.contains(&"Germany".to_string()));
        assert!(signals.country.contains(&"Europe".to_string()));
        assert!(signals.country.contains(&"Kenya".to_string()));

        assert_eq!(
            signals.auth,
            vec![
                "the United States".to_string(),
                "UK".to_string(),
                "Canada".to_string()
            ]
        );

        assert!(signals.tz.contains(&TimezoneClause {
            c: "overlap with Pacific time zones (PST)".to_string(),
            z: vec!["pst".to_string()],
        }));
        assert!(signals.tz.contains(&TimezoneClause {
            c: "Timezone: UTC+3 preferred".to_string(),
            z: vec!["utc+3".to_string()],
        }));
        assert!(signals.tz.contains(&TimezoneClause {
            c: "Working hours: 9-5 CET".to_string(),
            z: vec!["cet".to_string()],
        }));
        assert!(signals.tz.contains(&TimezoneClause {
            c: "working hours and async work".to_string(),
            z: vec![],
        }));

        // Terms come only from the description, deduped and sorted.
        for expected in [
            "python",
            "docker",
            "kubernetes",
            "aws",
            "postgresql",
            "fastapi",
            "rust",
            "kafka",
            "react native",
            "node.js",
        ] {
            assert!(
                signals.terms.contains(&expected.to_string()),
                "missing term {expected:?} in {:?}",
                signals.terms
            );
        }
        let mut sorted = signals.terms.clone();
        sorted.sort();
        assert_eq!(signals.terms, sorted);
    }

    #[test]
    fn signals_stay_small_and_json_safe() {
        let description = format!("<p>{}</p>", PHRASES.join(" ").repeat(5));
        let signals = extract_signals(Some("Backend Engineer"), Some("Remote"), Some(&description));
        let encoded = serde_json::to_string(&signals).expect("serialize");
        assert!(
            encoded.len() < 6000,
            "signals must stay small: {}",
            encoded.len()
        );
        assert!(signals.terms.contains(&"python".to_string()));
        // Round trip through JSON like the database does.
        let decoded: Signals = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, signals);
    }

    #[test]
    fn full_score_vector() {
        let skills = skill_vec(&["python", "postgresql"]);
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("We are a remote-first company. Python, PostgreSQL"),
            location: Some("Remote"),
            skills: &skills,
            ..Default::default()
        };
        let profile = Profile::default();

        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 74);
        assert_eq!(
            reasons,
            vec![
                "role match".to_string(),
                "tech overlap: postgresql, python".to_string(),
                "remote-friendly".to_string(),
            ]
        );
    }

    #[test]
    fn title_role_exclusion() {
        let job = JobInput {
            title: Some("Account Executive"),
            description: Some("Great benefits and a distributed team."),
            location: Some("Remote"),
            ..Default::default()
        };
        let (score, reasons) = score_job(&job, &Profile::default());
        assert_eq!(score, 0);
        assert_eq!(
            reasons,
            vec!["excluded: title does not match your selected role types".to_string()]
        );
    }

    #[test]
    fn seniority_exclusion() {
        let job = JobInput {
            title: Some("Senior Backend Engineer"),
            description: Some("Remote role."),
            location: Some("Remote"),
            ..Default::default()
        };
        let (score, reasons) = score_job(&job, &Profile::default());
        assert_eq!(score, 0);
        assert_eq!(
            reasons,
            vec!["excluded: seniority not allowed (senior)".to_string()]
        );
    }

    #[test]
    fn seniority_allowed_passes() {
        let job = JobInput {
            title: Some("Senior Backend Engineer"),
            seniority: Some("Senior"),
            description: Some("Remote role."),
            location: Some("Remote"),
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.allowed_seniority = ["senior"].into_iter().map(String::from).collect();
        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 50, "{reasons:?}");
        assert_eq!(reasons, vec!["role match", "remote-friendly"]);
    }

    #[test]
    fn description_seniority_and_experience_requirements_affect_eligibility() {
        let description =
            "This is a senior-level role requiring 5+ years of software engineering experience.";
        let signals = extract_signals(Some("Backend Engineer"), Some("Remote"), Some(description));
        assert_eq!(signals.seniority, vec!["senior"]);
        assert_eq!(signals.experience_years_required, Some(5));

        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some(description),
            location: Some("Remote"),
            signals: Some(&signals),
            ..Default::default()
        };
        let mut profile = Profile {
            years_experience: Some(4),
            ..Profile::default()
        };
        profile.allowed_seniority.insert("senior".into());

        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 0);
        assert!(reasons.contains(
            &"excluded: experience requirement exceeds your experience (5 years required, 4 years available)"
                .to_string()
        ));

        profile.years_experience = Some(5);
        assert!(score_job(&job, &profile).0 > 0);

        assert_eq!(
            extract_signals(
                Some("Backend Engineer"),
                Some("Remote"),
                Some("3-5 years of experience required; 8 years preferred.")
            )
            .experience_years_required,
            Some(3)
        );

        let tags = skill_vec(&["5+ years of experience"]);
        let tag_job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Remote role."),
            location: Some("Remote"),
            skills: &tags,
            ..Default::default()
        };
        profile.years_experience = Some(4);
        assert_eq!(score_job(&tag_job, &profile).0, 0);
    }

    #[test]
    fn description_seniority_is_checked_when_not_allowed() {
        let description = "Seniority level: staff. Build backend services.";
        let signals = extract_signals(Some("Backend Engineer"), Some("Remote"), Some(description));
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some(description),
            location: Some("Remote"),
            signals: Some(&signals),
            ..Default::default()
        };

        let (score, reasons) = score_job(&job, &Profile::default());
        assert_eq!(score, 0);
        assert!(reasons.contains(&"excluded: seniority not allowed (staff)".to_string()));
    }

    #[test]
    fn exact_seniority_tags_are_checked() {
        let tags = skill_vec(&["senior"]);
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Remote role."),
            location: Some("Remote"),
            skills: &tags,
            ..Default::default()
        };

        let (score, reasons) = score_job(&job, &Profile::default());
        assert_eq!(score, 0);
        assert!(reasons.contains(&"excluded: seniority not allowed (senior)".to_string()));
    }

    #[test]
    fn country_restriction_exclusion() {
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Candidates must be based in Germany."),
            location: Some("Remote"),
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.country = Some("Kenya".into());
        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 0);
        assert_eq!(
            reasons,
            vec!["excluded: country restriction does not include your country".to_string()]
        );
    }

    #[test]
    fn country_matching_passes() {
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Only applicants located in Kenya will be considered."),
            location: Some("Remote"),
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.country = Some("Kenya".into());
        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 50, "{reasons:?}");
        assert_eq!(reasons, vec!["role match", "remote-friendly"]);
    }

    #[test]
    fn timezone_restriction_exclusion_and_match() {
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Please overlap with Pacific time zones (PST)."),
            location: Some("Remote"),
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.timezones = ["EAT"].into_iter().map(String::from).collect();
        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 0);
        assert_eq!(
            reasons,
            vec!["excluded: timezone restriction does not match your timezones".to_string()]
        );

        // UTC+3 matches a configured UTC+3 zone.
        let job = JobInput {
            description: Some("Timezone: UTC+3 preferred."),
            ..job
        };
        let mut matching_profile = profile.clone();
        matching_profile.timezones = ["EAT", "UTC+3"].into_iter().map(String::from).collect();
        let (score, reasons) = score_job(&job, &matching_profile);
        assert!(score > 0, "{reasons:?}");
        assert_eq!(reasons, vec!["role match", "remote-friendly"]);
    }

    #[test]
    fn work_authorization_exclusion() {
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Must be authorized to work in the United States."),
            location: Some("Remote"),
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.work_authorizations = ["Kenya"].into_iter().map(String::from).collect();
        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 0);
        assert_eq!(
            reasons,
            vec!["excluded: work-authorization requirement is not in your profile".to_string()]
        );
    }

    #[test]
    fn jobs_without_signals_or_text_are_scored_on_title_rules_only() {
        let row = JobInput {
            title: Some("Backend Engineer"),
            description: None,
            location_text: Some("Remote"),
            seniority: None,
            skills: &[],
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.country = Some("Kenya".into());
        profile.work_authorizations = ["Kenya"].into_iter().map(String::from).collect();
        profile.timezones = ["EAT"].into_iter().map(String::from).collect();

        let (score, reasons) = score_job(&row, &profile);
        assert_eq!(score, 50);
        assert!(reasons.contains(&"role match".to_string()));
    }

    #[test]
    fn outdated_signals_are_ignored_and_recomputed_from_the_text() {
        let stored = Signals {
            v: 0,
            country: Vec::new(),
            ..Default::default()
        };
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Only applicants located in Germany."),
            location_text: Some("Remote"),
            signals: Some(&stored),
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.country = Some("Kenya".into());
        assert_eq!(score_job(&job, &profile).0, 0);
    }

    #[test]
    fn current_stored_signals_skip_text_rules() {
        // Description contains a country restriction, but the stored signals say
        // there is none — the stored signals are authoritative (fast path).
        let stored = json!({"v": 2, "country": [], "tz": [], "auth": [], "terms": ["python"]});
        let signals: Signals = serde_json::from_value(stored.clone()).expect("signals");
        assert!(signals_are_current(&stored));

        let skills = skill_vec(&[]);
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Candidates must be based in Germany."),
            location: Some("Remote"),
            signals: Some(&signals),
            skills: &skills,
            ..Default::default()
        };
        let mut profile = Profile::default();
        profile.country = Some("Kenya".into());
        profile.tech_stack = ["python"].into_iter().map(String::from).collect();

        let (score, reasons) = score_job(&job, &profile);
        assert_eq!(score, 52);
        assert_eq!(reasons, vec!["role match", "remote-friendly"]);
    }

    #[test]
    fn signals_are_current_requires_object_and_version() {
        assert!(signals_are_current(&json!({"v": 2})));
        assert!(!signals_are_current(&json!({"v": 1})));
        assert!(!signals_are_current(&json!({"v": 0})));
        assert!(!signals_are_current(&json!({"v": "2"})));
        assert!(!signals_are_current(&json!([1])));
        assert!(!signals_are_current(&Value::Null));
    }

    #[test]
    fn tech_overlap_is_capped_at_thirty() {
        let skills = skill_vec(&["python", "postgresql", "react", "typescript", "fastapi"]);
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some("Remote."),
            location: Some("Remote"),
            skills: &skills,
            ..Default::default()
        };
        let (score, reasons) = score_job(&job, &Profile::default());
        // 35 role + 30 capped overlap + 15 remote + 0 mention = 80
        assert_eq!(score, 80);
        assert_eq!(
            reasons[1],
            "tech overlap: fastapi, postgresql, python, react, typescript"
        );
    }

    #[test]
    fn mention_bonus_is_capped_at_ten() {
        let description = "We use python, fastapi, postgresql, typescript, react and docker.";
        let job = JobInput {
            title: Some("Backend Engineer"),
            description: Some(description),
            location: Some("Remote"),
            ..Default::default()
        };
        let (score, _) = score_job(&job, &Profile::default());
        // 35 + 15 + 10 (6 mentions capped) = 60
        assert_eq!(score, 60);
    }

    #[test]
    fn hyphen_and_space_terms_are_equivalent() {
        let signals = extract_signals(
            None,
            None,
            Some("We use React-Native and machine-learning daily."),
        );
        assert!(signals.terms.contains(&"react native".to_string()));
        assert!(signals.terms.contains(&"machine learning".to_string()));
    }
}
