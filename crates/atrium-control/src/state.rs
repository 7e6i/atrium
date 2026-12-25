use crate::db::Db;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub struct AppState {
    pub db: Arc<Db>,
    pub client: reqwest::Client,
    pub app_dir: PathBuf,
    pub coordinator_url: String,
    pub control_url: String,
    pub static_dir: PathBuf,
    pub repo_root: PathBuf,
    /// Session cookie token -> unwrapped data key, cleared on logout.
    pub unlocked: Mutex<std::collections::HashMap<String, [u8; 32]>>,
    /// Username -> unwrapped data key for any active session in this process.
    /// Lets node heartbeats deliver the key automatically while the user is
    /// signed in, without waiting for another login.
    pub unlocked_users: Mutex<std::collections::HashMap<String, [u8; 32]>>,
    /// Zero-trust server mode: the server authenticates and routes but never
    /// unwraps, stores or delivers user data keys and never decrypts files.
    pub zero_trust: bool,
}

impl AppState {
    pub fn is_central(&self) -> bool {
        true
    }
}

/// Parse a boolean-ish environment/flag value. Empty/unset uses `default`.
pub fn parse_bool(value: Option<&str>, default: bool) -> bool {
    match value.map(|v| v.trim().to_lowercase()) {
        Some(v) if matches!(v.as_str(), "1" | "true" | "yes" | "on") => true,
        Some(v) if matches!(v.as_str(), "0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

pub fn env(name: &str, default: &str) -> String {
    std::env::var(format!("ATRIUM_{name}")).unwrap_or_else(|_| default.to_string())
}

pub fn env_trim(name: &str, default: &str) -> String {
    env(name, default).trim().to_string()
}

pub fn trim_slash(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}

pub fn valid_http_url(value: &str) -> bool {
    let v = value.trim();
    (v.starts_with("http://") || v.starts_with("https://"))
        && v.len() > "https://".len()
        && !v.chars().any(char::is_whitespace)
}

pub fn valid_identifier(value: &str) -> bool {
    let v = value.trim();
    !v.is_empty()
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn path_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

pub fn home_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return Some(PathBuf::from(profile));
        }
    }
    None
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// Canonicalized comparison key for volume paths (mirrors the Python backend).
pub fn path_key(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return String::new();
    }
    let expanded = expand_tilde(trimmed);
    let resolved = std::fs::canonicalize(&expanded).unwrap_or_else(|_| {
        if let Some(rest) = trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
        {
            home_dir()
                .map(|h| h.join(rest))
                .unwrap_or_else(|| expanded.clone())
        } else {
            expanded.clone()
        }
    });
    resolved
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string()
}

pub fn host_from_headers(headers: &axum::http::HeaderMap) -> String {
    let raw = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(axum::http::header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or(v))
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if let Some(rest) = raw.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_string() + "]";
    }
    raw.split(':').next().unwrap_or("").to_string()
}

pub fn detect_mode(headers: &axum::http::HeaderMap) -> &'static str {
    match host_from_headers(headers).as_str() {
        "localhost" | "127.0.0.1" | "::1" | "[::1]" => "local",
        _ => "central",
    }
}

pub fn request_scheme(headers: &axum::http::HeaderMap) -> String {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("http").trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http".to_string())
}

pub fn request_origin(headers: &axum::http::HeaderMap) -> String {
    // Behind the in-process entrypoint / a reverse proxy, the public host arrives via
    // X-Forwarded-Host; fall back to Host for direct access.
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(axum::http::header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or(v).trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "127.0.0.1:7361".to_string());
    format!("{}://{}", request_scheme(headers), host)
}

pub fn coordinator_url_from(env_value: &str) -> String {
    trim_slash(&env_trim(env_value, "http://127.0.0.1:7362"))
}

pub fn is_truthy_env(name: &str, default: bool) -> bool {
    let raw = env_trim(name, if default { "1" } else { "0" }).to_lowercase();
    !matches!(raw.as_str(), "0" | "false" | "no" | "off")
}

pub fn hostname() -> String {
    if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
        let name = name.trim();
        if !name.is_empty() {
            return name.split('.').next().unwrap_or(name).to_string();
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "node".to_string())
}

/// Best-effort Tailscale identity (MagicDNS name + first tailnet IP).
pub fn tailscale_identity() -> (String, String) {
    let output = std::process::Command::new("tailscale")
        .args(["status", "--json"])
        .output();
    let Ok(output) = output else {
        return (String::new(), String::new());
    };
    if !output.status.success() {
        return (String::new(), String::new());
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return (String::new(), String::new());
    };
    let dns = value
        .pointer("/Self/DNSName")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('.')
        .to_lowercase();
    let ip = value
        .pointer("/Self/TailscaleIPs/0")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    (dns, ip)
}
