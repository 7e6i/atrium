use reqwest::Client;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Version compiled into the running binary.
///
/// Release builds use calendar versioning (`2026.12.23.4`: UTC date plus a
/// per-day build number) injected as `ATRIUM_VERSION`. Local builds are stamped
/// `dev-<commit>` by `build.rs`, so they never look like a release or claim to be
/// the Cargo package version.
pub const VERSION: &str = match option_env!("ATRIUM_VERSION") {
    Some(value) => value,
    None => env!("CARGO_PKG_VERSION"),
};

/// Optional git commit injected at build time by CI.
pub const GIT_COMMIT: &str = match option_env!("ATRIUM_GIT_COMMIT") {
    Some(value) => value,
    None => "unknown",
};

/// Build channel. Releases are always stable; the runtime channel may be
/// `dev` when the executable is installed as `atrium-dev` (or
/// `ATRIUM_CHANNEL=dev`).
pub const BUILD_CHANNEL: &str = "stable";
pub const DEV_CHANNEL: &str = "dev";
pub const STABLE_TAG: &str = "latest";
pub const DEV_TAG: &str = "dev-latest";

pub const DEFAULT_REPO: &str = "7e6i/atrium";

/// Channel selected by the running executable/process.
pub fn runtime_channel() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(name) = exe.file_name().and_then(|n| n.to_str()) {
            if name.starts_with("atrium-dev") {
                return DEV_CHANNEL.to_string();
            }
        }
    }
    if let Ok(channel) = std::env::var("ATRIUM_CHANNEL") {
        let channel = channel.trim().to_lowercase();
        if channel == DEV_CHANNEL {
            return channel;
        }
    }
    BUILD_CHANNEL.to_string()
}

pub fn is_dev_binary() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("atrium-dev"))
        })
        .unwrap_or(false)
}

pub fn channel_tag(channel: &str) -> &'static str {
    if channel.eq_ignore_ascii_case(DEV_CHANNEL) {
        DEV_TAG
    } else {
        STABLE_TAG
    }
}

struct CachedLookup {
    fetched: Instant,
    value: Value,
    etag: Option<String>,
}

/// Short enough that a new release shows up promptly, while conditional
/// requests keep GitHub's unauthenticated rate limit in mind.
const CHECK_TTL: Duration = Duration::from_secs(30);

static CACHE: Mutex<Option<(String, CachedLookup)>> = Mutex::new(None);

