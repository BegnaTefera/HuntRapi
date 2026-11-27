//! Pure-Rust Fernet — byte-compatible with Python `cryptography.fernet` (SPEC_INFRA §1.5).
//!
//! Key derivation (Python):
//! ```python
//! key = base64.urlsafe_b64encode(hashlib.sha256(SECRET_KEY.encode()).digest())
//! f = Fernet(key)
//! ```
//! `Fernet` splits that 32-byte value into `signing_key = key[:16]` and
//! `encryption_key = key[16:]`.
//!
//! Token layout (URL-safe base64 **with** padding):
//! ```text
//! 0x80 || timestamp:u64-be || IV:16 || AES-128-CBC(PKCS7, plaintext) || HMAC-SHA256(signing_key, above)
//! ```
//! Decryption ignores the timestamp (Python is constructed with `ttl=None`), verifies
//! the HMAC in constant time, then decrypts/unpads.
//!
//! The `fernet` crate is deliberately not used: it links OpenSSL, which the Render image
//! must not require. Everything here is RustCrypto (`aes`, `cbc`, `hmac`, `sha2`).
//!
//! Error text: Gmail callers surface decryption failures verbatim, so the `Display`
//! string is exactly the Python message from SPEC_INFRA §1.5.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type HmacSha256 = Hmac<Sha256>;

/// Fernet version byte.
const FERNET_VERSION: u8 = 0x80;
const TIMESTAMP_LEN: usize = 8;
const IV_LEN: usize = 16;
const HMAC_LEN: usize = 32;
const AES_BLOCK_LEN: usize = 16;
const MIN_TOKEN_BYTES: usize = 1 + TIMESTAMP_LEN + IV_LEN + AES_BLOCK_LEN + HMAC_LEN;

/// Exact user-facing decryption failure (SPEC_INFRA §1.5, surfaced by Gmail services).
pub const FERNET_DECRYPT_ERROR: &str =
    "Stored Gmail credentials cannot be decrypted; check SECRET_KEY.";

/// Any malformed/tampered/wrong-key token. `Display` is the verbatim API message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Stored Gmail credentials cannot be decrypted; check SECRET_KEY.")]
pub struct FernetError;

/// A Fernet instance derived from `SECRET_KEY`.
#[derive(Clone)]
pub struct Fernet {
    signing_key: [u8; 16],
    encryption_key: [u8; 16],
}

impl Fernet {
    /// Derive the Fernet keys from `SECRET_KEY` (sha256, first/second 16 bytes).
    pub fn new(secret_key: &str) -> Self {
        Self::from_raw_key(derive_raw_key(secret_key))
    }

    /// Use an existing 32-byte Fernet key (signing half || encryption half).
    ///
    /// This is the exact split Python's `Fernet(base64.urlsafe_b64encode(raw))` does; it
    /// exists for interop tests and for callers that already hold the raw key.
    pub fn from_raw_key(raw_key: [u8; 32]) -> Self {
        let mut signing_key = [0u8; 16];
        let mut encryption_key = [0u8; 16];
        signing_key.copy_from_slice(&raw_key[..16]);
        encryption_key.copy_from_slice(&raw_key[16..]);
        Self {
            signing_key,
            encryption_key,
        }
    }

    /// Encrypt UTF-8 text, returning a URL-safe base64 Fernet token.
    pub fn encrypt(&self, plaintext: &str) -> String {
        self.encrypt_bytes(plaintext.as_bytes())
    }

