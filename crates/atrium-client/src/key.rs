use anyhow::{bail, Context, Result};
use atrium_core::crypto::{
    b64, derive_kek, open, random_bytes, seal, to_key, unb64, DEFAULT_ITERATIONS, KEY_LEN, SALT_LEN,
};
use serde_json::{json, Value};
use std::path::Path;

const VAULT_AAD: &[u8] = b"atrium-client-vault-v1";

pub fn generate_key() -> ([u8; KEY_LEN], String) {
    let key = to_key(&random_bytes(KEY_LEN)).expect("32-byte key");
    let id = format!("ckey_{}", hex::encode(&random_bytes(8)));
    (key, id)
}

/// Load `{"key_id": "...", "key": "<base64>"}` from disk. Returns `None` if
/// the file does not exist; malformed files are errors.
pub fn load_key(path: &Path) -> Result<Option<(String, [u8; KEY_LEN])>> {
    if !path.is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read key file {}", path.display()))?;
    let value: Value = serde_json::from_str(&raw).context("parse key file")?;
    let key_b64 = value["key"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("key file is missing the key field"))?;
    let bytes = unb64(key_b64).context("decode key")?;
    let key = to_key(&bytes)?;
    let key_id = value["key_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("client")
        .to_string();
    Ok(Some((key_id, key)))
}

pub fn save_key(path: &Path, key_id: &str, key: &[u8; KEY_LEN]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let payload = json!({"key_id": key_id, "key": b64(key)});
    std::fs::write(&tmp, serde_json::to_vec_pretty(&payload)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Import a legacy node key file (`node-key.json`) into the client key path.
pub fn import_key(src: &Path, dst: &Path) -> Result<(String, [u8; KEY_LEN])> {
    let (key_id, key) = load_key(src)?
        .ok_or_else(|| anyhow::anyhow!("no key file at {}", src.display()))?;
    save_key(dst, &key_id, &key)?;
    Ok((key_id, key))
}

/// Wrap the data key with a vault passphrase using PBKDF2 + AES-GCM. The
/// resulting JSON blob is safe to upload to the server; the passphrase never
/// leaves this device.
pub fn wrap_vault(key: &[u8; KEY_LEN], key_id: &str, passphrase: &str) -> Result<Value> {
    if passphrase.is_empty() {
        bail!("vault passphrase cannot be empty");
    }
    let salt = random_bytes(SALT_LEN);
    let kek = derive_kek(passphrase, &salt, DEFAULT_ITERATIONS);
    let sealed = seal(&kek, key, VAULT_AAD)?;
    Ok(json!({
        "version": 1,
        "kdf": "pbkdf2-sha256",
        "iterations": DEFAULT_ITERATIONS,
        "salt": b64(&salt),
        "wrapped": b64(&sealed),
        "key_id": key_id,
    }))
}

pub fn unwrap_vault(vault: &Value, passphrase: &str) -> Result<(String, [u8; KEY_LEN])> {
    let kdf = vault["kdf"].as_str().unwrap_or("");
    if kdf != "pbkdf2-sha256" {
        bail!("unsupported vault KDF '{kdf}'");
    }
    let salt = unb64(vault["salt"].as_str().unwrap_or("")).context("decode vault salt")?;
    let wrapped = unb64(vault["wrapped"].as_str().unwrap_or("")).context("decode vault key")?;
    let iterations = vault["iterations"]
        .as_u64()
        .unwrap_or(DEFAULT_ITERATIONS as u64) as u32;
    let kek = derive_kek(passphrase, &salt, iterations.max(1));
    let opened = open(&kek, &wrapped, VAULT_AAD).context("wrong vault passphrase or corrupt vault")?;
    let key = to_key(&opened)?;
    let key_id = vault["key_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("client")
        .to_string();
    Ok((key_id, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_roundtrip_and_wrong_passphrase() {
        let (key, id) = generate_key();
        let vault = wrap_vault(&key, &id, "correct horse battery staple").unwrap();
        assert!(!vault.to_string().contains(&b64(&key)));
        let (out_id, out_key) = unwrap_vault(&vault, "correct horse battery staple").unwrap();
        assert_eq!(out_id, id);
        assert_eq!(out_key, key);
        assert!(unwrap_vault(&vault, "wrong").is_err());
    }
}
