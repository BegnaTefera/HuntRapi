//! Password hashing — argon2id with **non-default** parameters (SPEC_INFRA §1.3).
//!
//! Python uses argon2-cffi's `PasswordHasher(time_cost=2, memory_cost=19456,
//! parallelism=1)`; hash/salt lengths stay at the defaults (32/16 bytes). The PHC
//! string is therefore:
//!
//! ```text
//! $argon2id$v=19$m=19456,t=2,p=1$<salt_b64(no pad)>$<hash_b64(no pad)>
//! ```
//!
//! Legacy single-user hashes use `scrypt$<salt_hex>$<digest_hex>` with
//! `n=2**14, r=8, p=1` (Python `hashlib.scrypt` default `dklen=64`).
//!
//! Every verify path returns `false` on malformed input — never panic (Python catches
//! `VerifyMismatchError`/`VerificationError`/`InvalidHashError`).

use std::sync::OnceLock;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};

use super::constant_time_eq;

/// argon2 `memory_cost` in KiB (≈19 MiB) — SPEC §1.3.
pub const ARGON2_M_COST: u32 = 19_456;
/// argon2 `time_cost` (two passes) — SPEC §1.3.
pub const ARGON2_T_COST: u32 = 2;
/// argon2 `parallelism` (single lane; Python default of the app is 1) — SPEC §1.3.
pub const ARGON2_P_COST: u32 = 1;
/// argon2-cffi's default `hash_length`.
pub const ARGON2_HASH_LEN: usize = 32;
/// argon2-cffi's default `salt_length` (16 random bytes → 22 B64 chars).
pub const ARGON2_SALT_LEN: usize = 16;

/// Legacy scrypt parameters (`n = 2**14`, `r = 8`, `p = 1`).
pub const SCRYPT_LOG_N: u8 = 14;
pub const SCRYPT_R: u32 = 8;
pub const SCRYPT_P: u32 = 1;

/// Password used to build the lazy dummy hash for timing equalization.
const DUMMY_PASSWORD: &str = "openhunt-dummy-password";

/// PHC segment lengths produced by the parameters above: 16/32 bytes without padding.
const SALT_B64_LEN: usize = 22;
const HASH_B64_LEN: usize = 43;

pub type PasswordHashError = argon2::password_hash::Error;

