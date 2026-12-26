//! Installation preferences shared by the CLI, GUI and client API.
//!
//! Preferences live in the installing user's `~/.config/atrium/preferences.json`
//! so `sudo atrium upgrade` and the GUI's pre-release toggle agree.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Resolve the home directory of the real target user.
///
/// A root updater invoked by a GUI passes `ATRIUM_TARGET_HOME`; `sudo` exposes
/// `SUDO_USER`, which we resolve through `/etc/passwd`; otherwise use HOME.
pub fn home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("ATRIUM_TARGET_HOME") {
        let home = home.trim();
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    #[cfg(unix)]
    if let Ok(user) = std::env::var("SUDO_USER") {
        let user = user.trim();
        if !user.is_empty() && user != "root" {
            if let Ok(raw) = std::fs::read_to_string("/etc/passwd") {
                for line in raw.lines() {
                    let mut fields = line.split(':');
                    if fields.next() == Some(user) {
                        if let Some(home) = fields.nth(4) {
                            if !home.is_empty() {
                                return PathBuf::from(home);
                            }
                        }
                    }
                }
            }
        }
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn preferences_path() -> PathBuf {
    if let Ok(path) = std::env::var("ATRIUM_PREFERENCES_FILE") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    home_dir().join(".config").join("atrium").join("preferences.json")
}

pub fn read() -> Value {
    std::fs::read_to_string(preferences_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({}))
}

pub fn preferred_channel() -> String {
    crate::version::normalize_channel(read()["channel"].as_str().unwrap_or("stable")).to_string()
}

pub fn save_channel(channel: &str) -> Result<()> {
    let channel = crate::version::normalize_channel(channel);
    let path = preferences_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    let mut value = read();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("channel".into(), json!(channel));
    } else {
        value = json!({"channel": channel});
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&value)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// Current desktop/login user name (for elevating with a native auth dialog).
pub fn current_username() -> Option<String> {
    #[cfg(unix)]
    if let Ok(output) = std::process::Command::new("id").arg("-un").output() {
        if output.status.success() {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !name.is_empty() && name != "root" {
                return Some(name);
            }
        }
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_preference_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "atrium-prefs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("preferences.json");
        std::env::set_var("ATRIUM_PREFERENCES_FILE", &path);
        save_channel("dev").unwrap();
        assert_eq!(preferred_channel(), "dev");
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["channel"], "dev");
        save_channel("stable").unwrap();
        assert_eq!(preferred_channel(), "stable");
        std::env::remove_var("ATRIUM_PREFERENCES_FILE");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
