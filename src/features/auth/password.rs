//! Password hashing, verification, and constant-time comparison for UI authentication.

use aes_gcm::aead::{AeadCore, OsRng};
use aes_gcm::Aes256Gcm;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use base64::Engine;
use sha2::{Digest, Sha256};

const PBKDF2_SCHEME: &str = "pbkdf2_sha256";
const DEFAULT_PBKDF2_ITERATIONS: u32 = 600_000;
const MIN_PBKDF2_ITERATIONS: u32 = 10_000;
const MAX_PBKDF2_ITERATIONS: u32 = 1_000_000;
const SALT_LEN: usize = 16;
const DERIVED_KEY_LEN: usize = 32;

/// Generates `SALT_LEN` cryptographically random bytes using OS entropy.
fn generate_random_16() -> [u8; SALT_LEN] {
    let n1 = Aes256Gcm::generate_nonce(&mut OsRng);
    let n2 = Aes256Gcm::generate_nonce(&mut OsRng);
    // Every byte comes from OS entropy (12 bytes from n1, 4 from n2); no fixed initializer.
    std::array::from_fn(|i| if i < 12 { n1[i] } else { n2[i - 12] })
}

/// Generates a 256-bit cryptographically random URL-safe token.
pub fn generate_random_token() -> String {
    let n1 = Aes256Gcm::generate_nonce(&mut OsRng);
    let n2 = Aes256Gcm::generate_nonce(&mut OsRng);
    let n3 = Aes256Gcm::generate_nonce(&mut OsRng);
    let mut bytes = [0u8; 32];
    bytes[..12].copy_from_slice(n1.as_slice());
    bytes[12..24].copy_from_slice(n2.as_slice());
    bytes[24..32].copy_from_slice(&n3.as_slice()[..8]);
    BASE64_URL.encode(bytes)
}

/// Returns a lowercase hex SHA-256 digest of `input`.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Computes RFC 2104 HMAC-SHA256.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let mut hasher = Sha256::new();
        hasher.update(key);
        let hashed = hasher.finalize();
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Computes PBKDF2-HMAC-SHA256 (32-byte single block, DKLen = 32).
fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; DERIVED_KEY_LEN] {
    // RFC 2104 normalizes keys > 64 bytes to their 32-byte SHA-256 digest once per derivation
    // so long passwords are not rehashed on every PBKDF2 iteration.
    let hashed_key;
    let key: &[u8] = if password.len() > 64 {
        hashed_key = Sha256::digest(password);
        &hashed_key
    } else {
        password
    };

    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());

    let mut u = hmac_sha256(key, &salt_block);
    let mut result = u;
    for _ in 1..iterations {
        u = hmac_sha256(key, &u);
        for (acc, byte) in result.iter_mut().zip(u.iter()) {
            *acc ^= *byte;
        }
    }
    result
}

/// Constant-time byte slice equality comparison.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Hashes a plaintext password using PBKDF2-HMAC-SHA256 with a fresh 16-byte CSPRNG salt.
pub fn hash_password(password: &str) -> String {
    let salt = generate_random_16();
    let derived = pbkdf2_hmac_sha256(password.as_bytes(), &salt, DEFAULT_PBKDF2_ITERATIONS);
    format!(
        "{PBKDF2_SCHEME}${DEFAULT_PBKDF2_ITERATIONS}${}${}",
        BASE64_URL.encode(salt),
        BASE64_URL.encode(derived)
    )
}

fn parse_password_hash(encoded: &str) -> Option<(u32, Vec<u8>, Vec<u8>)> {
    let parts: Vec<&str> = encoded.trim().split('$').collect();
    if parts.len() != 4 || parts[0] != PBKDF2_SCHEME {
        return None;
    }
    let iterations = parts[1].parse::<u32>().ok()?;
    if !(MIN_PBKDF2_ITERATIONS..=MAX_PBKDF2_ITERATIONS).contains(&iterations) {
        return None;
    }
    let salt = BASE64_URL.decode(parts[2]).ok()?;
    let expected = BASE64_URL.decode(parts[3]).ok()?;
    if salt.len() < 8 || expected.len() != DERIVED_KEY_LEN {
        return None;
    }
    Some((iterations, salt, expected))
}

/// Validates whether a stored password verifier string has a well-formed PBKDF2-HMAC-SHA256 structure.
pub fn is_valid_password_hash(encoded: &str) -> bool {
    parse_password_hash(encoded).is_some()
}

