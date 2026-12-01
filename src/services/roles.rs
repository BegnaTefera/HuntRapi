//! Role families — direct port of `app/services/roles.py`.
//!
//! Every pattern is copied verbatim from the Python source; the same 18 families
//! in the same order (the `/roles` catalog order is part of the API contract).
//!
//! Parity notes:
//! * Python `casefold()` is approximated with `to_lowercase()` — identical for the
//!   ASCII titles this service deals with (documented divergence for e.g. "ß").
//! * Python's `lru_cache` on `_families_of` is intentionally not ported: regexes
//!   are compiled once (`LazyLock`) and matching a title is cheap; skipping the
//!   cache saves memory on the 512 MB target.

use regex::{Regex, RegexBuilder};
use std::sync::LazyLock;

pub struct RoleFamily {
    pub key: &'static str,
    pub label: &'static str,
    /// Alternatives joined in Python as `"|".join(f"(?:{item})" ...)`.
    pub patterns: &'static [&'static str],
    pub search_phrases: &'static [&'static str],
}

// Shared fragments from `roles.py` (`_LANGUAGES`, `_AI_TERM`, `_PERSON`) are
// expanded inline in the two patterns that use them (Rust statics cannot
// concatenate at runtime); see the comments there.

pub static ROLE_FAMILIES: &[RoleFamily] = &[
    RoleFamily {
        key: "backend",
        label: "Backend",
        patterns: &[
            r"\bback[\s-]*end\b",
            r"\bserver[\s-]*side\b",
            r"\bapi (?:engineer|developer)\b",
        ],
        search_phrases: &["backend engineer", "backend developer"],
    },
    RoleFamily {
        key: "frontend",
        label: "Frontend",
        patterns: &[
            r"\bfront[\s-]*end\b",
            r"\bui (?:engineer|developer)\b",
            r"\bweb developer\b",
            r"\b(?:react|angular|vue|javascript|typescript) (?:engineer|developer)\b",
        ],
        search_phrases: &["frontend engineer", "frontend developer"],
    },
    RoleFamily {
        key: "full-stack",
        label: "Full-stack",
        patterns: &[r"\bfull[\s-]*stack\b"],
        search_phrases: &["full stack engineer", "full stack developer"],
    },
    RoleFamily {
        key: "software-engineer",
        label: "Software engineer (general)",
        patterns: &[
            r"\bsoftware\b[\w\s,/&()-]{0,25}?\b(?:engineer|developer)\b",
            r"\bswe\b",
            r"\bprogrammer\b",
            r"\bapplication (?:engineer|developer)\b",
            // r"\b(?:{LANGUAGES})\s+(?:engineer|developer)\b"
            r"\b(?:python|java|javascript|typescript|ruby|php|golang|rust|scala|kotlin|swift|c\+\+|c#|\.net|node(?:\.?js)?|elixir|salesforce|wordpress|shopify|sap|laravel|django|rails|react|angular|vue)\s+(?:engineer|developer)\b",
        ],
        search_phrases: &["software engineer", "software developer"],
    },
    RoleFamily {
        key: "mobile",
        label: "Mobile",
        patterns: &[
            r"\bmobile\s+(?:\w+\s+)?(?:engineer|developer|architect)\b",
            r"\bios\s+(?:\w+\s+)?(?:engineer|developer)\b",
            r"\bandroid\s+(?:\w+\s+)?(?:engineer|developer)\b",
            r"\breact native\b",
            r"\bflutter\b",
        ],
        search_phrases: &["mobile engineer", "ios developer"],
    },
    RoleFamily {
        key: "devops",
        label: "DevOps, SRE and cloud",
        patterns: &[
            r"\bdevops\b",
            r"\bdevsecops\b",
            r"\bsre\b",
            r"\bsite reliability\b",
            r"\bplatform engineer",
            r"\binfrastructure engineer",
            r"\bcloud (?:engineer|architect|developer)\b",
            r"\bsystems? (?:engineer|administrator|admin)\b",
            r"\bsysadmin\b",
            r"\brelease engineer",
            r"\bbuild engineer",
            r"\bnetwork engineer",
        ],
        search_phrases: &["devops engineer", "site reliability engineer"],
    },
    RoleFamily {
        key: "data",
        label: "Data and analytics",
        patterns: &[
            r"\bdata (?:engineer|analyst|scientist|architect|analytics|platform)",
            r"\banalytics engineer",
            r"\bbi (?:developer|analyst|engineer)\b",
            r"\bbusiness intelligence\b",
            r"\bdatabase (?:administrator|engineer|developer)\b",
            r"\bdba\b",
            r"\betl (?:developer|engineer)\b",
            r"\bdata warehouse\b",
        ],
        search_phrases: &["data engineer", "data analyst"],
    },
    RoleFamily {
        key: "ml-ai",
        label: "Machine learning and AI",
        patterns: &[
            // rf"\b{AI_TERM}\b[\w\s/,&-]{{0,20}}?\b{PERSON}\b"
            r"\b(?:ai|artificial intelligence|ml|machine learning|deep learning|nlp|llm|computer vision|generative ai|genai|rlhf|data science)\b[\w\s/,&-]{0,20}?\b(?:engineer|developer|scientist|researcher|architect|specialist|lead|trainer|evaluator|tester|rater|annotator|labeler|auditor|reviewer|moderator|validator|red teamer|quality analyst|test analyst|data curator)\b",
            // rf"\b(?:engineer|scientist|researcher)\b[\w\s/,&-]{{0,15}}?\b{AI_TERM}\b"
            r"\b(?:engineer|scientist|researcher)\b[\w\s/,&-]{0,15}?\b(?:ai|artificial intelligence|ml|machine learning|deep learning|nlp|llm|computer vision|generative ai|genai|rlhf|data science)\b",
            r"\bapplied scientist\b",
            r"\bresearch (?:scientist|engineer)\b",
            r"\bmlops\b",
            r"\bprompt engineer",
            r"\bdata (?:annotator|labeler|labeling specialist|annotation specialist)\b",
        ],
        search_phrases: &[
            "machine learning engineer",
            "ai engineer",
            "ai trainer",
            "ai evaluator",
            "llm evaluator",
            "ai data annotator",
            "ai tester",
            "ai red teamer",
        ],
    },
    RoleFamily {
        key: "qa",
        label: "QA and testing",
        patterns: &[
            r"\bqa\b",
            r"\bquality assurance\b",
            r"\bsdet\b",
            r"\btest (?:engineer|automation|analyst)",
            r"\bsoftware tester\b",
            r"\bautomation (?:engineer|tester)\b",
            r"\bquality engineer",
        ],
        search_phrases: &["qa engineer", "sdet"],
    },
    RoleFamily {
        key: "security",
        label: "Security",
        patterns: &[
            r"\bsecurity (?:engineer|analyst|architect|researcher|specialist|consultant|operations)",
            r"\bappsec\b",
            r"\binfosec\b",
            r"\bcyber\s*security\b",
            r"\bpenetration test",
            r"\bpentest",
            r"\bsoc analyst\b",
            r"\bthreat (?:intelligence|hunter|analyst)",
        ],
        search_phrases: &["security engineer", "application security"],
    },
    RoleFamily {
        key: "design",
        label: "Product design and UX",
        patterns: &[
            r"\bux\b",
            r"\bui/ux\b",
            r"\bproduct designer\b",
            r"\bui designer\b",
            r"\buser experience\b",
            r"\buser interface\b",
            r"\binteraction designer\b",
            r"\bdesign systems?\b",
            r"\bvisual designer\b",
            r"\bweb designer\b",
        ],
        search_phrases: &["product designer", "ux designer"],
    },
    RoleFamily {
        key: "product",
        label: "Product and project management",
        patterns: &[
            r"\bproduct (?:manager|owner|lead|analyst)\b",
            r"\btechnical product\b",
            r"\bprogram manager\b",
            r"\bproject manager\b",
            r"\bscrum master\b",
            r"\bdelivery manager\b",
            r"\bagile coach\b",
            r"\bbusiness analyst\b",
        ],
        search_phrases: &["product manager", "technical program manager"],
    },
    RoleFamily {
        key: "engineering-management",
        label: "Engineering management",
        patterns: &[
            r"\bengineering manager\b",
            r"\bhead of engineering\b",
            r"\bvp (?:of )?engineering\b",
            r"\bdirector of engineering\b",
            r"\bcto\b",
            r"\bchief technology officer\b",
            r"\btech(?:nical)? lead\b",
        ],
        search_phrases: &["engineering manager", "technical lead"],
    },
    RoleFamily {
        key: "support",
        label: "Technical support and solutions",
        patterns: &[
            r"\b(?:technical|customer|it|application|product|desktop) support\b",
            r"\bsupport engineer",
            r"\bsolutions? (?:engineer|architect|consultant)",
            r"\bsales engineer",
            r"\bcustomer success engineer",
            r"\btechnical account manager\b",
            r"\b(?:implementation|integration) (?:engineer|specialist|consultant)",
            r"\bit (?:administrator|specialist|technician)\b",
            r"\bhelp ?desk\b",
        ],
        search_phrases: &["support engineer", "solutions engineer"],
    },
    RoleFamily {
        key: "devrel-docs",
        label: "Developer relations and technical writing",
        patterns: &[
            r"\bdeveloper (?:advocate|relations|evangelist|experience|educator)\b",
            r"\bdevrel\b",
            r"\btechnical writer\b",
            r"\bdocumentation (?:engineer|writer)\b",
        ],
        search_phrases: &["developer advocate", "technical writer"],
    },
    RoleFamily {
        key: "embedded",
        label: "Embedded and hardware",
        patterns: &[
            r"\bembedded\b",
            r"\bfirmware\b",
            r"\bfpga\b",
            r"\bhardware engineer\b",
            r"\brobotics\b",
            r"\biot (?:engineer|developer)",
            r"\bverification engineer\b",
        ],
        search_phrases: &["embedded engineer", "firmware engineer"],
    },
    RoleFamily {
        key: "game",
        label: "Game development",
        patterns: &[
            r"\bgame (?:developer|engineer|designer|programmer)\b",
            r"\bgameplay\b",
            r"\bgraphics (?:engineer|programmer)\b",
            r"\bunity (?:developer|engineer)\b",
            r"\bunreal\b",
        ],
        search_phrases: &["game developer", "gameplay engineer"],
    },
    RoleFamily {
        key: "web3",
        label: "Blockchain and web3",
        patterns: &[
            r"\bblockchain\b",
            r"\bweb3\b",
            r"\bsmart contract\b",
            r"\bsolidity\b",
            r"\bcrypto (?:engineer|developer)\b",
            r"\bprotocol engineer\b",
        ],
        search_phrases: &["blockchain engineer", "smart contract developer"],
    },
];