/// Parse a dotted numeric version of any length ("0.2.1", "2026.12.23.57").
/// Non-numeric suffixes (prerelease/build metadata) are ignored.
pub fn parse_version(raw: &str) -> Vec<u64> {
    raw.trim()
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(|part| part.trim().parse::<u64>().unwrap_or(0))
        .collect()
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    let mut a = parse_version(candidate);
    let mut b = parse_version(current);
    let len = a.len().max(b.len()).max(3);
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

pub fn version_payload() -> Value {
    json!({
        "version": VERSION,
        "commit": GIT_COMMIT,
        "channel": runtime_channel(),
    })
}

/// Read `key: value` metadata lines from a release body.
fn release_meta(body: &Value, key: &str) -> Option<String> {
    body["body"].as_str().and_then(|text| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

/// Version declared by the release (may equal the running version for
/// successive dev builds, which is why dev also compares commits).
fn latest_from_release(body: &Value) -> Option<String> {
    release_meta(body, "version:")
        .map(|s| s.trim_start_matches('v').to_string())
        .filter(|s| parse_version(s).iter().any(|n| *n > 0))
}

/// Check GitHub releases for a newer build.
///
/// Results are cached for 30 seconds per repo. After that, requests are
/// conditional (`If-None-Match`), so an unchanged release is a cheap `304`
/// instead of repeatedly counting against GitHub's API rate limit.
pub async fn check_update(client: &Client, repo: &str, current: &str) -> Value {
    check_update_channel(client, repo, current, &runtime_channel()).await
}

pub async fn check_update_channel(
    client: &Client,
    repo: &str,
    current: &str,
    channel: &str,
) -> Value {
    let channel = if channel.eq_ignore_ascii_case(DEV_CHANNEL) {
        DEV_CHANNEL
    } else {
        BUILD_CHANNEL
    };
    let tag = channel_tag(channel);
    let cache_key = format!("{repo}:{channel}");
    let (cached_value, cached_etag) = {
        let guard = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some((key, cached)) if key == &cache_key => {
                if cached.fetched.elapsed() < CHECK_TTL {
                    return cached.value.clone();
                }
                (Some(cached.value.clone()), cached.etag.clone())
            }
            _ => (None, None),
        }
    };

    let url = if channel == DEV_CHANNEL {
        format!("https://api.github.com/repos/{repo}/releases/tags/{DEV_TAG}")
    } else {
        format!("https://api.github.com/repos/{repo}/releases/latest")
    };
    let mut value = json!({
        "channel": channel,
        "current": current,
        "latest": Value::Null,
        "update_available": false,
        "tag": tag,
        "checked": true,
    });

    let mut request = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "atrium")
        .timeout(Duration::from_secs(6));
    if let Some(etag) = cached_etag.as_deref() {
        request = request.header("If-None-Match", etag);
    }
    match request.send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_MODIFIED => {
            if let Some(cached) = cached_value {
                let mut guard = CACHE.lock().unwrap_or_else(|p| p.into_inner());
                *guard = Some((
                    cache_key,
                    CachedLookup {
                        fetched: Instant::now(),
                        value: cached.clone(),
                        etag: cached_etag,
                    },
                ));
                return cached;
            }
            value["checked"] = json!(false);
            value["error"] = json!("GitHub returned 304 without a cached release");
        }
        Ok(resp) if resp.status().is_success() => {
            let etag = resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if let Ok(body) = resp.json::<Value>().await {
                let name = body["tag_name"]
                    .as_str()
                    .or_else(|| body["name"].as_str())
                    .unwrap_or("")
                    .to_string();
                let assets: Vec<String> = body["assets"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|a| a["name"].as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                value["tag_name"] = json!(name);
                value["published_at"] = body["published_at"].clone();
                value["assets"] = json!(assets);
                if let Some(latest) = latest_from_release(&body) {
                    value["latest"] = json!(latest);
                    value["update_available"] = json!(is_newer(&latest, current));
                }
                let mut guard = CACHE.lock().unwrap_or_else(|p| p.into_inner());
                *guard = Some((
                    cache_key.clone(),
                    CachedLookup {
                        fetched: Instant::now(),
                        value: value.clone(),
                        etag,
                    },
                ));
                return value;
            }
        }
        Ok(resp) => {
            value["checked"] = json!(false);
            value["error"] = json!(format!("GitHub returned {}", resp.status().as_u16()));
        }
        Err(err) => {
            value["checked"] = json!(false);
            value["error"] = json!(err.to_string());
        }
    }

    // Do not discard a known-good release on a transient API error. Keep the
    // previous payload (with checked=false) for one short retry window.
    if let Some(mut cached) = cached_value {
        cached["checked"] = json!(false);
        cached["error"] = value["error"].clone();
        value = cached;
    }
    {
        let mut guard = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        *guard = Some((
            cache_key,
            CachedLookup {
                fetched: Instant::now(),
                value: value.clone(),
                etag: cached_etag,
            },
        ));
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_padded_calendar_dates_order_correctly() {
        // Feb 1 is after Jan 31 even though a shorter string sorts later.
        assert!(is_newer("2026.02.01.1", "2026.01.31.9"));
        assert!(is_newer("2026.01.05.2", "2026.01.05.1"));
        assert!(is_newer("2026.01.05.10", "2026.01.05.9"));
        assert!(!is_newer("2026.01.05.9", "2026.01.05.10"));
    }

    #[test]
    fn calendar_versions_with_build_counter_are_ordered() {
        // Same day, later run.
        assert!(is_newer("2026.12.23.57", "2026.12.23.9"));
        assert!(!is_newer("2026.12.23.9", "2026.12.23.57"));
        // Later day wins regardless of counter.
        assert!(is_newer("2026.12.24.1", "2026.12.23.999"));
        // Newer year wins.
        assert!(is_newer("2027.1.1.1", "2026.12.31.500"));
        // Calendar beats legacy semver.
        assert!(is_newer("2026.12.23.1", "0.1.0"));
        // Identical builds compare equal.
        assert!(!is_newer("2026.12.23.57", "2026.12.23.57"));
    }

    #[test]
    fn version_comparison_handles_minor_and_major() {
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("v0.3.1", "0.3.0"));
    }

    #[test]
    fn release_meta_lines_are_parsed() {
        let body = json!({"body": "version: 0.4.2\ncommit: abc1234def\n\nnotes"});
        assert_eq!(release_meta(&body, "version:"), Some("0.4.2".into()));
        assert_eq!(release_meta(&body, "commit:"), Some("abc1234def".into()));
        assert_eq!(release_meta(&body, "missing:"), None);
    }

    #[test]
    fn release_notes_version_line_is_parsed() {
        let body = json!({"body": "version: 0.4.2\n\nRelease notes"});
        assert_eq!(latest_from_release(&body), Some("0.4.2".to_string()));
    }
}

/// Release asset URL for this platform and channel.
pub fn release_asset_url_channel(repo: &str, channel: &str) -> Result<String, String> {
    let dev = channel.eq_ignore_ascii_case(DEV_CHANNEL);
    // Both channels publish the same generic asset names; the release channel
    // (dev-latest prerelease vs GitHub's latest stable release) determines
    // which bytes you get, and the installed filename determines the runtime
    // channel (`atrium` vs `atrium-dev`).
    let base = if dev {
        format!("https://github.com/{repo}/releases/download/{DEV_TAG}")
    } else {
        format!("https://github.com/{repo}/releases/latest/download")
    };
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok(format!("{base}/atrium-linux-x86_64")),
        ("windows", "x86_64") => Ok(format!("{base}/atrium.exe")),
        (os, arch) => Err(format!(
            "no prebuilt release asset for {os}/{arch}; build from source instead"
        )),
    }
}

