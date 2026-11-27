//! JWT access tokens — exact HS256 behavior of `app/core/security.py` (SPEC_INFRA §1.1).
//!
//! Claims (keys are literal, JSON types matter):
//! * `sub` — user id as a **string**
//! * `ver` — integer `users.token_version` (default 0 when decoding an old token)
//! * `typ` — literal `"access"`
//! * `iat` — issued-at, epoch seconds
//! * `exp` — expiry, epoch seconds (`now + ACCESS_TOKEN_EXPIRE_MINUTES * 60`, 15 min)
//! * `jti` — `uuid4().hex` (32 lowercase hex chars)
//!
//! Decode accepts HS256 only, requires `exp`/`sub`/`typ` (plus a valid signature and a
//! future `exp`) and rejects any `typ != "access"`. `sub` must be a JSON string (PyJWT
//! semantics); `ver` defaults to 0 for tokens that predate the claim.

use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Literal token type for access tokens.
pub const ACCESS_TOKEN_TYPE: &str = "access";
/// Default TTL: `ACCESS_TOKEN_EXPIRE_MINUTES` = 15.
pub const DEFAULT_ACCESS_TOKEN_TTL_SECONDS: i64 = 15 * 60;

/// The exact access-token payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessClaims {
    /// String form of the numeric user id (`str(user.id)`).
    pub sub: String,
    /// `users.token_version`; tokens die when the DB value is bumped.
    #[serde(default)]
    pub ver: i64,
    /// Literal `"access"`.
    pub typ: String,
    /// Epoch seconds.
    #[serde(default)]
    pub iat: i64,
    /// Epoch seconds.
    pub exp: i64,
    /// `uuid4().hex`, 32 lowercase hex chars.
    #[serde(default)]
    pub jti: String,
}

