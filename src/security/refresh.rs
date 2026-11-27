//! Refresh tokens — `secrets.token_urlsafe(48)` parity (SPEC_INFRA §1.2).
//!
//! * Raw token: 48 random bytes, URL-safe base64 **without padding** → exactly 64 chars.
//!   This raw value is what the cookie carries.
//! * Storage: `sha256(raw).hexdigest()` — lowercase hex, 64 chars. No HMAC pepper; the
//!   DB does an equality lookup on `refresh_tokens.token_hash`.
//!
//! Rotation, family ids and expiry dates are DB concerns owned by the auth layer; this
//! module provides the token/hash primitives plus the expiry helper.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};

use super::constant_time_eq;

/// `secrets.token_urlsafe(48)` source entropy.
pub const REFRESH_TOKEN_BYTES: usize = 48;
/// Resulting raw token length (48 bytes, base64url without padding).
pub const REFRESH_TOKEN_LEN: usize = 64;
/// sha256 hex digest length.
pub const REFRESH_TOKEN_HASH_LEN: usize = 64;

/// Generate a new raw refresh token (`secrets.token_urlsafe(48)`).
pub fn new_refresh_token() -> String {
    let mut bytes = [0u8; REFRESH_TOKEN_BYTES];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Generate `(raw, sha256_hex)` in one call — exactly what a new refresh session stores.
pub fn new_refresh_token_with_hash() -> (String, String) {
    let raw = new_refresh_token();
    let hash = hash_refresh_token(&raw);
    (raw, hash)
}

/// `sha256(raw.encode("utf-8")).hexdigest()` — lowercase hex.
pub fn hash_refresh_token(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

/// Python name for the same operation (`hash_token`).
pub fn hash_token(raw: &str) -> String {
    hash_refresh_token(raw)
}

/// Check a presented raw token against the stored sha256 hex value.
///
/// The API performs a DB equality lookup; this helper exists for unit tests and for
/// in-memory callers. Comparison is constant-time.
pub fn verify_refresh_token(raw: &str, stored_hash: &str) -> bool {
    constant_time_eq(hash_refresh_token(raw).as_bytes(), stored_hash.as_bytes())
}

/// Python `verify_token` alias.
pub fn verify_token(raw: &str, stored_hash: &str) -> bool {
    verify_refresh_token(raw, stored_hash)
}

/// `expires_at = now + REFRESH_TOKEN_DAYS days`.
pub fn refresh_expiry(days: i64, now: DateTime<Utc>) -> DateTime<Utc> {
    now + Duration::days(days)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn tokens_are_64_urlsafe_chars_and_unique() {
        let first = new_refresh_token();
        let second = new_refresh_token();

        assert_eq!(first.len(), 64);
        assert_eq!(second.len(), 64);
        assert_ne!(first, second);
        assert!(first
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert!(!first.contains('='), "token_urlsafe has no padding");
    }

    #[test]
    fn storage_hash_is_lowercase_sha256_hex() {
        let raw = "abc";
        let expected = hex::encode(Sha256::digest(raw.as_bytes()));
        let hash = hash_refresh_token(raw);

        assert_eq!(hash, expected);
        assert_eq!(
            hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(hash.len(), 64);
        assert!(hash
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

        let (raw, stored) = new_refresh_token_with_hash();
        assert_eq!(stored, hash_refresh_token(&raw));
        assert!(verify_refresh_token(&raw, &stored));
        assert!(!verify_refresh_token("other", &stored));
        assert!(!verify_refresh_token(&raw, &stored.to_uppercase()));
        assert_eq!(hash_token(raw.as_str()), stored);
    }

    #[test]
    fn expiry_is_thirty_days_by_default() {
        let now = Utc::now();
        let expiry = refresh_expiry(30, now);
        assert_eq!((expiry - now).num_seconds(), 30 * 24 * 3600);
    }
}
