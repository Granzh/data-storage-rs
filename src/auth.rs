use anyhow::{Result, anyhow};
use argon2::{
    Algorithm, Argon2, Params, Version,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const MAX_PASSWORD_BYTES: usize = 1024;
pub type Token = [u8; 32];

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

fn argon2() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::DEFAULT)
}

pub fn hash_password(password: &[u8]) -> Result<String> {
    let salt = SaltString::encode_b64(&random_token()?[..16])
        .map_err(|error| anyhow!("encoding password salt: {error}"))?;
    argon2()
        .hash_password(password, &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| anyhow!("hashing password: {error}"))
}

pub fn verify_password(password: &[u8], hash: &str) -> Result<bool> {
    let hash = PasswordHash::new(hash)
        .map_err(|error| anyhow!("parsing stored password hash: {error}"))?;
    match argon2().verify_password(password, &hash) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(error) => Err(anyhow!("verifying password: {error}")),
    }
}

pub fn random_token() -> Result<Token> {
    let mut token = [0; 32];
    OsRng.try_fill_bytes(&mut token)?;
    Ok(token)
}

pub fn encode_token(token: &Token) -> String {
    URL_SAFE_NO_PAD.encode(token)
}

pub fn decode_token(encoded: &str) -> Option<Token> {
    if encoded.len() != 43 {
        return None;
    }
    let mut token = [0; 32];
    let len = URL_SAFE_NO_PAD.decode_slice(encoded, &mut token).ok()?;
    (len == token.len()).then_some(token)
}

pub fn token_hash(token: &Token) -> Token {
    Sha256::digest(token).into()
}

pub fn csrf_matches(expected: &[u8], submitted: &str) -> bool {
    decode_token(submitted).is_some_and(|token| bool::from(expected.ct_eq(&token)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_codec_and_csrf_match() {
        let token = [7; 32];
        let encoded = encode_token(&token);
        assert_eq!(decode_token(&encoded), Some(token));
        assert!(csrf_matches(&token, &encoded));
        assert!(!csrf_matches(&[8; 32], &encoded));
        assert!(!csrf_matches(&token, "malformed"));
    }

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
