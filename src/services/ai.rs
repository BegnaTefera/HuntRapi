//! OpenAI-compatible provider client, request budgets, fallback, and JSON validation.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Mutex;

use crate::{error::AppError, state::AppState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AIProvider {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub daily_cap: i64,
    pub no_training: bool,
}

impl AIProvider {
    pub fn usage_key(&self) -> String {
        format!("ai:{}", self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AIResult {
    pub text: String,
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    pub content: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AIError {
    #[error("{0}")]
    Unavailable(String),
    #[error("AI usage database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("{0}")]
    Application(#[from] AppError),
}

pub fn configured_ai_providers(state: &AppState) -> Vec<AIProvider> {
    let settings = &state.settings;
    let mut providers = Vec::new();
    if !settings.groq_api_key.is_empty() {
        providers.push(AIProvider {
            name: "groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            api_key: settings.groq_api_key.clone(),
            model: settings.groq_model.clone(),
            daily_cap: settings.groq_daily_cap,
            no_training: true,
        });
    }
    if !settings.cloudflare_api_token.is_empty() && !settings.cloudflare_account_id.is_empty() {
        providers.push(AIProvider {
            name: "cloudflare".into(),
            base_url: format!(
                "https://api.cloudflare.com/client/v4/accounts/{}/ai/v1",
                settings.cloudflare_account_id
            ),
            api_key: settings.cloudflare_api_token.clone(),
            model: settings.cloudflare_model.clone(),
            daily_cap: settings.cloudflare_daily_cap,
            no_training: true,
        });
    }
    if !settings.gemini_api_key.is_empty() {
        providers.push(AIProvider {
            name: "gemini".into(),
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key: settings.gemini_api_key.clone(),
            model: settings.gemini_model.clone(),
            daily_cap: settings.gemini_daily_cap,
            no_training: false,
        });
    }
    providers
}

static LIMITERS: std::sync::LazyLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

async fn acquire(provider: &str, requests_per_minute: i64) {
    let limit = requests_per_minute.max(1) as usize;
    loop {
        let wait = {
            let mut limiters = LIMITERS.lock().await;
            let times = limiters.entry(provider.to_string()).or_default();
            let now = Instant::now();
            while times
                .front()
                .map(|then| now.duration_since(*then) >= Duration::from_secs(60))
                .unwrap_or(false)
            {
                times.pop_front();
            }
            if times.len() < limit {
                times.push_back(now);
                return;
            }
            Duration::from_secs(60).saturating_sub(now.duration_since(times[0]))
        };
        tokio::time::sleep(wait).await;
    }
}

async fn reserve_usage(pool: &PgPool, provider: &AIProvider) -> Result<bool, sqlx::Error> {
    let key = provider.usage_key();
    let today = Utc::now().date_naive();
    let mut transaction = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(&key)
        .execute(&mut *transaction)
        .await?;
    let used: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(count), 0)::BIGINT FROM api_usage WHERE provider = $1 AND day = $2",
    )
    .bind(&key)
    .bind(today)
    .fetch_one(&mut *transaction)
    .await?;
    if used >= provider.daily_cap {
        transaction.commit().await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO api_usage (provider, day, count) VALUES ($1, $2, 1) \
         ON CONFLICT ON CONSTRAINT uq_api_usage_provider_day \
         DO UPDATE SET count = api_usage.count + 1",
    )
    .bind(&key)
    .bind(today)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(true)
}

#[derive(Debug)]
enum CallFailure {
    Skip(String),
    Retry(String),
}

async fn call_provider(
    state: &AppState,
    provider: &AIProvider,
    messages: &[Message],
    max_tokens: u32,
    temperature: f32,
) -> Result<String, CallFailure> {
    let response = state
        .http
        .post(format!("{}/chat/completions", provider.base_url))
        .bearer_auth(&provider.api_key)
        .timeout(Duration::from_secs(
            state.settings.api_timeout_seconds * u64::from(crate::state::AI_TIMEOUT_MULTIPLIER),
        ))
        .json(&serde_json::json!({
            "model": provider.model,
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": temperature,
        }))
        .send()
        .await
        .map_err(|error| CallFailure::Retry(error.to_string()))?;

    let status = response.status();
    if status.as_u16() == 429 {
        return Err(CallFailure::Skip("rate limited (HTTP 429)".into()));
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(CallFailure::Skip(format!(
            "credentials rejected (HTTP {})",
            status.as_u16()
        )));
    }
    if status.is_server_error() {
        return Err(CallFailure::Retry(format!(
            "server error (HTTP {})",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(CallFailure::Retry(format!("HTTP {}", status.as_u16())));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| CallFailure::Skip("unexpected response shape".into()))?;
    let text = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| CallFailure::Skip("unexpected response shape or empty response".into()))?;
    Ok(text.to_string())
}

pub async fn complete(
    state: &AppState,
    pool: &PgPool,
    messages: &[Message],
    sensitive: bool,
    max_tokens: u32,
    temperature: f32,
) -> Result<AIResult, AIError> {
    let providers = configured_ai_providers(state);
    complete_with_providers(
        state,
        pool,
        messages,
        sensitive,
        max_tokens,
        temperature,
        &providers,
    )
    .await
}

async fn complete_with_providers(
    state: &AppState,
    pool: &PgPool,
    messages: &[Message],
    sensitive: bool,
    max_tokens: u32,
    temperature: f32,
    providers: &[AIProvider],
) -> Result<AIResult, AIError> {
    let candidates: Vec<_> = providers
        .iter()
        .filter(|provider| !sensitive || provider.no_training)
        .collect();
    if candidates.is_empty() {
        return Err(AIError::Unavailable(format!(
            "no AI provider is configured for this request{}",
            if sensitive {
                " (sensitive requests need a no-training provider)"
            } else {
                ""
            }
        )));
    }

    let mut reasons = Vec::new();
    for provider in candidates {
        if !reserve_usage(pool, provider).await? {
            reasons.push(format!("{}: daily free-tier cap reached", provider.name));
            continue;
        }
        for attempt in 0..2 {
            acquire(&provider.name, state.settings.ai_requests_per_minute).await;
            if attempt == 1 {
                reserve_attempt(pool, provider).await?;
            }
            match call_provider(state, provider, messages, max_tokens, temperature).await {
                Ok(text) => {
                    return Ok(AIResult {
                        text,
                        provider: provider.name.clone(),
                        model: provider.model.clone(),
                    })
                }
                Err(CallFailure::Retry(reason)) => {
                    reasons.push(format!("{}: {}", provider.name, reason));
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        continue;
                    }
                }
                Err(CallFailure::Skip(reason)) => {
                    reasons.push(format!("{}: {}", provider.name, reason));
                }
            }
            break;
        }
    }
    Err(AIError::Unavailable(reasons.join("; ")))
}

async fn reserve_attempt(pool: &PgPool, provider: &AIProvider) -> Result<(), sqlx::Error> {
    let key = provider.usage_key();
    let today = Utc::now().date_naive();
    sqlx::query(
        "INSERT INTO api_usage (provider, day, count) VALUES ($1, $2, 1) \
         ON CONFLICT ON CONSTRAINT uq_api_usage_provider_day \
         DO UPDATE SET count = api_usage.count + 1",
    )
    .bind(key)
    .bind(today)
    .execute(pool)
    .await?;
    Ok(())
}

pub fn parse_json_object(text: &str) -> Result<Value, serde_json::Error> {
    static FENCES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^```(?:json)?\s*|\s*```$").expect("constant regex")
    });
    static OBJECT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)\{.*\}").expect("constant regex"));

    let cleaned = FENCES.replace_all(text.trim(), "").trim().to_string();
    if let Ok(value) = serde_json::from_str::<Value>(&cleaned) {
        if value.is_object() {
            return Ok(value);
        }
        return serde_json::from_str::<serde_json::Map<String, Value>>(&cleaned).map(Value::Object);
    }
    if let Some(found) = OBJECT.find(&cleaned) {
        let value: Value = serde_json::from_str(found.as_str())?;
        if value.is_object() {
            return Ok(value);
        }
        return serde_json::from_str::<serde_json::Map<String, Value>>(found.as_str())
            .map(Value::Object);
    }
    serde_json::from_str::<serde_json::Map<String, Value>>(&cleaned).map(Value::Object)
}

pub async fn complete_json<T>(
    state: &AppState,
    pool: &PgPool,
    messages: &[Message],
    sensitive: bool,
    max_tokens: u32,
) -> Result<T, AIError>
where
    T: for<'de> Deserialize<'de>,
{
    let mut conversation = messages.to_vec();
    let mut last_error = "invalid JSON".to_string();
    for _ in 0..2 {
        let result = complete(state, pool, &conversation, sensitive, max_tokens, 0.1).await?;
        match parse_json_object(&result.text)
            .map_err(|error| error.to_string())
            .and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()))
        {
            Ok(value) => return Ok(value),
            Err(error) => {
                last_error = error.chars().take(200).collect();
                conversation.push(Message {
                    role: "assistant".into(),
                    content: result.text,
                });
                conversation.push(Message {
                    role: "user".into(),
                    content: "That was not valid JSON for the requested shape. Reply again with only the JSON object.".into(),
                });
            }
        }
    }
    Err(AIError::Unavailable(format!(
        "model did not return valid JSON: {last_error}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{settings_for_tests, AppState};

    #[test]
    fn providers_follow_configured_order_and_filter_incomplete_cloudflare() {
        let mut settings = settings_for_tests();
        settings.groq_api_key = "g".into();
        settings.cloudflare_api_token = "c".into();
        settings.gemini_api_key = "m".into();
        let state = AppState::new(settings);
        let providers = configured_ai_providers(&state);
        assert_eq!(
            providers
                .iter()
                .map(|provider| provider.name.as_str())
                .collect::<Vec<_>>(),
            vec!["groq", "gemini"]
        );
        assert_eq!(
            providers
                .iter()
                .filter(|provider| provider.no_training)
                .count(),
            1
        );
    }

    #[test]
    fn parses_fenced_or_prose_wrapped_json_objects_only() {
        assert_eq!(
            parse_json_object("```json\n{\"ok\": true}\n```").unwrap()["ok"],
            true
        );
        assert_eq!(
            parse_json_object("Here: {\"items\": []} done").unwrap()["items"],
            serde_json::json!([])
        );
        assert!(parse_json_object("[1, 2]").is_err());
    }

    #[tokio::test]
    async fn sensitive_requests_reject_training_providers() {
        let state = AppState::new(settings_for_tests());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://user:pass@localhost:5432/openhunt")
            .unwrap();
        let provider = AIProvider {
            name: "gemini".into(),
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            daily_cap: 10,
            no_training: false,
        };
        let error = complete_with_providers(&state, &pool, &[], true, 100, 0.4, &[provider])
            .await
            .unwrap_err();
        assert!(matches!(error, AIError::Unavailable(message) if message.contains("no-training")));
    }
}
