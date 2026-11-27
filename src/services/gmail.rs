//! Gmail OAuth, token storage, and metadata-only Gmail API access.

use std::time::Duration;

use aes::Aes128;
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use cbc::{
    cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit},
    Decryptor, Encryptor,
};
use chrono::{DateTime, TimeDelta, Utc};
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use reqwest::StatusCode;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use crate::{config::Settings, state::AppState};

const GOOGLE_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const GMAIL_API: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const GMAIL_SCOPE: &str = "https://www.googleapis.com/auth/gmail.metadata";
const GMAIL_NOT_CONFIGURED: &str = "Gmail OAuth is not configured on this server.";

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct GmailError(pub String);

impl GmailError {
    fn new(message: &str) -> Self {
        Self(message.to_owned())
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Connection {
    pub id: i32,
    pub user_id: i32,
    pub gmail_address: String,
    pub access_token_encrypted: String,
    pub refresh_token_encrypted: String,
    pub access_token_expires_at: DateTime<Utc>,
    pub oauth_state_hash: Option<String>,
    pub oauth_state_expires_at: Option<DateTime<Utc>>,
}

fn configured(settings: &Settings) -> Result<(), GmailError> {
    if settings.gmail_oauth_configured() {
        Ok(())
    } else {
        Err(GmailError::new(GMAIL_NOT_CONFIGURED))
    }
}

fn encrypt(settings: &Settings, plaintext: &str) -> Result<String, GmailError> {
    let key = Sha256::digest(settings.secret_key.as_bytes());
    let mut iv = [0_u8; 16];
    OsRng.fill_bytes(&mut iv);

    let ciphertext = Encryptor::<Aes128>::new_from_slices(&key[16..], &iv)
        .map_err(|_| GmailError::new("Could not encrypt Gmail credentials."))?
        .encrypt_padded_vec_mut::<Pkcs7>(plaintext.as_bytes());
    let mut token = Vec::with_capacity(1 + 8 + 16 + ciphertext.len() + 32);
    token.push(0x80);
    token.extend_from_slice(&(Utc::now().timestamp() as u64).to_be_bytes());
    token.extend_from_slice(&iv);
    token.extend_from_slice(&ciphertext);
    let mut mac = HmacSha256::new_from_slice(&key[..16])
        .map_err(|_| GmailError::new("Could not encrypt Gmail credentials."))?;
    mac.update(&token);
    token.extend_from_slice(&mac.finalize().into_bytes());
    Ok(URL_SAFE.encode(token))
}

fn decrypt(settings: &Settings, token: &str) -> Result<String, GmailError> {
    let invalid =
        || GmailError::new("Stored Gmail credentials cannot be decrypted; check SECRET_KEY.");
    let data = URL_SAFE
        .decode(token)
        .or_else(|_| URL_SAFE_NO_PAD.decode(token))
        .map_err(|_| invalid())?;
    if data.len() < 73 || data[0] != 0x80 || (data.len() - 57) % 16 != 0 {
        return Err(invalid());
    }
    let key = Sha256::digest(settings.secret_key.as_bytes());
    let signed_len = data.len() - 32;
    let mut mac = HmacSha256::new_from_slice(&key[..16]).map_err(|_| invalid())?;
    mac.update(&data[..signed_len]);
    mac.verify_slice(&data[signed_len..])
        .map_err(|_| invalid())?;
    let plaintext = Decryptor::<Aes128>::new_from_slices(&key[16..], &data[9..25])
        .map_err(|_| invalid())?
        .decrypt_padded_vec_mut::<Pkcs7>(&data[25..signed_len])
        .map_err(|_| invalid())?;
    String::from_utf8(plaintext).map_err(|_| invalid())
}

fn digest_state(state: &str) -> String {
    hex::encode(Sha256::digest(state.as_bytes()))
}

fn now() -> DateTime<Utc> {
    Utc::now()
}

pub async fn start_oauth(state: &AppState, user_id: i32) -> Result<String, GmailError> {
    configured(&state.settings)?;
    let pool = state
        .require_db()
        .map_err(|_| GmailError::new("Database is unavailable."))?;
    let mut raw_state = [0_u8; 32];
    OsRng.fill_bytes(&mut raw_state);
    let oauth_state = URL_SAFE_NO_PAD.encode(raw_state);
    let state_hash = digest_state(&oauth_state);
    let current = now();

    let existing = sqlx::query_as::<_, Connection>(
        "SELECT id, user_id, gmail_address, access_token_encrypted, \
         refresh_token_encrypted, access_token_expires_at, oauth_state_hash, \
         oauth_state_expires_at FROM gmail_connections WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|_| GmailError::new("Could not store Gmail authorization state."))?;

    if existing.is_some() {
        sqlx::query(
            "UPDATE gmail_connections SET oauth_state_hash = $2, \
             oauth_state_expires_at = $3, updated_at = $4 WHERE user_id = $1",
        )
        .bind(user_id)
        .bind(state_hash)
        .bind(current + TimeDelta::minutes(10))
        .bind(current)
        .execute(pool)
        .await
        .map_err(|_| GmailError::new("Could not store Gmail authorization state."))?;
    } else {
        sqlx::query(
            "INSERT INTO gmail_connections (user_id, gmail_address, \
             access_token_encrypted, refresh_token_encrypted, \
             access_token_expires_at, oauth_state_hash, oauth_state_expires_at, updated_at) \
             VALUES ($1, 'pending', 'pending', 'pending', $2, $3, $4, $5)",
        )
        .bind(user_id)
        .bind(current)
        .bind(state_hash)
        .bind(current + TimeDelta::minutes(10))
        .bind(current)
        .execute(pool)
        .await
        .map_err(|_| GmailError::new("Could not store Gmail authorization state."))?;
    }

    let mut url = reqwest::Url::parse(GOOGLE_AUTHORIZE_URL)
        .map_err(|_| GmailError::new("Google OAuth request failed."))?;
    url.query_pairs_mut()
        .append_pair("client_id", &state.settings.gmail_client_id)
        .append_pair("redirect_uri", &state.settings.gmail_redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &format!("openid email {GMAIL_SCOPE}"))
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("include_granted_scopes", "true")
        .append_pair("state", &oauth_state);
    Ok(url.into())
}

async fn token_request(state: &AppState, form: &[(&str, &str)]) -> Result<Value, GmailError> {
    let response = state
        .http
        .post(GOOGLE_TOKEN_URL)
        .form(form)
        .timeout(Duration::from_secs(state.settings.api_timeout_seconds))
        .send()
        .await
        .map_err(|_| GmailError::new("Google OAuth request failed."))?;
    if !response.status().is_success() {
        return Err(GmailError::new("Google OAuth request failed."));
    }
    let value: Value = response
        .json()
        .await
        .map_err(|_| GmailError::new("Google OAuth request failed."))?;
    if !value.is_object()
        || value.get("error").is_some_and(|error| match error {
            Value::Null | Value::Bool(false) => false,
            Value::String(value) => !value.is_empty(),
            Value::Number(value) => value.as_f64() != Some(0.0),
            _ => true,
        })
    {
        return Err(GmailError::new(
            "Google OAuth returned an invalid token response.",
        ));
    }
    Ok(value)
}

fn expires_in(value: &Value) -> i64 {
    value
        .get("expires_in")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or(3600)
        .max(60)
}

pub async fn finish_oauth(
    state: &AppState,
    oauth_state: &str,
    code: &str,
) -> Result<(), GmailError> {
    configured(&state.settings)?;
    let pool = state
        .require_db()
        .map_err(|_| GmailError::new("Database is unavailable."))?;
    let hash = digest_state(oauth_state);
    let mut connection = sqlx::query_as::<_, Connection>(
        "SELECT id, user_id, gmail_address, access_token_encrypted, \
         refresh_token_encrypted, access_token_expires_at, oauth_state_hash, \
         oauth_state_expires_at FROM gmail_connections WHERE oauth_state_hash = $1",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await
    .map_err(|_| GmailError::new("Could not validate Gmail authorization state."))?
    .filter(|row| {
        row.oauth_state_expires_at
            .is_some_and(|expires| expires >= now())
    })
    .ok_or_else(|| GmailError::new("Gmail authorization expired; please try again."))?;

    let cleared_at = now();
    sqlx::query(
        "UPDATE gmail_connections SET oauth_state_hash = NULL, \
         oauth_state_expires_at = NULL, updated_at = $2 WHERE id = $1",
    )
    .bind(connection.id)
    .bind(cleared_at)
    .execute(pool)
    .await
    .map_err(|_| GmailError::new("Could not validate Gmail authorization state."))?;
    connection.oauth_state_hash = None;
    connection.oauth_state_expires_at = None;

    let tokens = token_request(
        state,
        &[
            ("code", code),
            ("client_id", &state.settings.gmail_client_id),
            ("client_secret", &state.settings.gmail_client_secret),
            ("redirect_uri", &state.settings.gmail_redirect_uri),
            ("grant_type", "authorization_code"),
        ],
    )
    .await?;
    let access_token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| GmailError::new("Google OAuth did not return an access token."))?;
    let refresh_token = match tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        Some(token) => token.to_owned(),
        None => decrypt(&state.settings, &connection.refresh_token_encrypted).map_err(|_| {
            GmailError::new("Google did not provide a refresh token; authorize Gmail again.")
        })?,
    };

    let identity_response = state
        .http
        .get(GOOGLE_USERINFO_URL)
        .bearer_auth(access_token)
        .timeout(Duration::from_secs(state.settings.api_timeout_seconds))
        .send()
        .await
        .map_err(|_| GmailError::new("Could not verify the connected Google account."))?;
    if !identity_response.status().is_success() {
        return Err(GmailError::new(
            "Could not verify the connected Google account.",
        ));
    }
    let identity: Value = identity_response
        .json()
        .await
        .map_err(|_| GmailError::new("Could not verify the connected Google account."))?;
    let address = identity
        .get("email")
        .and_then(Value::as_str)
        .filter(|email| {
            identity.get("email_verified") == Some(&Value::Bool(true)) && email.contains('@')
        })
        .ok_or_else(|| GmailError::new("Google did not verify the connected Gmail address."))?
        .to_lowercase();

    let mut transaction = pool
        .begin()
        .await
        .map_err(|_| GmailError::new("Could not update Gmail connection."))?;
    if connection.gmail_address != "pending" && connection.gmail_address != address {
        sqlx::query("DELETE FROM emails WHERE user_id = $1")
            .bind(connection.user_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| GmailError::new("Could not update Gmail connection."))?;
        sqlx::query("DELETE FROM tracked_gmail_threads WHERE user_id = $1")
            .bind(connection.user_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| GmailError::new("Could not update Gmail connection."))?;
    }
    let current = now();
    sqlx::query(
        "UPDATE gmail_connections SET gmail_address = $2, access_token_encrypted = $3, \
         refresh_token_encrypted = $4, access_token_expires_at = $5, \
         oauth_state_hash = NULL, oauth_state_expires_at = NULL, updated_at = $6 \
         WHERE id = $1",
    )
    .bind(connection.id)
    .bind(address)
    .bind(encrypt(&state.settings, access_token)?)
    .bind(encrypt(&state.settings, &refresh_token)?)
    .bind(current + TimeDelta::seconds(expires_in(&tokens)))
    .bind(current)
    .execute(&mut *transaction)
    .await
    .map_err(|_| GmailError::new("Could not update Gmail connection."))?;
    transaction
        .commit()
        .await
        .map_err(|_| GmailError::new("Could not update Gmail connection."))?;
    Ok(())
}

pub async fn connection_for_user(
    pool: &PgPool,
    user_id: i32,
) -> Result<Option<Connection>, GmailError> {
    sqlx::query_as::<_, Connection>(
        "SELECT id, user_id, gmail_address, access_token_encrypted, \
         refresh_token_encrypted, access_token_expires_at, oauth_state_hash, \
         oauth_state_expires_at FROM gmail_connections \
         WHERE user_id = $1 AND gmail_address != 'pending'",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|_| GmailError::new("Could not read Gmail connection."))
}

async fn access_token(
    state: &AppState,
    connection: &mut Connection,
    force_refresh: bool,
) -> Result<String, GmailError> {
    configured(&state.settings)?;
    if !force_refresh && connection.access_token_expires_at > now() + TimeDelta::seconds(60) {
        return decrypt(&state.settings, &connection.access_token_encrypted);
    }
    let refresh_token = decrypt(&state.settings, &connection.refresh_token_encrypted)?;
    let tokens = token_request(
        state,
        &[
            ("client_id", &state.settings.gmail_client_id),
            ("client_secret", &state.settings.gmail_client_secret),
            ("refresh_token", &refresh_token),
            ("grant_type", "refresh_token"),
        ],
    )
    .await?;
    let token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| GmailError::new("Google did not return a refreshed access token."))?;
    let response_refresh = tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty());
    let encrypted_refresh = match response_refresh {
        Some(token) => encrypt(&state.settings, token)?,
        None => connection.refresh_token_encrypted.clone(),
    };
    let current = now();
    sqlx::query(
        "UPDATE gmail_connections SET access_token_encrypted = $2, \
         refresh_token_encrypted = $3, access_token_expires_at = $4, updated_at = $5 \
         WHERE id = $1",
    )
    .bind(connection.id)
    .bind(encrypt(&state.settings, token)?)
    .bind(&encrypted_refresh)
    .bind(current + TimeDelta::seconds(expires_in(&tokens)))
    .bind(current)
    .execute(
        state
            .require_db()
            .map_err(|_| GmailError::new("Database is unavailable."))?,
    )
    .await
    .map_err(|_| GmailError::new("Could not update Gmail connection."))?;
    connection.access_token_encrypted = encrypt(&state.settings, token)?;
    connection.refresh_token_encrypted = encrypted_refresh;
    connection.access_token_expires_at = current + TimeDelta::seconds(expires_in(&tokens));
    Ok(token.to_owned())
}