    /// Encrypt arbitrary bytes, returning a URL-safe base64 Fernet token.
    pub fn encrypt_bytes(&self, plaintext: &[u8]) -> String {
        let mut iv = [0u8; IV_LEN];
        OsRng.fill_bytes(&mut iv);

        let ciphertext = Aes128CbcEnc::new((&self.encryption_key).into(), (&iv).into())
            .encrypt_padded_vec_mut::<Pkcs7>(plaintext);

        let mut token = Vec::with_capacity(MIN_TOKEN_BYTES + ciphertext.len());
        token.push(FERNET_VERSION);
        token.extend_from_slice(&unix_now().to_be_bytes());
        token.extend_from_slice(&iv);
        token.extend_from_slice(&ciphertext);

        let mut mac =
            HmacSha256::new_from_slice(&self.signing_key).expect("HMAC accepts any key length");
        mac.update(&token);
        token.extend_from_slice(&mac.finalize().into_bytes());

        URL_SAFE.encode(token)
    }

    /// Decrypt a token back to UTF-8 text.
    pub fn decrypt(&self, token: &str) -> Result<String, FernetError> {
        let bytes = self.decrypt_bytes(token)?;
        String::from_utf8(bytes).map_err(|_| FernetError)
    }

    /// Decrypt a token back to raw bytes.
    ///
    /// Failure modes all collapse to [`FernetError`]: bad base64, short token, wrong
    /// version byte, HMAC mismatch (constant-time), AES/PKCS7 failure, non-UTF-8 (for
    /// [`decrypt`](Self::decrypt)).
    pub fn decrypt_bytes(&self, token: &str) -> Result<Vec<u8>, FernetError> {
        // Python's Fernet emits padded URL-safe base64; require exactly that.
        let bytes = URL_SAFE.decode(token).map_err(|_| FernetError)?;

        if bytes.len() < MIN_TOKEN_BYTES {
            return Err(FernetError);
        }
        if bytes[0] != FERNET_VERSION {
            return Err(FernetError);
        }

        let (message, tag) = bytes.split_at(bytes.len() - HMAC_LEN);
        let mut mac =
            HmacSha256::new_from_slice(&self.signing_key).expect("HMAC accepts any key length");
        mac.update(message);
        // Constant-time comparison.
        mac.verify_slice(tag).map_err(|_| FernetError)?;

        let iv_start = 1 + TIMESTAMP_LEN;
        let ciphertext_start = iv_start + IV_LEN;
        let mut iv = [0u8; IV_LEN];
        iv.copy_from_slice(&message[iv_start..ciphertext_start]);
        let ciphertext = &message[ciphertext_start..];

        // The timestamp at message[1..9] is intentionally ignored: Python's
        // `Fernet(ttl=None)` never expires tokens.

        if ciphertext.is_empty() || ciphertext.len() % AES_BLOCK_LEN != 0 {
            return Err(FernetError);
        }

        Aes128CbcDec::new((&self.encryption_key).into(), (&iv).into())
            .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
            .map_err(|_| FernetError)
    }
}