struct CompiledFamily {
    key: &'static str,
    label: &'static str,
    regex: Regex,
    search_phrases: &'static [&'static str],
}

static FAMILIES: LazyLock<Vec<CompiledFamily>> = LazyLock::new(|| {
    ROLE_FAMILIES
        .iter()
        .map(|family| CompiledFamily {
            key: family.key,
            label: family.label,
            regex: compile(family.patterns),
            search_phrases: family.search_phrases,
        })
        .collect()
});

/// Same construction as Python's `_compile`: `"|".join(f"(?:{item})")`, re.IGNORECASE.
fn compile(alternatives: &[&str]) -> Regex {
    let joined = alternatives
        .iter()
        .map(|item| format!("(?:{item})"))
        .collect::<Vec<_>>()
        .join("|");
    RegexBuilder::new(&joined)
        .case_insensitive(true)
        .build()
        .expect("role family pattern must compile")
}

fn families_of(title: &str) -> impl Iterator<Item = &'static str> + '_ {
    FAMILIES
        .iter()
        .filter(move |family| family.regex.is_match(title))
        .map(|family| family.key)
}

/// `matching_families` — family keys matching `title`, in catalog order.
pub fn matching_families(title: &str) -> Vec<&'static str> {
    families_of(title).collect()
}

/// `is_tech_title` — true when the title belongs to any tech role family.
pub fn is_tech_title(title: &str) -> bool {
    families_of(title).next().is_some()
}