async fn gmail_request(
    state: &AppState,
    connection: &mut Connection,
    path: &str,
    params: &[(&str, &str)],
) -> Result<Value, GmailError> {
    for attempt in 0..2 {
        let token = access_token(state, connection, attempt > 0).await?;
        let url = format!("{GMAIL_API}/{path}");
        let response = state
            .http
            .get(url)
            .query(params)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| GmailError::new("Gmail API request failed."))?;
        if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
            continue;
        }
        let status = response.status();
        if !status.is_success() {
            return Err(GmailError(format!(
                "Gmail API returned HTTP {}.",
                status.as_u16()
            )));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| GmailError(format!("Gmail API returned HTTP {}.", status.as_u16())))?;
        if !value.is_object() {
            return Err(GmailError::new("Gmail API returned an invalid response."));
        }
        return Ok(value);
    }
    Err(GmailError::new(
        "Gmail authorization expired; reconnect the account.",
    ))
}

async fn thread(
    state: &AppState,
    connection: &mut Connection,
    thread_id: &str,
) -> Result<Vec<Value>, GmailError> {
    let params = [
        ("format", "metadata"),
        ("metadataHeaders", "From"),
        ("metadataHeaders", "To"),
        ("metadataHeaders", "Subject"),
        ("metadataHeaders", "Date"),
        ("metadataHeaders", "Message-ID"),
    ];
    let value = gmail_request(state, connection, &format!("threads/{thread_id}"), &params).await?;
    value
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| !messages.is_empty())
        .cloned()
        .ok_or_else(|| GmailError::new("Gmail returned a thread without messages."))
}

