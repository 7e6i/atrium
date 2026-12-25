use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_config_path() -> PathBuf {
    if let Ok(path) = std::env::var("ATRIUM_CLIENT_CONFIG") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    home_dir().join(".config").join("atrium").join("client.json")
}

pub fn default_key_path() -> PathBuf {
    if let Ok(path) = std::env::var("ATRIUM_CLIENT_KEY_FILE") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    home_dir()
        .join(".config")
        .join("atrium")
        .join("client-key.json")
}

pub fn cache_dir() -> PathBuf {
    if let Ok(path) = std::env::var("ATRIUM_CLIENT_CACHE_DIR") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("atrium").join("client");
        }
    }
    home_dir().join(".cache").join("atrium").join("client")
}

fn default_listen() -> String {
    "127.0.0.1:7360".to_string()
}

pub fn default_device_id() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "client".to_string())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VolumeConfig {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub local_only: Vec<String>,
}

impl VolumeConfig {
    pub fn new(path: &str) -> Self {
        let trimmed = path.trim().trim_end_matches(['/', '\\']);
        let name = trimmed
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("Atrium")
            .to_string();
        Self {
            name,
            path: path.trim().to_string(),
            ignore: default_ignores(),
            local_only: Vec::new(),
        }
    }
}

pub fn default_ignores() -> Vec<String> {
    [
        ".git",
        ".svn",
        ".hg",
        "node_modules",
        "venv",
        ".venv",
        "__pycache__",
        "*.pyc",
        ".cache",
        "tmp",
        "temp",
        "*.tmp",
        "*.log",
        ".env",
        ".env.*",
        "*.env",
        ".DS_Store",
        "Thumbs.db",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Client configuration. Contains routing/volume info only — never the key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientConfig {
    /// Control-plane base URL (e.g. `https://mesh.example.com` or Tailscale node URL).
    pub server_url: String,
    /// Coordinator base URL. Empty means use `server_url` (the edge routes
    /// `/api/repos/<repo>/...` coordinator endpoints).
    #[serde(default)]
    pub coordinator_url: String,
    pub owner: String,
    #[serde(default = "default_device_id")]
    pub device_id: String,
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Override path to the client key file (defaults to `client-key.json`).
    #[serde(default)]
    pub key_file: Option<String>,
    #[serde(default)]
    pub volumes: Vec<VolumeConfig>,
}

impl ClientConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read client config {}", path.display()))?;
        serde_json::from_str(&raw).context("parse client config")
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }

    pub fn key_path(&self) -> PathBuf {
        if let Some(path) = self.key_file.as_deref().filter(|p| !p.trim().is_empty()) {
            expand_tilde(path)
        } else {
            default_key_path()
        }
    }

    pub fn coordinator(&self) -> String {
        let raw = if self.coordinator_url.trim().is_empty() {
            &self.server_url
        } else {
            &self.coordinator_url
        };
        raw.trim().trim_end_matches('/').to_string()
    }

    pub fn server(&self) -> String {
        self.server_url.trim().trim_end_matches('/').to_string()
    }
}

pub fn expand_tilde(path: &str) -> PathBuf {
    let trimmed = path.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(trimmed)
}