/// Release asset URL for this platform on the stable channel.
pub fn release_asset_url(repo: &str) -> Result<String, String> {
    release_asset_url_channel(repo, BUILD_CHANNEL)
}

pub async fn replace_current_binary_channel(
    repo: &str,
    channel: &str,
) -> Result<PathBuf, String> {
    let url = release_asset_url_channel(repo, channel)?;
    let client = Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let resp = client
        .get(&url)
        .header("User-Agent", "atrium")
        .send()
        .await
        .map_err(|e| format!("download {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download {url}: HTTP {}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("read downloaded binary: {e}"))?;
    if bytes.is_empty() {
        return Err("downloaded binary is empty".into());
    }
    let exe = current_binary_path()?;
    let tmp = exe.with_extension(format!("new-{}", std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
    }
    #[cfg(windows)]
    {
        let old = exe.with_extension("old.exe");
        if old.exists() {
            let _ = std::fs::remove_file(&old);
        }
        std::fs::rename(&exe, &old).map_err(|e| format!("rename running executable: {e}"))?;
        if let Err(e) = std::fs::rename(&tmp, &exe) {
            let _ = std::fs::rename(&old, &exe);
            return Err(format!("replace {}: {e}", exe.display()));
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(&tmp, &exe).map_err(|e| format!("replace {}: {e}", exe.display()))?;
    }
    Ok(exe)
}

/// Path of the running binary, without the kernel's ` (deleted)` suffix that
/// appears when the file was replaced while the process was running.
pub fn current_binary_path() -> Result<PathBuf, String> {
    let raw = std::env::current_exe().map_err(|e| format!("locate current executable: {e}"))?;
    let text = raw.to_string_lossy();
    let cleaned = text.strip_suffix(" (deleted)").unwrap_or(&text);
    Ok(PathBuf::from(cleaned))
}

/// Whether this process can replace its own binary. System-wide installs are
/// root-owned and require `sudo atrium upgrade` instead of background updates.
pub fn current_binary_writable() -> bool {
    #[cfg(not(unix))]
    {
        true
    }
    #[cfg(unix)]
    {
        let Ok(exe) = current_binary_path() else {
            return false;
        };
        let dir = exe.parent().unwrap_or_else(|| std::path::Path::new("/"));
        let probe = dir.join(format!(".atrium-write-check-{}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(_) => {
                let _ = std::fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    }
}

/// Download the latest stable release binary and replace the running executable.
pub async fn replace_current_binary(repo: &str) -> Result<PathBuf, String> {
    replace_current_binary_channel(repo, &runtime_channel()).await
}