/// The one argon2 configuration used for hashing (verification reads params from the
/// encoded hash, so old argon2 hashes still verify).
fn argon2_hasher() -> Argon2<'static> {
    let params = Params::new(
        ARGON2_M_COST,
        ARGON2_T_COST,
        ARGON2_P_COST,
        Some(ARGON2_HASH_LEN),
    )
    .expect("SPEC_INFRA §1.3 argon2 parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Hash a password with the current parameters. Random 16-byte salt per call.
///
/// CPU-heavy: use `spawn_blocking` at request call sites.
pub fn hash_password(password: &str) -> Result<String, PasswordHashError> {
    let salt = SaltString::generate(&mut OsRng);
    Ok(argon2_hasher()
        .hash_password(password.as_bytes(), &salt)?
        .to_string())
}

/// Verify a password against either an argon2id PHC string or a legacy `scrypt$…` hash.
///
/// * argon2 verification uses the parameters encoded in the hash (so hashes made with
///   the old 64 MiB defaults still validate).
/// * scrypt compares with a constant-time equality check.
/// * unparseable hash / wrong password → `false` (Python returns `False`).
pub fn verify_password(password: &str, hash: &str) -> bool {
    if hash.starts_with("scrypt$") {
        return verify_scrypt(password, hash);
    }

    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    argon2_hasher()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// SPEC §1.3 rehash policy:
/// * `scrypt$` prefix → rehash
/// * invalid PHC → rehash
/// * algorithm/version/params/hash_len/salt_len differ from the current configuration
///   → rehash (Python `check_needs_rehash`).
pub fn password_needs_rehash(hash: &str) -> bool {
    if hash.starts_with("scrypt$") {
        return true;
    }

    let Ok(parsed) = PasswordHash::new(hash) else {
        return true;
    };

    parsed.algorithm.as_str() != "argon2id"
        || parsed.version != Some(19)
        || parsed.params.get_decimal("m") != Some(ARGON2_M_COST)
        || parsed.params.get_decimal("t") != Some(ARGON2_T_COST)
        || parsed.params.get_decimal("p") != Some(ARGON2_P_COST)
        || parsed.salt.as_ref().map(|salt| salt.as_str().len()) != Some(SALT_B64_LEN)
        || parsed.hash.as_ref().map(|digest| digest.to_string().len()) != Some(HASH_B64_LEN)
}

/// Process-global dummy hash, created lazily once (Python `_dummy_hash`).
pub fn dummy_hash() -> &'static str {
    static DUMMY_HASH: OnceLock<String> = OnceLock::new();
    DUMMY_HASH
        .get_or_init(|| hash_password(DUMMY_PASSWORD).expect("dummy argon2 hash must be generated"))
}

/// Burn one argon2 verification regardless of whether the account exists.
///
/// SPEC §1.3: called for unknown/inactive users and locked accounts so those paths cost
/// the same as a real password check. The result is intentionally discarded.
pub fn burn_password_check(password: &str) {
    let _ = verify_password(password, dummy_hash());
}

/// Legacy scrypt verification: `scrypt$<salt_hex>$<digest_hex>`, n=2^14, r=8, p=1,
/// digest length taken from the stored value (Python's `dklen`).
fn verify_scrypt(password: &str, hash: &str) -> bool {
    let Some(rest) = hash.strip_prefix("scrypt$") else {
        return false;
    };
    let Some((salt_hex, digest_hex)) = rest.split_once('$') else {
        return false;
    };
    if salt_hex.is_empty() || digest_hex.is_empty() || digest_hex.contains('$') {
        return false;
    }

    let (Ok(salt), Ok(expected)) = (hex::decode(salt_hex), hex::decode(digest_hex)) else {
        return false;
    };
    // scrypt's `Params` accepts output lengths 10..=64. Legacy digests are 64 bytes.
    if expected.len() < 10 || expected.len() > 64 {
        return false;
    }

    let Ok(params) = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, expected.len()) else {
        return false;
    };
    let mut actual = vec![0u8; expected.len()];
    if scrypt::scrypt(password.as_bytes(), &salt, &params, &mut actual).is_err() {
        return false;
    }
    constant_time_eq(&actual, &expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// scrypt/argon2 are intentionally expensive; tests run them directly (no async).
    #[test]
    fn argon2_phc_contains_the_exact_parameters() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(
            hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "unexpected PHC prefix: {hash}"
        );

        let parsed = PasswordHash::new(&hash).unwrap();
        assert_eq!(parsed.algorithm.as_str(), "argon2id");
        assert_eq!(parsed.version, Some(19));
        assert_eq!(parsed.params.get_decimal("m"), Some(19_456));
        assert_eq!(parsed.params.get_decimal("t"), Some(2));
        assert_eq!(parsed.params.get_decimal("p"), Some(1));
        assert_eq!(parsed.salt.as_ref().unwrap().as_str().len(), SALT_B64_LEN);
        assert_eq!(
            parsed.hash.as_ref().unwrap().to_string().len(),
            HASH_B64_LEN
        );
    }

    #[test]
    fn hash_verify_roundtrip_and_random_salt() {
        let first = hash_password("s3cret-password").unwrap();
        let second = hash_password("s3cret-password").unwrap();
        assert_ne!(first, second, "each hash must use a fresh random salt");

        assert!(verify_password("s3cret-password", &first));
        assert!(verify_password("s3cret-password", &second));
        assert!(!verify_password("S3cret-password", &first));
        assert!(!verify_password("", &first));
    }

    #[test]
    fn verify_rejects_malformed_hashes_without_panicking() {
        for bad in [
            "",
            "not-a-hash",
            "$argon2id$v=19$m=19456,t=2,p=1$onlysalt",
            "$argon2id$v=19$m=19456,t=2,p=1$$",
            "scrypt$",
            "scrypt$zz$zz",
            "scrypt$00$00",
        ] {
            assert!(!verify_password("password", bad), "accepted {bad:?}");
        }
    }

    #[test]
    fn legacy_scrypt_hashes_verify_and_need_rehash() {
        // Generate the same format Python's single-user era produced.
        let salt = b"0123456789abcdef";
        let mut digest = [0u8; 64];
        let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, digest.len()).unwrap();
        scrypt::scrypt(b"legacy-password", salt, &params, &mut digest).unwrap();
        let hash = format!("scrypt${}${}", hex::encode(salt), hex::encode(digest));

        assert!(verify_password("legacy-password", &hash));
        assert!(!verify_password("wrong-password", &hash));
        assert!(password_needs_rehash(&hash));

        // Unparseable variants are just "wrong password".
        assert!(!verify_password("legacy-password", "scrypt$nothex$aabb"));
        assert!(!verify_password("legacy-password", "scrypt$00$"));
        assert!(!verify_password("legacy-password", "scrypt$aabb$00"));
    }

    #[test]
    fn current_hashes_do_not_need_rehash_but_old_params_do() {
        let hash = hash_password("rehash-me").unwrap();
        assert!(!password_needs_rehash(&hash));

        // Same PHC structure with the old 64 MiB / 3-pass / 4-lane parameters: the
        // textual parameters must trigger a rehash (Python check_needs_rehash).
        let old_params = hash.replacen("m=19456,t=2,p=1", "m=65536,t=3,p=4", 1);
        assert_ne!(old_params, hash);
        assert!(password_needs_rehash(&old_params));

        assert!(password_needs_rehash("garbage"));
        assert!(password_needs_rehash("scrypt$aa$bb"));
    }

    #[test]
    fn burn_password_check_is_stable_and_cached() {
        let dummy = dummy_hash();
        assert!(dummy.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(std::ptr::eq(dummy, dummy_hash()));

        // Unknown-user / locked-account paths call this; it must not panic and must
        // perform a real verification (correct password for the dummy is irrelevant).
        burn_password_check("whatever-the-attacker-sent");
        burn_password_check("");
    }
}