/// `split_role_values` — separate known family keys from free text (both deduped,
/// insertion order preserved, values trimmed + lowercased).
pub fn split_role_values(values: &[String]) -> (Vec<String>, Vec<String>) {
    let mut keys: Vec<String> = Vec::new();
    let mut custom: Vec<String> = Vec::new();
    for value in values {
        let normalized = value.trim().to_lowercase();
        if normalized.is_empty() {
            continue;
        }
        if FAMILIES.iter().any(|family| family.key == normalized) {
            if !keys.contains(&normalized) {
                keys.push(normalized);
            }
        } else if !custom.contains(&normalized) {
            custom.push(normalized);
        }
    }
    (keys, custom)
}

/// `matches_roles`.
pub fn matches_roles(title: &str, role_values: &[String], custom_keywords: &[String]) -> bool {
    let (keys, free_text) = split_role_values(role_values);
    let mut keywords: Vec<String> = free_text;
    for item in custom_keywords {
        let value = item.trim().to_lowercase();
        if !value.is_empty() {
            keywords.push(value);
        }
    }

    let lowered = title.to_lowercase();
    if keywords
        .iter()
        .any(|keyword| lowered.contains(keyword.as_str()))
    {
        return true;
    }
    if !keys.is_empty() {
        // `not set(keys).isdisjoint(_families_of(title))`
        return families_of(title).any(|family| keys.iter().any(|key| key == family));
    }
    if keywords.is_empty() {
        is_tech_title(title)
    } else {
        false
    }
}