/// Verifies a plaintext password against a stored `pbkdf2_sha256$...` hash string.
pub fn verify_password(password: &str, encoded: &str) -> bool {
    let Some((iterations, salt, expected)) = parse_password_hash(encoded) else {
        return false;
    };
    let derived = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
    constant_time_eq(&derived, &expected)
}

pub const MAX_ENV_PASSWORD_BYTES: usize = 1024;

/// Derives a salted password verifier from environment inputs, rejecting oversized secrets.
pub fn derive_env_password_hash(env_hash: &str, env_pw: &str) -> std::io::Result<String> {
    if !env_hash.trim().is_empty() {
        return Ok(env_hash.to_string());
    }
    if env_pw.len() > MAX_ENV_PASSWORD_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("GW_UI_PASSWORD exceeds maximum length of {MAX_ENV_PASSWORD_BYTES} bytes"),
        ));
    }
    if env_pw.is_empty() {
        Ok(String::new())
    } else {
        Ok(hash_password(env_pw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_env_password_hash_rejects_oversized_plaintext() {
        let oversized = "a".repeat(MAX_ENV_PASSWORD_BYTES + 1);
        assert!(derive_env_password_hash("", &oversized).is_err());
        assert_eq!(
            derive_env_password_hash("pbkdf2_sha256$600000$x$y", &oversized).unwrap(),
            "pbkdf2_sha256$600000$x$y"
        );
        assert!(derive_env_password_hash("", "").unwrap().is_empty());
    }

    #[test]
    fn password_hash_and_verify_roundtrip() {
        let hash = hash_password("correct-horse-battery-staple");
        assert!(hash.starts_with("pbkdf2_sha256$600000$"));
        assert!(verify_password("correct-horse-battery-staple", &hash));
        assert!(!verify_password("wrong-password", &hash));
        assert!(!verify_password("", &hash));
    }

    #[test]
    fn password_hashes_use_unique_salts() {
        let h1 = hash_password("same-password");
        let h2 = hash_password("same-password");
        assert_ne!(h1, h2);
        assert!(verify_password("same-password", &h1));
        assert!(verify_password("same-password", &h2));
    }

    #[test]
    fn malformed_hashes_fail_closed() {
        assert!(!verify_password("secret", ""));
        assert!(!verify_password("secret", "plaintext"));
        assert!(!verify_password("secret", "pbkdf2_sha256$10$abc$def"));
        assert!(!verify_password("secret", "pbkdf2_sha256$50000$!bad$def"));
    }

    #[test]
    fn long_password_matches_rfc_normalization_and_roundtrips() {
        let long_pw = "x".repeat(200);
        let hash = hash_password(&long_pw);
        assert!(verify_password(&long_pw, &hash));
        assert!(!verify_password(&"x".repeat(199), &hash));
    }

    #[test]
    fn pbkdf2_hmac_sha256_matches_known_answer_vectors() {
        fn to_hex(bytes: &[u8]) -> String {
            let mut out = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                use std::fmt::Write as _;
                let _ = write!(out, "{b:02x}");
            }
            out
        }

        // Widely published community PBKDF2-HMAC-SHA256 vectors for ("password", "salt") with
        // c = 1, 2, 4096 and a 32-byte output (the SHA-256 analogue of RFC 6070's SHA-1 cases;
        // they are NOT the RFC 7914 §11 vectors), plus an independently generated >64-byte key vector.
        let vectors: &[(&[u8], &[u8], u32, &str)] = &[
            (
                b"password",
                b"salt",
                1,
                "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
            ),
            (
                b"password",
                b"salt",
                2,
                "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
            ),
            (
                b"password",
                b"salt",
                4096,
                "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
            ),
            (
                b"passwordPASSWORDpassword",
                b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
                4096,
                "348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1",
            ),
            (
                &[b'P'; 100],
                b"long-key-salt-vector",
                100,
                "f7fd256a231907060e50cdbdc45cf9e9ecfbe67a0947e55ef660b9e78535d970",
            ),
        ];

        for (password, salt, iterations, expected_hex) in vectors {
            let dk = pbkdf2_hmac_sha256(password, salt, *iterations);
            assert_eq!(
                to_hex(&dk),
                *expected_hex,
                "KAT mismatch for iterations={iterations}, pw_len={}",
                password.len()
            );
        }
    }

    #[test]
    fn random_token_is_unique_and_non_empty() {
        let t1 = generate_random_token();
        let t2 = generate_random_token();
        assert!(t1.len() >= 40);
        assert_ne!(t1, t2);
    }
}
