use include_dir::{include_dir, Dir};
use std::path::{Path, PathBuf};

static EMBEDDED_WEB: Dir<'static> =
    include_dir!("$CARGO_MANIFEST_DIR/../../local-app/server/static");

pub fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Resolve a bundle-relative path, preferring an on-disk override directory
/// (dev/refreshed cache) and falling back to the embedded copy.
pub fn read_static(override_dir: &Path, rel: &str) -> Option<Vec<u8>> {
    if !override_dir.as_os_str().is_empty() {
        let candidate = override_dir.join(rel);
        if candidate.is_file() {
            if let Ok(bytes) = std::fs::read(&candidate) {
                return Some(bytes);
            }
        }
    }
    EMBEDDED_WEB.get_file(rel).map(|f| f.contents().to_vec())
}

/// True when the path looks like a safe bundle-relative asset name.
pub fn safe_asset_name(name: &str) -> bool {
    !name.is_empty() && !name.contains("..") && !name.contains('/') && !name.contains('\\')
}

/// Names of assets referenced by an index.html (used by the agent to refresh
/// its cached copy of the bundle from the control plane).
pub fn asset_names(html: &str) -> Vec<String> {
    let mut names = Vec::new();
    for part in html.split(|c: char| {
        matches!(
            c,
            '"' | '\'' | ' ' | '\n' | '\r' | '\t' | '(' | ')' | '<' | '>'
        )
    }) {
        if let Some(rest) = part.strip_prefix("/assets/") {
            let name = rest.split(['?', '#']).next().unwrap_or("");
            if safe_asset_name(name) && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    names
}

pub fn default_override_dir() -> PathBuf {
    PathBuf::new()
}