impl AccessClaims {
    /// Parse `sub` as the numeric user id, like Python's `int(sub)`.
    pub fn user_id(&self) -> Option<i64> {
        self.sub.parse::<i64>().ok()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JwtError {
    /// Signature/algorithm/shape/expiry failures from `jsonwebtoken`.
    #[error("invalid access token: {0}")]
    Invalid(#[from] jsonwebtoken::errors::Error),

    /// Valid signature but `typ` is not `"access"`.
    #[error("token type is not \"access\": {0:?}")]
    WrongTokenType(String),

    /// Expired by PyJWT's strict rule (`exp <= now`); this closes the 1-second
    /// difference between PyJWT and jsonwebtoken's default comparison.
    #[error("access token expired")]
    Expired,
}

/// Create an access token at the current time with the default 15-minute TTL.
pub fn create_access_token(
    secret: &str,
    subject: &str,
    token_version: i64,
) -> Result<String, JwtError> {
    create_access_token_with_ttl(
        secret,
        subject,
        token_version,
        DEFAULT_ACCESS_TOKEN_TTL_SECONDS,
    )
}

/// Create an access token with an explicit TTL (seconds).
pub fn create_access_token_with_ttl(
    secret: &str,
    subject: &str,
    token_version: i64,
    ttl_seconds: i64,
) -> Result<String, JwtError> {
    create_access_token_at(
        secret,
        subject,
        token_version,
        ttl_seconds,
        chrono::Utc::now().timestamp(),
    )
}

/// Deterministic variant for tests (and for anyone simulating clock boundaries).
pub fn create_access_token_at(
    secret: &str,
    subject: &str,
    token_version: i64,
    ttl_seconds: i64,
    issued_at_unix: i64,
) -> Result<String, JwtError> {
    let claims = AccessClaims {
        sub: subject.to_string(),
        ver: token_version,
        typ: ACCESS_TOKEN_TYPE.to_string(),
        iat: issued_at_unix,
        exp: issued_at_unix.saturating_add(ttl_seconds),
        jti: Uuid::new_v4().simple().to_string(),
    };

    Ok(encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )?)
}

/// Verify + decode an access token, reproducing PyJWT's `decode_access_token`.
///
/// `decoding_key` is the raw `SECRET_KEY` bytes (no PEM/base64 handling).
pub fn decode_access_token(secret: &str, token: &str) -> Result<AccessClaims, JwtError> {
    let mut validation = Validation::new(Algorithm::HS256);
    // PyJWT default leeway is 0 seconds.
    validation.leeway = 0;
    // PyJWT does not validate an audience unless one is passed in.
    validation.validate_aud = false;
    // PyJWT validates `nbf` when present.
    validation.validate_nbf = true;
    // PyJWT `options={"require": ["exp", "sub", "typ"]}`. jsonwebtoken only tracks
    // spec claims here; `sub` is required, `typ` is enforced by the required
    // (non-`Option`) struct field below, so a token without it fails deserialization.
    validation.required_spec_claims = ["exp", "sub"].iter().map(|s| s.to_string()).collect();

    let data = decode::<AccessClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )?;

    if data.claims.typ != ACCESS_TOKEN_TYPE {
        return Err(JwtError::WrongTokenType(data.claims.typ));
    }

    // PyJWT treats `exp == now` as expired; jsonwebtoken's check is `exp < now`.
    if data.claims.exp <= chrono::Utc::now().timestamp() {
        return Err(JwtError::Expired);
    }

    Ok(data.claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};

    const SECRET: &str = "test-secret-key-for-jwt-roundtrip-0123456789";

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    #[test]
    fn roundtrip_carries_the_exact_claims() {
        let issued_at = now();
        let token =
            create_access_token_at(SECRET, "7", 3, DEFAULT_ACCESS_TOKEN_TTL_SECONDS, issued_at)
                .unwrap();
        let claims = decode_access_token(SECRET, &token).unwrap();

        assert_eq!(claims.sub, "7");
        assert_eq!(claims.ver, 3);
        assert_eq!(claims.typ, "access");
        assert_eq!(claims.iat, issued_at);
        assert_eq!(claims.exp, issued_at + 900);
        assert_eq!(claims.jti.len(), 32);
        assert!(claims
            .jti
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(claims.user_id(), Some(7));
    }

    #[test]
    fn default_ttl_is_fifteen_minutes() {
        let before = now();
        let token = create_access_token(SECRET, "42", 0).unwrap();
        let claims = decode_access_token(SECRET, &token).unwrap();
        let after = now();

        assert_eq!(claims.exp - claims.iat, 900);
        assert!(claims.iat >= before && claims.iat <= after);
        assert!(claims.exp >= before + 900 && claims.exp <= after + 900);
    }

    #[test]
    fn token_without_typ_is_rejected() {
        // Manually sign the old/foreign shape to prove `typ` is mandatory on decode.
        let claims = serde_json::json!({
            "sub": "7",
            "ver": 3,
            "iat": now(),
            "exp": now() + 900,
            "jti": "0123456789abcdef0123456789abcdef",
        });
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .unwrap();

        assert!(matches!(
            decode_access_token(SECRET, &token),
            Err(JwtError::Invalid(_))
        ));
    }

    #[test]
    fn wrong_typ_is_rejected() {
        let claims = serde_json::json!({
            "sub": "7",
            "ver": 3,
            "typ": "refresh",
            "iat": now(),
            "exp": now() + 900,
            "jti": "0123456789abcdef0123456789abcdef",
        });
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .unwrap();

        assert!(matches!(
            decode_access_token(SECRET, &token),
            Err(JwtError::WrongTokenType(_))
        ));
    }

    #[test]
    fn missing_required_claims_are_rejected() {
        for claims in [
            // no exp
            serde_json::json!({"sub": "7", "typ": "access"}),
            // no sub
            serde_json::json!({"typ": "access", "exp": now() + 900}),
            // sub must be a string (PyJWT/jsonwebtoken requirement)
            serde_json::json!({"sub": 7, "typ": "access", "exp": now() + 900}),
        ] {
            let token = encode(
                &Header::new(Algorithm::HS256),
                &claims,
                &EncodingKey::from_secret(SECRET.as_bytes()),
            )
            .unwrap();
            assert!(
                decode_access_token(SECRET, &token).is_err(),
                "accepted {claims}"
            );
        }
    }

    #[test]
    fn expired_and_wrong_algorithm_tokens_are_rejected() {
        let expired = create_access_token_at(SECRET, "7", 0, 900, now() - 1_000).unwrap();
        assert!(matches!(
            decode_access_token(SECRET, &expired),
            Err(JwtError::Invalid(_)) | Err(JwtError::Expired)
        ));

        // Signed with HS384 but the header says so: only HS256 is allowed.
        let claims = AccessClaims {
            sub: "7".into(),
            ver: 0,
            typ: ACCESS_TOKEN_TYPE.into(),
            iat: now(),
            exp: now() + 900,
            jti: Uuid::new_v4().simple().to_string(),
        };
        let hs384 = encode(
            &Header::new(Algorithm::HS384),
            &claims,
            &EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .unwrap();
        assert!(decode_access_token(SECRET, &hs384).is_err());
    }

    #[test]
    fn wrong_secret_is_rejected() {
        let token = create_access_token(SECRET, "7", 0).unwrap();
        assert!(decode_access_token("another-secret", &token).is_err());
        assert!(decode_access_token(SECRET, "garbage").is_err());
    }
}
