//! Security primitives — exact ports of the Python `app/core/security.py`,
//! `app/core/refresh_tokens.py`, `app/core/crypto.py` and the lockout rules in
//! `app/routes/auth.py` (SPEC_INFRA §1).
//!
//! Modules:
//! * [`password`] — argon2id (m=19456, t=2, p=1) + legacy scrypt verify/rehash.
//! * [`jwt`] — HS256 access tokens with the exact claim set.
//! * [`refresh`] — 48-byte URL-safe refresh tokens, stored as sha256 hex.
//! * [`fernet`] — pure-Rust Fernet (AES-128-CBC + HMAC-SHA256) keyed from `SECRET_KEY`.
//! * [`lockout`] — 5 failures / 15 min state machine (state lives in `users` columns).
//!
//! CPU note (SPEC_INFRA §10.2): argon2 verification is CPU-bound for ~19 MiB × 2
//! passes. Call it from `tokio::task::spawn_blocking` and serialize concurrent password
//! checks; do **not** widen concurrency per request.

pub mod auth;
pub mod fernet;
pub mod jwt;
pub mod lockout;
pub mod password;
pub mod refresh;

pub use auth::current_user;
#[allow(unused_imports)]
pub use fernet::{Fernet, FernetError};
#[allow(unused_imports)]
pub use jwt::{
    create_access_token, decode_access_token, AccessClaims, JwtError, ACCESS_TOKEN_TYPE,
};
#[allow(unused_imports)]
pub use lockout::{
    apply_failed_login, is_locked, on_login_success, LockoutState, GENERIC_LOGIN_ERROR,
};
#[allow(unused_imports)]
pub use password::{
    burn_password_check, hash_password, password_needs_rehash, verify_password, ARGON2_M_COST,
    ARGON2_P_COST, ARGON2_T_COST,
};
#[allow(unused_imports)]
pub use refresh::{
    hash_refresh_token, hash_token, new_refresh_token, new_refresh_token_with_hash,
    verify_refresh_token, verify_token, REFRESH_TOKEN_BYTES,
};

/// Constant-time byte comparison (mirrors `hmac.compare_digest` semantics).
///
/// The length check early-returns; Python's `compare_digest` also leaks length. The
/// loop uses a single accumulated XOR so it does not branch on content.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}
