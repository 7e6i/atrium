//! Quota accounting and the status summary shown by the control plane.
//!
//! Usage comes from the coordinator's repository catalog: each repository is
//! owned by one user and its bytes are the sum of the repository objects it
//! stores. There is no per-file accounting any more.

use crate::auth::{list_users, require_user};
use crate::db::{now_secs, row_f64, row_opt_str, row_str, Db};
use crate::nodes::load_nodes;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub async fn coord_request(
    state: &AppState,
    method: reqwest::Method,
    path: &str,
    payload: Option<Value>,
) -> Result<Value, String> {
    let url = format!("{}{}", state.coordinator_url.trim_end_matches('/'), path);
    let mut req = state
        .client
        .request(method, &url)
        .timeout(Duration::from_secs(4));
    if let Some(body) = payload {
        req = req.json(&body);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("coordinator returned {}", resp.status()));
    }
    resp.json::<Value>().await.map_err(|e| e.to_string())
}

/// Total storage advertised by nodes' node configuration.
pub fn pool_capacity(nodes: &BTreeMap<String, Value>) -> u64 {
    let mut total = 0u64;
    for node in nodes.values() {
        // A coordinator (enabled=false) has no storage node; its nominal
        // quota_bytes must not count toward the pool.
        if node["desired"]["enabled"].as_bool() == Some(false) {
            continue;
        }
        // Pool capacity comes only from explicitly added storage volumes; a
        // node with no volumes contributes nothing.
        for volume in node["desired"]["storage_volumes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            total = total.saturating_add(volume["quota_bytes"].as_u64().unwrap_or(0));
        }
    }
    total
}

/// Bytes per owner, summed over that owner's repositories.
pub async fn owner_usage(state: &AppState) -> (HashMap<String, u64>, u64, usize) {
    let mut usage: HashMap<String, u64> = HashMap::new();
    let mut total = 0u64;
    let mut repos = 0usize;
    if let Ok(Value::Array(list)) =
        coord_request(state, reqwest::Method::GET, "/api/repos", None).await
    {
        for repo in list {
            let owner = repo["owner"].as_str().unwrap_or("").trim();
            let owner = if owner.is_empty() { "default" } else { owner };
            let bytes = repo["bytes"].as_u64().unwrap_or(0);
            *usage.entry(owner.to_string()).or_insert(0) += bytes;
            total = total.saturating_add(bytes);
            repos += 1;
        }
    }
    (usage, total, repos)
}

/// Simple quota model: every user gets `pool / user_count`. No borrowing and
/// no eviction — when you are over, backups stop.
pub async fn quota_snapshot(state: &AppState) -> Value {
    let nodes = load_nodes(state);
    let (usage, total, repos) = owner_usage(state).await;
    // Owners with data but no login still consume quota, so count them too.
    let mut accounts_set: Vec<String> = list_users(state).keys().cloned().collect();
    for owner in usage.keys() {
        if !accounts_set.contains(owner) {
            accounts_set.push(owner.clone());
        }
    }
    let pool = pool_capacity(&nodes);
    let count = accounts_set.len().max(1) as u64;
    let baseline = pool / count;

    let mut accounts: Vec<Value> = accounts_set
        .iter()
        .map(|user| {
            let used = *usage.get(user).unwrap_or(&0);
            json!({
                "user": user,
                "usage": used,
                "baseline": baseline,
                "over": used > baseline,
                "remaining": baseline.saturating_sub(used),
            })
        })
        .collect();
    accounts.sort_by(|a, b| {
        a["user"]
            .as_str()
            .unwrap_or("")
            .cmp(b["user"].as_str().unwrap_or(""))
    });
    json!({
        "pool_capacity": pool,
        "used_bytes": total,
        "repositories": repos,
        "users": count,
        "baseline": baseline,
        "accounts": accounts,
    })
}

/// Quota check for one owner, used by backup paths.
pub async fn quota_for_owner(state: &AppState, owner: &str) -> Value {
    let snapshot = quota_snapshot(state).await;
    let baseline = snapshot["baseline"].as_u64().unwrap_or(0);
    let account = snapshot["accounts"]
        .as_array()
        .and_then(|accounts| {
            accounts
                .iter()
                .find(|a| a["user"].as_str() == Some(owner))
                .cloned()
        })
        .unwrap_or_else(|| json!({"user": owner, "usage": 0, "baseline": baseline, "over": false}));
    json!({
        "owner": owner,
        "pool_capacity": snapshot["pool_capacity"],
        "baseline": baseline,
        "usage": account["usage"],
        "over": account["over"],
        "remaining": account["remaining"],
    })
}

pub async fn quota_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_user(&state, &headers)?;
    Ok(Json(quota_snapshot(&state).await))
}

pub async fn quota_self_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    Ok(Json(quota_for_owner(&state, &user.username).await))
}

/// Quota for a registered node's owner. Node-authenticated by id, like the
/// node registration endpoint, so a node can stop backing up when full.
pub async fn quota_node_handler(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(node_id): axum::extract::Path<String>,
) -> ApiResult<Json<Value>> {
    let nodes = load_nodes(&state);
    let node = nodes
        .get(&node_id)
        .ok_or_else(|| ApiError::not_found("Node is not registered."))?;
    let owner = node["desired"]["owner"].as_str().unwrap_or("default");
    Ok(Json(quota_for_owner(&state, owner).await))
}

