//! Client-side encryption primitives for pool data.
//!
//! Atrium roots stay plaintext; chunks written to the pool are encrypted with a
//! per-user data key. The data key is never stored in the clear: it is wrapped
//! with a KEK derived from the user's encryption passphrase.
//!
//! Layout of an encrypted chunk: `nonce (12 bytes) || AES-256-GCM ciphertext`.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use pbkdf2::pbkdf2_hmac;
use sha2::{Digest, Sha256};

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const SALT_LEN: usize = 16;
/// Iterations used for the KEK derivation (PBKDF2-HMAC-SHA256).
pub const DEFAULT_ITERATIONS: u32 = 600_000;

/// Derive the restic repository password from a user's data key.
///
/// The password never leaves the client/control plane; `rustic` turns it into
/// an scrypt-wrapped repository key. Scope by owner so two users can never
/// derive the same repository password even if key material were reused.
pub fn repo_password(data_key: &[u8], owner: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"atrium-repo-password-v1");
    hasher.update(data_key);
    hasher.update(owner.trim().as_bytes());
    hex::encode(hasher.finalize())
}

pub fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    if getrandom::getrandom(&mut buf).is_err() {
        // Extremely unlikely; still better than returning zeros silently.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos().to_le_bytes())
            .unwrap_or([0u8; 16]);
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte = seed[i % seed.len()] ^ (i as u8);
        }
    }
    buf
}

pub fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn unb64(value: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(value.trim())
        .context("invalid base64 value")
}

/// Derive a key-encryption key from the passphrase.
pub fn derive_kek(passphrase: &str, salt: &[u8], iterations: u32) -> [u8; KEY_LEN] {
    let mut out = [0u8; KEY_LEN];
    pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, iterations.max(1), &mut out);
    out
}

fn cipher(key: &[u8; KEY_LEN]) -> Aes256Gcm {
    Aes256Gcm::new_from_slice(key).expect("32-byte key")
}

/// AES-256-GCM encrypt with a fresh nonce; returns `nonce || ciphertext`.
pub fn seal(key: &[u8; KEY_LEN], plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    let nonce_bytes = random_bytes(NONCE_LEN);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let sealed = cipher(key)
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    let mut out = Vec::with_capacity(NONCE_LEN + sealed.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&sealed);
    Ok(out)
}

pub fn open(key: &[u8; KEY_LEN], blob: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    if blob.len() <= NONCE_LEN {
        bail!("ciphertext is too short");
    }
    let (nonce_bytes, sealed) = blob.split_at(NONCE_LEN);
    cipher(key)
        .decrypt(Nonce::from_slice(nonce_bytes), Payload { msg: sealed, aad })
        .map_err(|_| anyhow::anyhow!("decryption failed (wrong key or corrupt data)"))
}

/// Hash of stored bytes. For encrypted chunks this is the ciphertext hash, so
/// the content address never reveals plaintext and dedup stays per-user.
pub fn content_hash(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn live_manifest_aad(owner: &str, node_id: &str) -> Vec<u8> {
    format!("atrium-live-manifest-v1:{}:{}", owner.trim(), node_id.trim()).into_bytes()
}

/// Encrypt a node's live filesystem manifest with the owner's data key.
pub fn seal_live_manifest(
    key: &[u8; KEY_LEN],
    owner: &str,
    node_id: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    seal(key, plaintext, &live_manifest_aad(owner, node_id))
}

/// Decrypt a node's live filesystem manifest with the owner's data key.
pub fn open_live_manifest(
    key: &[u8; KEY_LEN],
    owner: &str,
    node_id: &str,
    blob: &[u8],
) -> Result<Vec<u8>> {
    open(key, blob, &live_manifest_aad(owner, node_id))
}

pub fn to_key(bytes: &[u8]) -> Result<[u8; KEY_LEN]> {
    if bytes.len() != KEY_LEN {
        bail!("expected a {KEY_LEN}-byte key");
    }
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(bytes);
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open_roundtrip_with_aad() {
        let key = to_key(&random_bytes(KEY_LEN)).unwrap();
        let plaintext = b"family photos, december";
        let blob = seal(&key, plaintext, b"alice/key_1").unwrap();
        assert_ne!(&blob[NONCE_LEN..], plaintext.as_slice());
        let opened = open(&key, &blob, b"alice/key_1").unwrap();
        assert_eq!(opened, plaintext);
        // Wrong AAD must fail.
        assert!(open(&key, &blob, b"bob/key_1").is_err());
    }

    #[test]
    fn wrong_key_cannot_open() {
        let key_a = to_key(&random_bytes(KEY_LEN)).unwrap();
        let key_b = to_key(&random_bytes(KEY_LEN)).unwrap();
        let blob = seal(&key_a, b"secret", b"").unwrap();
        assert!(open(&key_b, &blob, b"").is_err());
    }

    #[test]
    fn kek_derivation_is_stable_and_salt_sensitive() {
        let salt = random_bytes(SALT_LEN);
        let a = derive_kek("correct horse", &salt, 1000);
        let b = derive_kek("correct horse", &salt, 1000);
        assert_eq!(a, b);
        let other_salt = random_bytes(SALT_LEN);
        assert_ne!(a, derive_kek("correct horse", &other_salt, 1000));
        assert_ne!(a, derive_kek("wrong horse", &salt, 1000));
    }

    #[test]
    fn live_manifest_is_bound_to_owner_and_node() {
        let key = to_key(&random_bytes(KEY_LEN)).unwrap();
        let blob = seal_live_manifest(&key, "alice", "laptop", b"manifest").unwrap();
        assert_eq!(
            open_live_manifest(&key, "alice", "laptop", &blob).unwrap(),
            b"manifest"
        );
        assert!(open_live_manifest(&key, "alice", "server", &blob).is_err());
        assert!(open_live_manifest(&key, "bob", "laptop", &blob).is_err());
    }

    #[test]
    fn content_hash_is_ciphertext_scoped() {
        let key = to_key(&random_bytes(KEY_LEN)).unwrap();
        let first = seal(&key, b"same plaintext", b"a").unwrap();
        let second = seal(&key, b"same plaintext", b"a").unwrap();
        // Fresh nonce each time, so hashes differ; dedup is within one write path.
        assert_ne!(content_hash(&first), content_hash(&second));
    }
}
