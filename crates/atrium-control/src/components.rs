//! Component heartbeat registry: lets the GUI list every server/storage/client
//! component and queue restart/update commands delivered on the next heartbeat.

use crate::auth::{require_admin, require_user};
use crate::db::{now_secs, row_opt_str, row_str};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;

const HEARTBEAT_ONLINE_SECONDS: f64 = 75.0;
const COMPONENT_NAMES: [&str; 7] = [
    "client",
    "storage",
    "server",
    "gui",
    "client-dev",
    "storage-dev",
    "server-dev",
];

/// Upsert a heartbeat and return any pending admin command for this component.
pub async fn heartbeat_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let node_id = body["node_id"].as_str().unwrap_or("").trim();
    let component = body["component"].as_str().unwrap_or("").trim();
    if !crate::state::valid_identifier(node_id) || !COMPONENT_NAMES.contains(&component) {
        return Err(ApiError::bad_request(
            "valid node_id and known component are required.",
        ));
    }
    let status = body.get("status").cloned().unwrap_or_else(|| json!({}));
    let status_text = status.to_string();
    if status_text.len() > 256 * 1024 {
        return Err(ApiError::new(413, "Component status payload is too large."));
    }
    state
        .db
        .execute(
            "INSERT OR REPLACE INTO component_heartbeats(node_id, component, hostname, owner, channel, version, status, last_seen) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            &[
                json!(node_id),
                json!(component),
                json!(body["hostname"].as_str().unwrap_or("").trim()),
                json!(body["owner"].as_str().unwrap_or("").trim()),
                json!(body["channel"].as_str().unwrap_or("").trim()),
                json!(body["version"].as_str().unwrap_or("").trim()),
                json!(status_text),
                json!(now_secs()),
            ],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let command = state
        .db
        .query_one(
            "SELECT command, requested_at FROM component_commands WHERE node_id = ?1 AND component = ?2",
            &[json!(node_id), json!(component)],
        )
        .ok()
        .flatten()
        .map(|row| json!({"action": row_str(&row, "command"), "requested_at": row["requested_at"]}));
    if command.is_some() {
        let _ = state.db.execute(
            "DELETE FROM component_commands WHERE node_id = ?1 AND component = ?2",
            &[json!(node_id), json!(component)],
        );
    }
    Ok(Json(json!({"ok": true, "command": command})))
}

pub async fn list_components_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let now = now_secs();
    let rows = state
        .db
        .query(
            "SELECT * FROM component_heartbeats ORDER BY node_id, component",
            &[],
        )
        .unwrap_or_default();
    let mut components = Vec::new();
    for row in rows {
        let owner = row_str(&row, "owner");
        if user.role != "admin"
            && !owner.is_empty()
            && owner != "default"
            && owner != user.username
        {
            continue;
        }
        let last_seen = row["last_seen"].as_f64().unwrap_or(0.0);
        let status_raw = row_opt_str(&row, "status").unwrap_or_default();
        let status: Value = serde_json::from_str(&status_raw).unwrap_or_else(|_| json!({}));
        components.push(json!({
            "node_id": row_str(&row, "node_id"),
            "component": row_str(&row, "component"),
            "hostname": row_str(&row, "hostname"),
            "owner": owner,
            "channel": row_str(&row, "channel"),
            "version": row_str(&row, "version"),
            "status": status,
            "last_seen": last_seen,
            "online": now - last_seen < HEARTBEAT_ONLINE_SECONDS,
        }));
    }
    Ok(Json(json!({"components": components})))
}

pub async fn queue_command_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((node_id, component)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    let action = body["action"].as_str().unwrap_or("").trim();
    if action != "restart" && action != "update" {
        return Err(ApiError::bad_request(
            "Only 'restart' and 'update' actions are supported.",
        ));
    }
    let exists = state
        .db
        .query_one(
            "SELECT node_id FROM component_heartbeats WHERE node_id = ?1 AND component = ?2",
            &[json!(node_id), json!(component)],
        )
        .ok()
        .flatten();
    if exists.is_none() {
        return Err(ApiError::not_found("Component not found."));
    }
    state
        .db
        .execute(
            "INSERT OR REPLACE INTO component_commands(node_id, component, command, requested_at) VALUES(?1,?2,?3,?4)",
            &[json!(node_id), json!(component), json!(action), json!(now_secs())],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({"ok": true, "action": action})))
}