fn headers(message: &Value) -> Vec<(String, String)> {
    message
        .get("payload")
        .and_then(|payload| payload.get("headers"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|header| {
            Some((
                header.get("name")?.as_str()?.to_ascii_lowercase(),
                header.get("value")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn header(message: &Value, name: &str) -> Option<String> {
    headers(message)
        .into_iter()
        .filter(|(key, _)| key == name)
        .last()
        .map(|(_, value)| value)
}

fn sender(message: &Value) -> String {
    let raw = header(message, "from").unwrap_or_default();
    let address = raw
        .rsplit_once('<')
        .and_then(|(_, value)| value.split_once('>').map(|(address, _)| address))
        .unwrap_or(raw.as_str())
        .trim();
    address.to_lowercase()
}

fn internal_date(message: &Value) -> i64 {
    message
        .get("internalDate")
        .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
        .unwrap_or(0)
}

fn sent_by_user(messages: &[Value], address: &str) -> bool {
    messages.iter().any(|message| {
        sender(message) == address
            && message
                .get("labelIds")
                .and_then(Value::as_array)
                .is_some_and(|labels| labels.iter().any(|label| label.as_str() == Some("SENT")))
    })
}

pub async fn recent_sent_threads(
    state: &AppState,
    connection: &mut Connection,
    limit: i64,
) -> Result<Vec<Value>, GmailError> {
    let max_results = limit.clamp(1, 50).to_string();
    let listing = gmail_request(
        state,
        connection,
        "threads",
        &[("labelIds", "SENT"), ("maxResults", &max_results)],
    )
    .await?;
    let mut tracked = sqlx::query(
        "SELECT id, thread_id, application_id FROM tracked_gmail_threads WHERE user_id = $1",
    )
    .bind(connection.user_id)
    .fetch_all(
        state
            .require_db()
            .map_err(|_| GmailError::new("Database is unavailable."))?,
    )
    .await
    .map_err(|_| GmailError::new("Could not read tracked Gmail threads."))?
    .into_iter()
    .map(|row| {
        (
            row.get::<String, _>("thread_id"),
            (row.get::<i32, _>("id"), row.get::<i32, _>("application_id")),
        )
    })
    .collect::<std::collections::HashMap<_, _>>();
    let mut results = Vec::new();
    for listed in listing
        .get("threads")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = listed.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
        {
            continue;
        }
        let messages = thread(state, connection, id).await?;
        if !sent_by_user(&messages, &connection.gmail_address) {
            continue;
        }
        let newest = messages
            .iter()
            .max_by_key(|message| internal_date(message))
            .expect("non-empty thread");
        let subject = header(newest, "subject")
            .filter(|subject| !subject.is_empty())
            .unwrap_or_else(|| "(No subject)".to_owned());
        let tracked_row = tracked.remove(id);
        results.push(json!({
            "thread_id": id,
            "subject": subject,
            "last_message_at": internal_date(newest),
            "tracked": tracked_row.is_some(),
            "tracked_id": tracked_row.as_ref().map(|(id, _)| *id),
            "application_id": tracked_row.map(|(_, app)| app),
        }));
    }
    Ok(results)
}

pub async fn track_thread(
    state: &AppState,
    connection: &mut Connection,
    user_id: i32,
    application_id: i64,
    thread_id: &str,
) -> Result<(i32, String, i64), GmailError> {
    let pool = state
        .require_db()
        .map_err(|_| GmailError::new("Database is unavailable."))?;
    let application =
        sqlx::query("SELECT id FROM applications WHERE id::bigint = $1 AND user_id = $2")
            .bind(application_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .map_err(|_| GmailError::new("Could not read application."))?;
    let application_id = application
        .map(|row| row.get::<i32, _>("id"))
        .ok_or_else(|| GmailError::new("Application not found for this account."))?;

    if let Some(row) =
        sqlx::query("SELECT id FROM tracked_gmail_threads WHERE user_id = $1 AND thread_id = $2")
            .bind(user_id)
            .bind(thread_id)
            .fetch_optional(pool)
            .await
            .map_err(|_| GmailError::new("Could not read tracked Gmail thread."))?
    {
        let id: i32 = row.get("id");
        sqlx::query(
            "UPDATE tracked_gmail_threads SET application_id = $3 WHERE id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .bind(application_id)
        .execute(pool)
        .await
        .map_err(|_| GmailError::new("Could not update tracked Gmail thread."))?;
        return Ok((id, thread_id.to_owned(), i64::from(application_id)));
    }

    let messages = thread(state, connection, thread_id).await?;
    if !sent_by_user(&messages, &connection.gmail_address) {
        return Err(GmailError::new(
            "Only a thread containing mail sent from this Gmail account can be tracked.",
        ));
    }
    let last_seen = messages.iter().map(internal_date).max().unwrap_or(0);
    let row = sqlx::query(
        "INSERT INTO tracked_gmail_threads \
         (user_id, application_id, thread_id, last_seen_internal_date) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(user_id)
    .bind(application_id)
    .bind(thread_id)
    .bind(last_seen)
    .fetch_one(pool)
    .await
    .map_err(|_| GmailError::new("Could not save tracked Gmail thread."))?;
    Ok((
        row.get("id"),
        thread_id.to_owned(),
        i64::from(application_id),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fernet_ciphertext_is_compatible_and_rejects_tampering() {
        let settings = crate::state::settings_for_tests();
        let token = encrypt(&settings, "access-token").unwrap();
        assert_eq!(decrypt(&settings, &token).unwrap(), "access-token");

        assert!(token.ends_with('='));
        let mut bytes = URL_SAFE.decode(token).unwrap();
        bytes[30] ^= 1;
        let altered = URL_SAFE.encode(bytes);
        assert_eq!(
            decrypt(&settings, &altered).unwrap_err().to_string(),
            "Stored Gmail credentials cannot be decrypted; check SECRET_KEY."
        );
    }

    #[test]
    fn sent_sender_and_millisecond_date_are_parsed() {
        let message = json!({
            "internalDate": "1760000000000",
            "labelIds": ["SENT"],
            "payload": {"headers": [{"name": "From", "value": "Hiring <Person@Example.com>"}]}
        });
        assert_eq!(internal_date(&message), 1_760_000_000_000);
        assert!(sent_by_user(
            std::slice::from_ref(&message),
            "person@example.com"
        ));
    }
}
