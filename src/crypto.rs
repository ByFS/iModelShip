//! AES-256-GCM encryption for the source-node credential at rest.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// Derive a 32-byte AES key from the `IMS_SECRET` string.
///
/// Falls back to a deterministic (but non-secret) development key when the
/// secret is unset. Production must set `IMS_SECRET` so credentials decrypt
/// consistently across restarts and are actually protected.
pub fn key_bytes(secret: Option<&str>) -> [u8; 32] {
    let mut h = Sha256::new();
    match secret {
        Some(s) if !s.is_empty() => h.update(s.as_bytes()),
        _ => h.update(b"iModelShip-development-fallback-key"),
    };
    let digest = h.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// Encrypt `plaintext`, returning `nonce || ciphertext`.
pub fn encrypt(plaintext: &[u8], secret: Option<&str>) -> Vec<u8> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes(secret)));
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext)
        .expect("aes-gcm encrypt cannot fail");
    let mut out = Vec::with_capacity(12 + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

/// Decrypt `nonce || ciphertext` produced by [`encrypt`]. Returns `None` on
/// any failure (wrong key, truncated/corrupted data).
pub fn decrypt(data: &[u8], secret: Option<&str>) -> Option<Vec<u8>> {
    if data.len() < 12 {
        return None;
    }
    let (nonce, ct) = data.split_at(12);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes(secret)));
    cipher.decrypt(Nonce::from_slice(nonce), ct).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_with_secret() {
        let ct = encrypt(b"hunter2", Some("s3cret"));
        assert_ne!(&ct[..], b"hunter2");
        assert_eq!(decrypt(&ct, Some("s3cret")), Some(b"hunter2".to_vec()));
    }

    #[test]
    fn wrong_key_fails() {
        let ct = encrypt(b"hunter2", Some("one"));
        assert_eq!(decrypt(&ct, Some("two")), None);
    }

    #[test]
    fn fallback_key_is_stable() {
        let ct = encrypt(b"x", None);
        assert_eq!(decrypt(&ct, None), Some(b"x".to_vec()));
    }

    #[test]
    fn truncated_data_fails() {
        assert_eq!(decrypt(&[1, 2, 3], Some("k")), None);
    }
}
