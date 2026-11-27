//! Fact-only cover-letter templates and optional, verified AI drafts.

use std::collections::BTreeMap;

use fancy_regex::Regex as FancyRegex;
use scraper::Html;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::error::AppError;
use crate::state::AppState;

use super::ai::{self, AIError, Message};

pub const MAX_DESCRIPTION_CHARS: usize = 3500;

static TAG_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"<[^>]+>").expect("constant regex"));
static BREAK_TAG_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)<br\s*/?>|</p>|</li>|</h[1-6]>").expect("constant regex")
});
static SPACE_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"[ \t\r\x0C\x0B]+").expect("constant regex"));
static NEWLINE_SPACE_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r" ?\n ?").expect("constant regex"));
static BLANK_LINES_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\n{3,}").expect("constant regex"));
static HTML_ENTITY_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"&(?:#[xX][0-9A-Fa-f]+;?|#\d+;?|[A-Za-z][A-Za-z0-9]+;?)")
        .expect("HTML entity regex")
});
static EMAIL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+").expect("email regex")
});
static PHONE_RE: std::sync::LazyLock<FancyRegex> = std::sync::LazyLock::new(|| {
    FancyRegex::new(r"(?<!\w)\+?\d[\d\s().-]{7,}\d(?!\w)").expect("phone regex")
});

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DraftProfile {
    pub full_name: Option<String>,
    pub headline: Option<String>,
    pub summary: Option<String>,
    pub skills: Vec<String>,
    pub target_roles: Vec<String>,
    pub projects: Vec<DraftProject>,
    pub cv_excerpt: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DraftProject {
    pub name: String,
    pub description: String,
    pub url: String,
}

impl DraftProfile {
    pub fn facts(&self) -> Value {
        let mut facts = json!({
            "full_name": self.full_name,
            "headline": self.headline,
            "summary": self.summary,
            "skills": self.skills,
            "target_roles": self.target_roles,
            "projects": self.projects,
        });
        if !self.cv_excerpt.is_empty() {
            let redacted = redact_contact_details(&self.cv_excerpt);
            facts["cv_excerpt"] = redacted.chars().take(4000).collect::<String>().into();
        }
        facts
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Draft {
    pub cover_letter: String,
    pub answers: BTreeMap<String, String>,
    pub generated_by: String,
    pub warnings: Vec<String>,
}

pub fn redact_contact_details(text: &str) -> String {
    let without_emails = EMAIL_RE.replace_all(text, "[email]");
    PHONE_RE
        .replace_all(&without_emails, "[phone]")
        .into_owned()
}

/// Turn a (possibly HTML) job description into plain text.
pub fn strip_html(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    let unescaped = HTML_ENTITY_RE.replace_all(value, |entity: &regex::Captures<'_>| {
        Html::parse_fragment(&entity[0])
            .root_element()
            .text()
            .collect::<String>()
    });
    let with_breaks = BREAK_TAG_RE.replace_all(&unescaped, "\n");
    let without_tags = TAG_RE.replace_all(&with_breaks, " ");
    let spaced = SPACE_RE.replace_all(&without_tags, " ");
    let normalized = NEWLINE_SPACE_RE.replace_all(&spaced, "\n");
    BLANK_LINES_RE
        .replace_all(normalized.trim(), "\n\n")
        .into_owned()
}

fn matched_skills(profile: &DraftProfile, text: &str) -> Vec<String> {
    profile
        .skills
        .iter()
        .filter(|skill| !skill.trim().is_empty())
        .filter(|skill| {
            let pattern = format!(r"(?i)(?<!\w){}(?!\w)", regex::escape(skill));
            FancyRegex::new(&pattern)
                .expect("escaped skill regex")
                .is_match(text)
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

fn project_line(project: &DraftProject) -> String {
    let name = project.name.trim();
    let description = project.description.trim();
    let url = project.url.trim();
    let mut line = name.to_string();
    if !description.is_empty() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str("- ");
        line.push_str(description);
    }
    if !url.is_empty() && !line.is_empty() {
        line.push_str(" (");
        line.push_str(url);
        line.push(')');
    }
    line
}

pub fn profile_warnings(profile: &DraftProfile) -> Vec<String> {
    let mut warnings = Vec::new();
    if profile.full_name.as_deref().unwrap_or("").is_empty() {
        warnings.push("Add your full name in Profile so the letter can be signed.".into());
    }
    if profile.summary.as_deref().unwrap_or("").is_empty()
        && profile.headline.as_deref().unwrap_or("").is_empty()
    {
        warnings.push("Add a short summary in Profile to make the letter more specific.".into());
    }
    if profile.projects.is_empty() {
        warnings.push(
            "Add one or two projects in Profile so the letter can point to real work.".into(),
        );
    }
    warnings
}

pub fn template_draft(
    title: &str,
    company: Option<&str>,
    description: Option<&str>,
    profile: &DraftProfile,
) -> Draft {
    let plain = strip_html(description);
    let matched = matched_skills(profile, &format!("{title}\n{plain}"));
    let at_company = company
        .filter(|company| !company.is_empty())
        .map(|company| format!(" at {company}"))
        .unwrap_or_default();

    let mut paragraphs = vec![if at_company.is_empty() {
        "Dear Hiring Team,".to_string()
    } else {
        format!("Dear Hiring Team{at_company},")
    }];
    let about = profile
        .summary
        .as_deref()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            profile
                .headline
                .as_deref()
                .filter(|value| !value.is_empty())
        });
    let mut intro = format!("I am writing to apply for the {title} role{at_company}.");
    if let Some(about) = about {
        intro.push(' ');
        intro.push_str(about.trim());
    }
    paragraphs.push(intro);

    if !matched.is_empty() {
        paragraphs.push(format!(
            "The role mentions {}, which are part of the stack I work with.",
            matched
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let project_lines: Vec<_> = profile
        .projects
        .iter()
        .take(2)
        .map(project_line)
        .filter(|line| !line.is_empty())
        .collect();
    if !project_lines.is_empty() {
        paragraphs.push(format!(
            "Work I would point to: {}.",
            project_lines.join("; ")
        ));
    }
    paragraphs.push(
        "I would welcome the chance to talk about how I can contribute to your team. Thank you for your time and consideration.".into(),
    );
    paragraphs.push(format!(
        "Best regards,{}",
        profile
            .full_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(|name| format!("\n{name}"))
            .unwrap_or_default()
    ));

    let mut answers = BTreeMap::new();
    if !profile.target_roles.is_empty() || about.is_some() {
        let focus = (!profile.target_roles.is_empty()).then(|| profile.target_roles.join(", "));
        let mut sentence = format!("I am drawn to the {title} role{at_company}");
        if let Some(focus) = focus {
            sentence.push_str(&format!(" because it fits my focus on {focus} work"));
        }
        sentence.push('.');
        answers.insert("why_this_role".into(), sentence);
    }
    let mut experience = Vec::new();
    if !matched.is_empty() {
        experience.push(format!("Relevant skills: {}.", matched.join(", ")));
    }
    if !project_lines.is_empty() {
        experience.push(format!("Projects: {}.", project_lines.join("; ")));
    }
    if !experience.is_empty() {
        answers.insert("relevant_experience".into(), experience.join(" "));
    }

    Draft {
        cover_letter: paragraphs.join("\n\n"),
        answers,
        generated_by: "template".into(),
        warnings: profile_warnings(profile),
    }
}

#[derive(Debug, Default, Deserialize)]
struct Verification {
    #[serde(default)]
    unsupported_claims: Vec<String>,
}

const SYSTEM_PROMPT: &str = "You write short, honest cover letters for job applicants. Use ONLY the facts in the APPLICANT FACTS JSON. Never invent employers, years of experience, degrees, numbers, or skills that are not listed. If a fact is missing, leave it out. Write 150-230 words in plain text with no markdown, no placeholders in brackets, and no subject line. Start with a greeting and end with a sign-off using the applicant's name when it is provided.";

async fn ai_draft(
    state: &AppState,
    pool: &PgPool,
    title: &str,
    company: Option<&str>,
    description: Option<&str>,
    profile: &DraftProfile,
) -> Result<Option<Draft>, AIError> {
    let plain = strip_html(description)
        .chars()
        .take(MAX_DESCRIPTION_CHARS)
        .collect::<String>();
    let payload = json!({
        "APPLICANT FACTS": profile.facts(),
        "JOB": {"title": title, "company": company, "description": plain}
    });
    let messages = [
        Message {
            role: "system".into(),
            content: SYSTEM_PROMPT.into(),
        },
        Message {
            role: "user".into(),
            content: serde_json::to_string(&payload).expect("JSON value serialization"),
        },
    ];
    let result = match ai::complete(state, pool, &messages, true, 700, 0.4).await {
        Ok(result) => result,
        Err(AIError::Unavailable(error)) => {
            tracing::info!(%error, "AI drafting unavailable, using the template");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };

    let mut warnings = profile_warnings(profile);
    let verification_messages = [
        Message {
            role: "system".into(),
            content: "You check cover letters for unsupported claims. Reply with only a JSON object {\"unsupported_claims\": [strings]} listing any statement in the LETTER that is not supported by the APPLICANT FACTS or the JOB. Use an empty list when everything is supported.".into(),
        },
        Message {
            role: "user".into(),
            content: serde_json::to_string(&json!({
                "APPLICANT FACTS": profile.facts(),
                "JOB": title,
                "LETTER": result.text
            }))
            .expect("JSON value serialization"),
        },
    ];
    match ai::complete_json::<Verification>(state, pool, &verification_messages, true, 700).await {
        Ok(check) => warnings.extend(
            check
                .unsupported_claims
                .into_iter()
                .take(5)
                .map(|claim| format!("Check this claim, it is not in your profile: {claim}")),
        ),
        Err(AIError::Unavailable(_)) => warnings
            .push("The automatic fact check could not run. Read the letter carefully.".into()),
        Err(error) => return Err(error),
    }

    Ok(Some(Draft {
        cover_letter: result.text,
        answers: BTreeMap::new(),
        generated_by: format!("{}:{}", result.provider, result.model),
        warnings,
    }))
}

/// Build a template draft and, when requested, replace its letter with a
/// privacy-filtered AI draft while retaining the template's fact-only answers.
///
/// The caller supplies the initialized pool explicitly so routes can reuse
/// their existing `AppState` and database wiring.
pub async fn generate_draft(
    state: &AppState,
    pool: &PgPool,
    title: &str,
    company: Option<&str>,
    description: Option<&str>,
    profile: &DraftProfile,
    use_ai: bool,
) -> Result<Draft, AppError> {
    let base = template_draft(title, company, description, profile);
    if !use_ai {
        return Ok(base);
    }
    let Some(mut written) = ai_draft(state, pool, title, company, description, profile)
        .await
        .map_err(ai_error_to_app_error)?
    else {
        return Ok(base);
    };
    written.answers = base.answers;
    Ok(written)
}

fn ai_error_to_app_error(error: AIError) -> AppError {
    match error {
        AIError::Application(error) => error,
        error => AppError::internal(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, description: &str, url: &str) -> DraftProject {
        DraftProject {
            name: name.into(),
            description: description.into(),
            url: url.into(),
        }
    }

    #[test]
    fn template_uses_only_profile_facts_and_returns_grounded_answers() {
        let profile = DraftProfile {
            full_name: Some("Alex Example".into()),
            summary: Some("A careful Rust developer.".into()),
            skills: vec!["Rust".into(), "C++".into()],
            target_roles: vec!["backend".into()],
            projects: vec![project("Demo", "A profile project", "https://example.test")],
            ..DraftProfile::default()
        };
        let draft = template_draft(
            "Backend Engineer",
            Some("Example Co"),
            Some("<p>Rust and Java required.</p>"),
            &profile,
        );
        assert!(draft
            .cover_letter
            .contains("Dear Hiring Team at Example Co,"));
        assert!(draft.cover_letter.contains("Rust, which are part"));
        assert!(!draft.cover_letter.contains("Java"));
        assert!(draft.cover_letter.contains("Alex Example"));
        assert!(draft.answers["relevant_experience"].contains("Demo"));
        assert_eq!(draft.generated_by, "template");
    }

    #[test]
    fn html_cleanup_and_contact_redaction_match_privacy_contract() {
        assert_eq!(
            strip_html(Some("<p>First&nbsp;line</p><p>Second<br>line</p>")),
            "First\u{a0}line\nSecond\nline"
        );
        assert_eq!(
            redact_contact_details("Mail alex@example.com or call +1 (555) 123-4567"),
            "Mail [email] or call [phone]"
        );
    }

    #[test]
    fn profile_facts_redact_cv_contacts_but_preserve_other_facts() {
        let profile = DraftProfile {
            cv_excerpt: "alex@example.com 555-123-4567 Rust".into(),
            ..DraftProfile::default()
        };
        let facts = profile.facts();
        assert_eq!(facts["cv_excerpt"], "[email] [phone] Rust");
        assert!(facts["skills"].as_array().unwrap().is_empty());
    }
}