/// `search_phrases_for` — deduplicated phrases for the selected families
/// (all families when nothing is selected).
pub fn search_phrases_for(role_values: &[String]) -> Vec<String> {
    let (keys, _custom) = split_role_values(role_values);
    let chosen: Vec<&str> = if keys.is_empty() {
        FAMILIES.iter().map(|family| family.key).collect()
    } else {
        keys.iter().map(String::as_str).collect()
    };
    let mut phrases: Vec<String> = Vec::new();
    for key in chosen {
        if let Some(family) = FAMILIES.iter().find(|family| family.key == key) {
            for phrase in family.search_phrases {
                let phrase = phrase.to_string();
                if !phrases.contains(&phrase) {
                    phrases.push(phrase);
                }
            }
        }
    }
    phrases
}

/// `catalog` — `[{key, label}]` in catalog order (the `/roles` response).
pub fn catalog() -> Vec<(&'static str, &'static str)> {
    FAMILIES
        .iter()
        .map(|family| (family.key, family.label))
        .collect()
}

/// The role-family keys, in catalog order.
pub fn all_family_keys() -> Vec<&'static str> {
    FAMILIES.iter().map(|family| family.key).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn catalog_is_the_eighteen_families_in_order() {
        let keys: Vec<&str> = catalog().iter().map(|(key, _)| *key).collect();
        assert_eq!(
            keys,
            vec![
                "backend",
                "frontend",
                "full-stack",
                "software-engineer",
                "mobile",
                "devops",
                "data",
                "ml-ai",
                "qa",
                "security",
                "design",
                "product",
                "engineering-management",
                "support",
                "devrel-docs",
                "embedded",
                "game",
                "web3",
            ]
        );
        assert_eq!(catalog()[0], ("backend", "Backend"));
        assert_eq!(catalog()[8], ("qa", "QA and testing"));
    }

    #[test]
    fn families_match_python_vectors() {
        assert_eq!(matching_families("Backend Engineer"), vec!["backend"]);
        assert_eq!(
            matching_families("Senior Backend Engineer"),
            vec!["backend"]
        );
        assert_eq!(
            matching_families("Full-Stack Developer"),
            vec!["full-stack"]
        );
        assert_eq!(matching_families("Frontend Engineer"), vec!["frontend"]);
        assert_eq!(matching_families("DevOps Engineer"), vec!["devops"]);
        assert_eq!(
            matching_families("Staff Software Engineer"),
            vec!["software-engineer"]
        );
        assert_eq!(matching_families("Data Analyst"), vec!["data"]);
        assert_eq!(
            matching_families("Lead QA Engineer"),
            vec!["qa"],
            "engineering-management must not swallow 'Lead QA Engineer'"
        );
        assert_eq!(matching_families("Product Designer"), vec!["design"]);
        assert!(matching_families("Account Executive").is_empty());
        assert_eq!(
            matching_families("Machine Learning Engineer"),
            vec!["ml-ai"]
        );
        for title in [
            "AI Trainer",
            "LLM Evaluator",
            "AI Data Annotator",
            "AI Quality Analyst",
            "AI Red Teamer",
            "Data Annotator",
        ] {
            assert_eq!(matching_families(title), vec!["ml-ai"], "{title}");
        }
        assert_eq!(
            matching_families("React Native Developer"),
            vec!["mobile"],
            "'react' is not followed by engineer/developer, so software-engineer stays off"
        );
    }

    #[test]
    fn is_tech_title_matches_family_presence() {
        assert!(is_tech_title("Backend Engineer"));
        assert!(!is_tech_title("Account Executive"));
        assert!(!is_tech_title(""));
    }

    #[test]
    fn matches_roles_semantics() {
        // Known keys: intersection with the title's families.
        assert!(matches_roles(
            "Backend Engineer",
            &values(&["backend", "full-stack"]),
            &[]
        ));
        assert!(!matches_roles(
            "Frontend Engineer",
            &values(&["backend", "full-stack"]),
            &[]
        ));

        // No selection at all: every tech family counts.
        assert!(matches_roles("Data Analyst", &[], &[]));
        assert!(!matches_roles("Account Executive", &[], &[]));

        // Free-text keywords are plain case-insensitive substrings.
        assert!(matches_roles(
            "Product Designer",
            &[],
            &values(&["designer"])
        ));
        // A non-matching free-text value with no known keys is a miss (Python parity).
        assert!(!matches_roles(
            "Senior Product Designer",
            &values(&["weird legacy role"]),
            &[]
        ));
        assert!(!matches_roles(
            "Account Executive",
            &values(&["backend"]),
            &values(&["designer"])
        ));
    }

    #[test]
    fn split_role_values_keeps_order_and_dedupes() {
        let (keys, custom) = split_role_values(&values(&[
            " Backend ",
            "custom title",
            "backend",
            "BACKEND",
            "",
            "custom title",
        ]));
        assert_eq!(keys, vec!["backend"]);
        assert_eq!(custom, vec!["custom title"]);
    }

    #[test]
    fn search_phrases_all_families_when_empty() {
        let phrases = search_phrases_for(&[]);
        assert_eq!(
            phrases.len(),
            42,
            "36 base phrases plus 6 AI training phrases"
        );
        assert_eq!(phrases[0], "backend engineer");
        let chosen = search_phrases_for(&values(&["backend"]));
        assert_eq!(chosen, vec!["backend engineer", "backend developer"]);
        assert_eq!(
            search_phrases_for(&values(&["ml-ai"])),
            vec![
                "machine learning engineer",
                "ai engineer",
                "ai trainer",
                "ai evaluator",
                "llm evaluator",
                "ai data annotator",
                "ai tester",
                "ai red teamer",
            ]
        );
    }
}