/// `sha256(SECRET_KEY.as_bytes())` — the 32-byte Fernet key before base64.
pub fn derive_raw_key(secret_key: &str) -> [u8; 32] {
    let digest = Sha256::digest(secret_key.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// Python-parity one-shot helper: encrypt with `SECRET_KEY`.
pub fn encrypt(secret_key: &str, plaintext: &str) -> String {
    Fernet::new(secret_key).encrypt(plaintext)
}

/// Python-parity one-shot helper: decrypt with `SECRET_KEY`.
pub fn decrypt(secret_key: &str, token: &str) -> Result<String, FernetError> {
    Fernet::new(secret_key).decrypt(token)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    const SECRET: &str = "unit-test-secret-key-material-0123456789";

    #[test]
    fn key_derivation_matches_python_fernet_split() {
        let raw = derive_raw_key(SECRET);
        let digest = Sha256::digest(SECRET.as_bytes());
        assert_eq!(&raw[..], &digest[..]);

        let f = Fernet::new(SECRET);
        assert_eq!(&f.signing_key[..], &digest[..16]);
        assert_eq!(&f.encryption_key[..], &digest[16..]);

        // base64(urlsafe, padded) of the raw key is 44 chars — what Python feeds Fernet.
        let encoded = URL_SAFE.encode(raw);
        assert_eq!(encoded.len(), 44);
        assert_eq!(URL_SAFE.decode(encoded).unwrap(), raw);
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let f = Fernet::new(SECRET);
        for plaintext in ["", "hello", "line one\nline two", "ünïcode ✓"] {
            let token = f.encrypt(plaintext);
            assert_ne!(token, plaintext);
            assert_eq!(f.decrypt(&token).unwrap(), plaintext);
        }

        // One-shot helpers.
        let token = encrypt(SECRET, "gmail-access-token");
        assert_eq!(decrypt(SECRET, &token).unwrap(), "gmail-access-token");
    }

    #[test]
    fn two_encryptions_of_the_same_input_differ() {
        let f = Fernet::new(SECRET);
        let first = f.encrypt("same input");
        let second = f.encrypt("same input");
        assert_ne!(first, second, "random IV must change the ciphertext");
        assert_eq!(f.decrypt(&first).unwrap(), "same input");
        assert_eq!(f.decrypt(&second).unwrap(), "same input");
    }

    #[test]
    fn tampering_with_the_ciphertext_is_rejected() {
        let f = Fernet::new(SECRET);
        let token = f.encrypt("sensitive");
        let mut bytes = URL_SAFE.decode(&token).unwrap();

        // Flip one ciphertext byte (first ciphertext block, after version+ts+IV).
        let index = 1 + TIMESTAMP_LEN + IV_LEN;
        bytes[index] ^= 0x01;
        let tampered = URL_SAFE.encode(&bytes);
        assert_eq!(f.decrypt(&tampered), Err(FernetError));

        // Flipping the HMAC itself is also rejected.
        let last = bytes.len() - 1;
        bytes[index] ^= 0x01;
        bytes[last] ^= 0x01;
        assert_eq!(f.decrypt(&URL_SAFE.encode(&bytes)), Err(FernetError));
    }

    #[test]
    fn wrong_version_byte_is_rejected() {
        let f = Fernet::new(SECRET);
        let token = f.encrypt("plaintext");
        let mut bytes = URL_SAFE.decode(&token).unwrap();
        bytes[0] = 0x81;
        assert_eq!(f.decrypt(&URL_SAFE.encode(&bytes)), Err(FernetError));
    }

    #[test]
    fn wrong_secret_and_malformed_tokens_are_rejected() {
        let token = encrypt(SECRET, "secret text");
        assert_eq!(decrypt("different-secret", &token), Err(FernetError));

        for bad in [
            "",
            "not base64!!",
            "gAAAAA",
            // Valid base64 but shorter than version+timestamp+IV+block+HMAC.
            &URL_SAFE.encode([0u8; 32]),
        ] {
            assert_eq!(Fernet::new(SECRET).decrypt(bad), Err(FernetError));
        }
    }

    #[test]
    fn decrypt_error_message_is_verbatim() {
        assert_eq!(
            FernetError.to_string(),
            "Stored Gmail credentials cannot be decrypted; check SECRET_KEY."
        );
        assert_eq!(FERNET_DECRYPT_ERROR, FernetError.to_string());
    }

    /// Cross-implementation vector from the Fernet spec test suite: this token was
    /// produced by Python's `cryptography.fernet.Fernet` with the given 32-byte key.
    /// Its timestamp is in 1985; decryption must still succeed (ttl=None semantics).
    #[test]
    fn decrypts_python_cryptography_test_vector() {
        let key = URL_SAFE
            .decode("cw_0x689RpI-jtRR7oE8h_eQsKImvJapLeSbXpwF4e4=")
            .unwrap();
        let mut raw = [0u8; 32];
        raw.copy_from_slice(&key);

        let f = Fernet::from_raw_key(raw);
        let token = "gAAAAAAdwJ6wAAECAwQFBgcICQoLDA0ODy021cpGVWKZ_eEwCGM4BLLF_5CV9dOPmrhuVUPgJobwOz7JcbmrR64jVmpU4IwqDA==";
        assert_eq!(f.decrypt(token).unwrap(), "hello");
    }
}
