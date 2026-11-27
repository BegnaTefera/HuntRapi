//! Skill vocabulary — direct port of the `_SKILLS` / `SKILL_LABELS` block in
//! `app/services/cv.py`.
//!
//! Two consumers rely on the exact list and label spelling:
//! * `scoring::extract_signals` builds the combined term regex from it;
//! * CV suggestions (`suggest_profile`) report labels to the client.
//!
//! Labels are the raw tokens with `-` replaced by a space (Python `_skill_label`).

use std::sync::LazyLock;

/// Token list copied verbatim from `cv.py` `_SKILLS`.
const SKILL_TOKENS: &[&str] = &[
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
    "React-Native",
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
    "GitHub-Actions",
    "GitLab-CI",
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
    "Power-BI",
    "Machine-Learning",
    "Deep-Learning",
    "NLP",
    "LLM",
    "Computer-Vision",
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
    "Raspberry-Pi",
    "Embedded",
    "FPGA",
    "Solidity",
];

/// `SKILL_LABELS` — tokens with hyphens turned into spaces, in source order.
/// Built once; the vocabulary is a fixed, tiny set.
static SKILL_LABELS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    SKILL_TOKENS
        .iter()
        .map(|token| {
            if token.contains('-') {
                Box::leak(token.replace('-', " ").into_boxed_str()) as &'static str
            } else {
                *token
            }
        })
        .collect()
});

/// Labels sorted longest-first, ties preserving source order (Python
/// `sorted(SKILL_LABELS, key=len, reverse=True)` is stable).
static LABELS_LONGEST_FIRST: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut labels = SKILL_LABELS.clone();
    // Stable sort by descending length (byte length == char length for this
    // ASCII vocabulary).
    labels.sort_by_key(|label| std::cmp::Reverse(label.len()));
    labels
});

pub fn skill_labels() -> &'static [&'static str] {
    &SKILL_LABELS
}

pub fn labels_longest_first() -> &'static [&'static str] {
    &LABELS_LONGEST_FIRST
}

/// Build the body of the Python `_TERMS_RE` alternation:
/// `re.escape(label).replace(r"\ ", r"[\s-]+")`, escaped per whitespace-separated
/// part and joined with `[\s-]+`.
pub fn term_alternation() -> String {
    labels_longest_first()
        .iter()
        .map(|label| {
            label
                .split(' ')
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join(r"[\s-]+")
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_conversion_matches_python() {
        let labels = skill_labels();
        assert_eq!(labels.len(), SKILL_TOKENS.len());
        assert!(labels.contains(&"React Native"));
        assert!(labels.contains(&"GitHub Actions"));
        assert!(labels.contains(&"GitLab CI"));
        assert!(labels.contains(&"Scikit learn"));
        assert!(labels.contains(&"Power BI"));
        assert!(labels.contains(&"Machine Learning"));
        assert!(labels.contains(&"Raspberry Pi"));
        assert!(labels.contains(&"C++"));
        assert!(labels.contains(&"C#"));
        assert!(labels.contains(&".NET"));
        assert!(labels.contains(&"CI/CD"));
    }

    #[test]
    fn longest_first_ordering() {
        let labels = labels_longest_first();
        let lengths: Vec<usize> = labels.iter().map(|label| label.len()).collect();
        let mut sorted = lengths.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(
            lengths, sorted,
            "labels must be sorted by descending length"
        );
        // "machine learning" (16) and "computer vision" (15) precede "react" (5).
        let machine = labels
            .iter()
            .position(|l| *l == "Machine Learning")
            .unwrap();
        let react = labels.iter().position(|l| *l == "React").unwrap();
        assert!(machine < react);
    }

    #[test]
    fn multiword_labels_use_the_separator_class() {
        let alternation = term_alternation();
        assert!(alternation.contains(r"Machine[\s-]+Learning"));
        assert!(alternation.contains(r"React[\s-]+Native"));
        assert!(alternation.contains(r"C\+\+"));
    }
}
