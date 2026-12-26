use axum::extract::{Query, State};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::state::AppState;

pub use atrium_server::version::VERSION;

fn repo() -> String {
    crate::state::env_trim("GITHUB_REPO", atrium_server::version::DEFAULT_REPO)
}

/// Newest release version reported by any node in the pool, never older than
/// this control plane's own build. Version strings that are not numeric
/// releases (for example `dev-abc` builds or `test` fixtures) are ignored.
fn newest_pool_version<'a>(versions: impl IntoIterator<Item = &'a str>) -> String {
    let mut latest = VERSION.to_string();
    for raw in versions {
        let version = raw.split_whitespace().next().unwrap_or("").trim();
        if version.is_empty()
            || !version
                .chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
        {
            continue;
        }
        if atrium_server::version::is_newer(version, &latest) {
            latest = version.to_string();
        }
    }
    latest
}

pub async fn version_handler(State(state): State<Arc<AppState>>) -> Json<Value> {
    let nodes = crate::nodes::load_nodes(&state);
    let node_versions: Vec<&str> = nodes
        .values()
        .filter_map(|node| node["version"].as_str())
        .collect();
    let mut payload = atrium_server::version::version_payload();
    payload["pool_version"] = json!(newest_pool_version(node_versions));
    Json(payload)
}

pub async fn version_check_handler(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Value> {
    let channel = atrium_server::version::normalize_channel(
        params.get("channel").map(String::as_str).unwrap_or("stable"),
    );
    Json(atrium_server::version::check_update_channel(&state.client, &repo(), VERSION, channel).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_version_picks_newest_numeric_node_version() {
        let versions = ["2026.12.24.99", "2026.12.24.108", "dev-abc", "test", ""];
        let latest = newest_pool_version(versions);
        assert!(
            !atrium_server::version::is_newer(&latest, "2026.12.24.108"),
            "latest={latest}"
        );
        assert!(
            atrium_server::version::is_newer("2026.12.24.108", "2026.12.24.99")
        );
    }
}
