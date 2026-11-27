use std::io::{Cursor, Read};

use regex::Regex;
use std::sync::LazyLock;

use crate::error::AppError;

const MAX_TEXT_CHARS: usize = 60_000;
const MAX_PDF_PAGES: usize = 12;
const MAX_DOCX_XML_BYTES: u64 = 15_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CvKind {
    Pdf,
    Docx,
    Text,
}

impl CvKind {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Pdf => ".pdf",
            Self::Docx => ".docx",
            Self::Text => ".txt",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Pdf => "application/pdf",
            Self::Docx => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Self::Text => "text/plain; charset=utf-8",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Suggestions {
    pub full_name: Option<String>,
    pub skills: Vec<String>,
}

pub fn detect_kind(data: &[u8]) -> Result<CvKind, AppError> {
    if data.starts_with(b"%PDF-") {
        Ok(CvKind::Pdf)
    } else if data.starts_with(b"PK\x03\x04") {
        Ok(CvKind::Docx)
    } else if !data[..data.len().min(4096)].contains(&0) {
        Ok(CvKind::Text)
    } else {
        Err(AppError::cv_unsupported_type())
    }
}

pub fn extract_text(kind: CvKind, data: &[u8]) -> Result<String, AppError> {
    let text = match kind {
        CvKind::Pdf => {
            if data.windows(8).any(|window| window == b"/Encrypt") {
                return Err(AppError::cv_pdf_password_protected());
            }
            let extracted = pdf_extract::extract_text_from_mem(data)
                .map_err(|_| AppError::cv_pdf_unreadable())?;
            extracted
                .lines()
                .take(MAX_PDF_PAGES * 80)
                .collect::<Vec<_>>()
                .join("\n")
        }
        CvKind::Docx => extract_docx(data)?,
        CvKind::Text => match std::str::from_utf8(data) {
            Ok(text) => text.to_string(),
            Err(_) => data.iter().map(|byte| char::from(*byte)).collect(),
        },
    };

    Ok(normalize_text(&text))
}

fn extract_docx(data: &[u8]) -> Result<String, AppError> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(data)).map_err(|_| AppError::cv_docx_unreadable())?;
    let mut document = archive
        .by_name("word/document.xml")
        .map_err(|_| AppError::cv_docx_invalid())?;
    if document.size() > MAX_DOCX_XML_BYTES {
        return Err(AppError::cv_docx_too_large());
    }

    let mut xml = Vec::new();
    document
        .read_to_end(&mut xml)
        .map_err(|_| AppError::cv_docx_unreadable())?;
    let xml = String::from_utf8_lossy(&xml);
    let xml = xml
        .replace("</w:p>", "\n")
        .replace("<w:br/>", "\n")
        .replace("<w:br />", "\n")
        .replace("<w:tab/>", "\t")
        .replace("<w:tab />", "\t");
    let tags = Regex::new(r"<[^>]+>").expect("constant regex");
    Ok(decode_xml_entities(&tags.replace_all(&xml, "")))
}

fn decode_xml_entities(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn normalize_text(value: &str) -> String {
    static HORIZONTAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[ \t\r\f\v]+").expect("constant regex"));
    static NEWLINE_SPACES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r" ?\n ?").expect("constant regex"));
    static MANY_NEWLINES: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\n{3,}").expect("constant regex"));

    let text = HORIZONTAL.replace_all(value, " ");
    let text = NEWLINE_SPACES.replace_all(&text, "\n");
    let text = MANY_NEWLINES.replace_all(&text, "\n\n");
    text.trim().chars().take(MAX_TEXT_CHARS).collect()
}

static NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z][A-Za-z'’.-]+(?: [A-Z][A-Za-z'’.-]+){1,3}$").expect("constant regex")
});
static SKILLS: &[&str] = &[
    "Python",
    "JavaScript",
    "TypeScript",
    "Java",
    "Kotlin",
    "Swift",
    "Go",
    "Golang",
    "Rust",
    "Ruby",
    "PHP",
    "Scala",
    "Elixir",
    "Dart",
    "Perl",
    "Lua",
    "Haskell",
    "C++",
    "C#",
    ".NET",
    "Bash",
    "PowerShell",
    "SQL",
    "NoSQL",
    "GraphQL",
    "HTML",
    "CSS",
    "Sass",
    "React",
    "Next.js",
    "Vue",
    "Nuxt",
    "Angular",
    "Svelte",
    "Redux",
    "Tailwind",
    "Bootstrap",
    "jQuery",
    "Node.js",
    "Express",
    "NestJS",
    "Django",
    "Flask",
    "FastAPI",
    "Spring",
    "Laravel",
    "Rails",
    "Symfony",
    "ASP.NET",
    "React Native",
    "Flutter",
    "Android",
    "iOS",
    "SwiftUI",
    "Jetpack",
    "PostgreSQL",
    "MySQL",
    "SQLite",
    "MongoDB",
    "Redis",
    "Cassandra",
    "DynamoDB",
    "Elasticsearch",
    "Kafka",
    "RabbitMQ",
    "Snowflake",
    "BigQuery",
    "Redshift",
    "AWS",
    "Azure",
    "GCP",
    "Docker",
    "Kubernetes",
    "Terraform",
    "Ansible",
    "Jenkins",
    "GitHub Actions",
    "GitLab CI",
    "CI/CD",
    "Linux",
    "Nginx",
    "Prometheus",
    "Grafana",
    "Pandas",
    "NumPy",
    "SciPy",
    "Scikit-learn",
    "TensorFlow",
    "PyTorch",
    "Keras",
    "OpenCV",
    "MediaPipe",
    "Spark",
    "Hadoop",
    "Airflow",
    "dbt",
    "Tableau",
    "Power BI",
    "Machine Learning",
    "Deep Learning",
    "NLP",
    "LLM",
    "Computer Vision",
    "MLOps",
    "Git",
    "REST",
    "gRPC",
    "WebSockets",
    "OAuth",
    "JWT",
    "Microservices",
    "Agile",
    "Scrum",
    "Jira",
    "Figma",
    "Selenium",
    "Cypress",
    "Playwright",
    "Jest",
    "Pytest",
    "Unity",
    "Unreal",
    "Godot",
    "GDScript",
    "Blender",
    "OpenGL",
    "Vulkan",
    "Arduino",
    "Raspberry Pi",
    "Embedded",
    "FPGA",
    "Solidity",
];

pub fn suggest_profile(text: &str) -> Suggestions {
    let full_name = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(6)
        .map(str::trim)
        .map(|line| {
            if line.chars().all(|c| !c.is_alphabetic() || c.is_uppercase()) {
                title_case(line)
            } else {
                line.to_string()
            }
        })
        .find(|candidate| {
            NAME_RE.is_match(candidate)
                && ![
                    "curriculum vitae",
                    "resume",
                    "résumé",
                    "cv",
                    "profile",
                    "summary",
                    "contact",
                ]
                .contains(&candidate.to_lowercase().as_str())
                && !candidate.chars().any(|c| c.is_ascii_digit())
        });

    let skills = SKILLS
        .iter()
        .filter(|skill| contains_skill(text, skill))
        .map(|skill| skill.to_string())
        .collect();

    Suggestions { full_name, skills }
}

fn title_case(value: &str) -> String {
    value
        .split(' ')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first
                    .to_uppercase()
                    .chain(chars.flat_map(char::to_lowercase))
                    .collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn contains_skill(text: &str, skill: &str) -> bool {
    let normalized_text = text.to_lowercase().replace('-', " ");
    let normalized_skill = skill.to_lowercase().replace('-', " ");
    let needle = normalized_skill.as_str();
    normalized_text.match_indices(needle).any(|(start, _)| {
        let end = start + needle.len();
        let before = normalized_text[..start].chars().next_back();
        let after = normalized_text[end..].chars().next();
        let boundary = |c: Option<char>| {
            c.map_or(true, |v| {
                !(v.is_alphanumeric() || v == '_' || v == '+' || v == '#')
            })
        };
        boundary(before) && boundary(after)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_cv_normalization_and_suggestions() {
        let kind = detect_kind(b"JANE EXAMPLE\r\n\r\nSenior Rust Engineer").unwrap();
        assert_eq!(kind, CvKind::Text);
        let text = extract_text(kind, b"JANE EXAMPLE\r\n\r\nSenior Rust Engineer").unwrap();
        assert_eq!(text, "JANE EXAMPLE\n\nSenior Rust Engineer");
        let suggestions = suggest_profile(&text);
        assert_eq!(suggestions.full_name.as_deref(), Some("Jane Example"));
        assert!(suggestions.skills.iter().any(|skill| skill == "Rust"));
    }

    #[test]
    fn rejects_binary_and_unreadable_docx() {
        assert_eq!(
            detect_kind(b"\0\0\0").unwrap_err().detail,
            AppError::cv_unsupported_type().detail
        );
        assert!(extract_text(CvKind::Docx, b"PK\x03\x04invalid").is_err());
    }
}
