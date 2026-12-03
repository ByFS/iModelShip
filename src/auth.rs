//! Password hashing and session-cookie plumbing for the built-in user store.

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};

/// Hash a plaintext password with Argon2id using an automatically generated
/// random salt. The returned string is the PHC-encoded `$argon2id$...` hash.
pub fn hash_password(pw: &str) -> String {
    Argon2::default()
        .hash_password(pw.as_bytes())
        .expect("argon2 hashing cannot fail for valid inputs")
        .to_string()
}

/// Verify a plaintext password against a PHC-encoded Argon2id hash.
pub fn verify_password(pw: &str, hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(pw.as_bytes(), &parsed)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify_roundtrip() {
        let h = hash_password("s3cret");
        assert!(h.starts_with("$argon2"));
        assert!(verify_password("s3cret", &h));
        assert!(!verify_password("wrong", &h));
    }

    #[test]
    fn hashes_are_salted_and_unique() {
        let a = hash_password("same");
        let b = hash_password("same");
        assert_ne!(a, b, "identical passwords must produce different hashes");
    }
}
