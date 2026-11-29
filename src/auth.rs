use anyhow::{Result, anyhow};
use argon2::{
    Algorithm, Argon2, Params, Version,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;

pub const MAX_PASSWORD_BYTES: usize = 1024;
pub const MIN_PASSWORD_CHARS: usize = 12;
pub const USERNAME_REQUIREMENTS: &str =
    "Username must be 1 to 64 ASCII letters, digits, periods, underscores, or hyphens.";
pub type Token = [u8; 32];

/// Returns the lowercase ASCII form of a username without trimming it.
///
/// Returns `None` unless the input is 1 to 64 bytes long and contains only ASCII
/// letters, digits, periods, underscores, or hyphens.
pub fn normalize_username(username: &str) -> Option<String> {
    if username.is_empty()
        || username.len() > 64
        || !username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return None;
    }
    Some(username.to_ascii_lowercase())
}

/// Checks the password policy shared by registration and CLI account creation.
pub fn validate_new_password(password: &str) -> std::result::Result<(), String> {
    if password.len() <= MAX_PASSWORD_BYTES && password.chars().count() >= MIN_PASSWORD_CHARS {
        Ok(())
    } else {
        Err(format!(
            "Password must be at least {MIN_PASSWORD_CHARS} characters and at most {MAX_PASSWORD_BYTES} bytes."
        ))
    }
}

/// Inserts an account with a normalized username and a password hash.
///
/// A username conflict returns `false`, including when a different replica
/// wins a concurrent insert. All other database failures propagate.
pub async fn insert_user(pool: &PgPool, username: &str, hash: &str) -> Result<bool> {
    let result = sqlx::query(
        "INSERT INTO users (username, password_hash) VALUES ($1, $2)
         ON CONFLICT (username) DO NOTHING",
    )
    .bind(username)
    .bind(hash)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Constructs an unkeyed Argon2id v1.3 instance with the library's default parameters.
fn argon2() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::DEFAULT)
}

/// Hashes raw password bytes with Argon2id and a fresh 16-byte random salt.
///
/// Callers enforce the application's password length policy. On success, the
/// returned PHC string includes the algorithm, parameters, salt, and hash.
///
/// # Errors
///
/// Returns an error if randomness, salt encoding, or hashing fails.
pub fn hash_password(password: &[u8]) -> Result<String> {
    let salt = SaltString::encode_b64(&random_token()?[..16])
        .map_err(|error| anyhow!("encoding password salt: {error}"))?;
    argon2()
        .hash_password(password, &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| anyhow!("hashing password: {error}"))
}

/// Checks raw password bytes against a stored PHC string using its encoded
/// Argon2 algorithm and parameters.
///
/// Callers enforce the application's input length limit. Returns `Ok(true)` for
/// a match and `Ok(false)` for a password mismatch.
///
/// # Errors
///
/// Returns an error if the stored string cannot be parsed or verification fails
/// for a reason other than a password mismatch.
pub fn verify_password(password: &[u8], hash: &str) -> Result<bool> {
    let hash = PasswordHash::new(hash)
        .map_err(|error| anyhow!("parsing stored password hash: {error}"))?;
    match argon2().verify_password(password, &hash) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(error) => Err(anyhow!("verifying password: {error}")),
    }
}

/// Returns a fresh 32-byte token filled by the operating system's secure RNG.
///
/// # Errors
///
/// Returns an error if the RNG cannot fill the token.
pub fn random_token() -> Result<Token> {
    let mut token = [0; 32];
    OsRng.try_fill_bytes(&mut token)?;
    Ok(token)
}

/// Encodes a 32-byte token as exactly 43 URL-safe Base64 characters without padding.
pub fn encode_token(token: &Token) -> String {
    URL_SAFE_NO_PAD.encode(token)
}

/// Decodes a 43-byte unpadded, URL-safe Base64 token into exactly 32 bytes.
///
/// Returns `None` for invalid encodings or lengths, without trimming the input.
pub fn decode_token(encoded: &str) -> Option<Token> {
    if encoded.len() != 43 {
        return None;
    }
    let mut token = [0; 32];
    let len = URL_SAFE_NO_PAD.decode_slice(encoded, &mut token).ok()?;
    (len == token.len()).then_some(token)
}

/// Returns the 32-byte SHA-256 digest of the raw token, used as the session
/// lookup key instead of the bearer token itself.
pub fn token_hash(token: &Token) -> Token {
    Sha256::digest(token).into()
}

/// Returns whether `submitted` decodes to the same 32 bytes as `expected`.
///
/// Malformed submissions and wrong-length expected values return `false`.
/// The comparison of equal-length decoded bytes is constant-time.
pub fn csrf_matches(expected: &[u8], submitted: &str) -> bool {
    decode_token(submitted).is_some_and(|token| bool::from(expected.ct_eq(&token)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that token encoding round-trips and CSRF comparison rejects a
    /// different token and malformed input.
    #[test]
    fn token_codec_and_csrf_match() {
        let token = [7; 32];
        let encoded = encode_token(&token);
        assert_eq!(decode_token(&encoded), Some(token));
        assert!(csrf_matches(&token, &encoded));
        assert!(!csrf_matches(&[8; 32], &encoded));
        assert!(!csrf_matches(&token, "malformed"));
    }

    /// Checks that Argon2id hashes of the same password differ and that
    /// verification accepts the correct password and rejects a wrong one.
    #[test]
    fn password_hash_is_salted_argon2id() {
        let password = b"an example password";
        let hash = hash_password(password).unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert_ne!(hash, hash_password(password).unwrap());
        assert!(verify_password(password, &hash).unwrap());
        assert!(!verify_password(b"wrong password", &hash).unwrap());
    }
}