pub fn add_warning(state: &AppState, message: &str, category: &str) {
    let _ = state.db.execute(
        "INSERT INTO warnings(created_at, message, category) VALUES(?1,?2,?3)",
        &[json!(now_secs()), json!(message), json!(category)],
    );
}

pub fn recent_warnings(state: &AppState, limit: usize) -> Vec<String> {
    state
        .db
        .query(
            "SELECT message FROM warnings ORDER BY id DESC LIMIT ?1",
            &[json!(limit as i64)],
        )
        .unwrap_or_default()
        .iter()
        .map(|row| row_str(row, "message"))
        .collect()
}

pub fn notification_history(state: &AppState, limit: usize) -> Vec<Value> {
    state
        .db
        .query(
            "SELECT id, created_at, message, category FROM warnings ORDER BY id DESC LIMIT ?1",
            &[json!(limit as i64)],
        )
        .unwrap_or_default()
        .iter()
        .map(|row| {
            json!({
                "id": crate::db::row_i64(row, "id"),
                "created_at": row_f64(row, "created_at"),
                "message": row_str(row, "message"),
                "category": row_opt_str(row, "category").unwrap_or_else(|| "warning".into()),
            })
        })
        .collect()
}

pub async fn notifications_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_user(&state, &headers)?;
    Ok(Json(json!({
        "notifications": notification_history(&state, 50),
    })))
}

fn norm_location(value: Option<&Value>) -> String {
    let text = match value {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().trim().to_string(),
    };
    if text.is_empty() {
        "default".into()
    } else {
        text
    }
}

fn location_warnings(nodes: &[Value], target: usize) -> (Vec<String>, usize, usize) {
    let online: Vec<&Value> = nodes
        .iter()
        .filter(|n| n["online"].as_bool().unwrap_or(false))
        .collect();
    let mut locations: HashSet<String> = HashSet::new();
    for node in &online {
        locations.insert(norm_location(node.get("location")));
    }
    let mut warnings = Vec::new();
    if online.len() < target {
        warnings.push(format!(
            "{} of {target} storage nodes are online.",
            online.len()
        ));
    }
    if locations.len() < target {
        warnings.push(format!(
            "{} distinct location(s) available for {target} replica(s).",
            locations.len()
        ));
    }
    (warnings, online.len(), locations.len())
}


/// Ask the coordinator to backfill under-replicated objects in the background
/// (called when a node registers or its storage volumes change).
pub fn trigger_repair(state: &Arc<AppState>) {
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let Ok(Value::Array(repos)) =
            coord_request(&state, reqwest::Method::GET, "/api/repos", None).await
        else {
            return;
        };
        for repo in repos {
            let Some(id) = repo["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            if let Err(err) = coord_request(
                &state,
                reqwest::Method::POST,
                &format!("/api/repos/{id}/repair"),
                None,
            )
            .await
            {
                eprintln!("warning: auto repair {id}: {err}");
            }
        }
    });
}

pub async fn storage_summary_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_user(&state, &headers)?;
    let target = coord_request(&state, reqwest::Method::GET, "/api/status", None)
        .await
        .ok()
        .and_then(|status| status["replication_factor"].as_u64())
        .map(|value| value.max(1) as usize)
        .unwrap_or(3);
    let nodes_result = coord_request(&state, reqwest::Method::GET, "/api/storage/nodes", None).await;
    let nodes: Vec<Value> = nodes_result
        .as_ref()
        .ok()
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if let Err(err) = &nodes_result {
        return Ok(Json(json!({
            "nodes": [],
            "target_replicas": target,
            "warnings": [format!("Could not reach coordinator at {}: {}", state.coordinator_url, err)],
            "notifications": notification_history(&state, 50),
            "quota": quota_snapshot(&state).await,
        })));
    }
    let (mut warnings, online_count, distinct_locations) = location_warnings(&nodes, target);
    let (_, total_repo_bytes, repos) = owner_usage(&state).await;
    if repos > 0 && distinct_locations < target {
        warnings.push(format!(
            "{repos} repositories ({total_repo_bytes} bytes) on {distinct_locations} location(s)."
        ));
    }
    let notifications = notification_history(&state, 50);
    warnings.truncate(40);
    Ok(Json(json!({
        "nodes": nodes,
        "target_replicas": target,
        "warnings": warnings,
        "online_nodes": online_count,
        "distinct_locations": distinct_locations,
        "repositories": repos,
        "repository_bytes": total_repo_bytes,
        "notifications": notifications,
        "quota": quota_snapshot(&state).await,
    })))
}

/// Keep the mesh lease helpers available for operations that still coordinate
/// through rqlite.
pub fn acquire_lease(db: &Db, name: &str, owner: &str, ttl: f64) -> bool {
    let now = now_secs();
    if let Ok(Some(row)) = db.query_one(
        "SELECT expires FROM mesh_leases WHERE name = ?1",
        &[json!(name)],
    ) {
        if row_f64(&row, "expires") > now {
            return false;
        }
    }
    db.execute(
        "INSERT OR REPLACE INTO mesh_leases(name, owner, expires) VALUES(?1,?2,?3)",
        &[json!(name), json!(owner), json!(now + ttl)],
    )
    .is_ok()
}

pub fn release_lease(db: &Db, name: &str, owner: &str) {
    let _ = db.execute(
        "DELETE FROM mesh_leases WHERE name = ?1 AND owner = ?2",
        &[json!(name), json!(owner)],
    );
}
