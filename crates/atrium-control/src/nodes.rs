use crate::auth::require_user;
use crate::db::{now_secs, row_f64, row_opt_str, row_str};
use crate::error::{ApiError, ApiResult};
use crate::state::{path_basename, path_key, valid_http_url, valid_identifier, AppState};
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const DEFAULT_IGNORES: [&str; 18] = [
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
];

pub fn default_desired(state: &AppState, node_id: &str) -> Value {
    json!({
        "node_id": node_id,
        "owner": "default",
        "location": "default",
        "map_position": Value::Null,
        "storage_dir": "~/atrium-data",
        "quota_bytes": 0,
        "bind_host": "0.0.0.0",
        "bind_port": 7363,
        "coordinator_url": state.coordinator_url,
        "advertise_url": "",
        "enabled": true,
        "atrium_root": "",
        "atrium_roots": [],
        "default_atrium_root": "~/Atrium",
        "ingress_kbps": 0,
        "egress_kbps": 0,
        "personal_volumes": [],
        "storage_volumes": [],
        "edge_enabled": false,
        "edge_bind": "0.0.0.0:8081",
    })
}

fn str_field(value: &Value, key: &str, default: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or(default)
        .to_string()
}

fn normalize_volume_path(value: &Value, field: &str, label: &str) -> ApiResult<String> {
    let path = value[field].as_str().unwrap_or("").trim().to_string();
    if path.is_empty() {
        return Err(ApiError::new(422, format!("{label} path is required.")));
    }
    Ok(path)
}

fn normalize_personal_volume(value: &Value, atrium_root: &str) -> ApiResult<Value> {
    let mut path = value["path"].as_str().unwrap_or("").trim().to_string();
    let mut name = str_field(value, "name", "");
    if name.is_empty() && !path.is_empty() {
        name = path_basename(&path);
    }
    if path.is_empty() {
        if name.is_empty() {
            return Err(ApiError::new(
                422,
                "personal volume path or name is required.",
            ));
        }
        let root = atrium_root.trim_end_matches('/');
        path = format!("{root}/{name}");
    }
    if name.is_empty() {
        name = path_basename(&path);
    }
    let kind = value["kind"]
        .as_str()
        .unwrap_or("folder")
        .trim()
        .to_lowercase();
    if kind != "folder" && kind != "file" {
        return Err(ApiError::new(422, "kind must be 'folder' or 'file'."));
    }
    let ignore: Vec<String> = value["ignore"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "name": name,
        "path": path,
        "kind": kind,
        "owner": str_field(value, "owner", ""),
        "ignore": ignore,
    }))
}

fn normalize_storage_volume(value: &Value) -> ApiResult<Value> {
    let path = normalize_volume_path(value, "path", "storage volume")?;
    let quota = value["quota_bytes"].as_u64().unwrap_or(0);
    if quota == 0 {
        return Err(ApiError::new(
            422,
            "Storage volume capacity must be greater than zero.",
        ));
    }
    Ok(json!({
        "path": path,
        "quota_bytes": quota,
        "owner": str_field(value, "owner", ""),
    }))
}

/// Validate an owner-supplied map position.
///
/// The map position is deliberately separate from `location`: the location is
/// the stable, human-managed failure-domain label used for placement and
/// grouping, while this is the (possibly moving) ZIP code where the node's
/// marker is drawn. Only validated ZIP / ZIP+4 (or postal) codes are accepted;
/// coordinates and browser geolocation are not stored. The control plane
/// timestamps changes so clients cannot backdate or forge `updated_at`.
pub fn normalize_map_position(raw: Option<&Value>) -> ApiResult<Option<Value>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(obj) = value.as_object() else {
        return Err(ApiError::new(
            422,
            "map_position must be an object with postal_code.",
        ));
    };
    let raw_code = obj
        .get("postal_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::new(
                422,
                "Map position must be a valid ZIP code such as 10001 or 10001-1234.",
            )
        })?;
    let postal_code = crate::geocode::normalize_map_postal_code(raw_code).ok_or_else(|| {
        ApiError::new(
            422,
            "Map position must be a valid ZIP code such as 10001 or 10001-1234.",
        )
    })?;
    let mut out = Map::new();
    out.insert("postal_code".into(), json!(postal_code));
    out.insert("source".into(), json!("postal"));
    let updated_at = obj
        .get("updated_at")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
        .unwrap_or_else(now_secs);
    out.insert("updated_at".into(), json!(updated_at));
    Ok(Some(Value::Object(out)))
}

/// True when two normalized map positions point at the same postal code.
fn same_map_position(a: &Value, b: &Value) -> bool {
    a.get("postal_code") == b.get("postal_code") && a.get("source") == b.get("source")
}

/// Validate and normalize a node's desired config.
pub fn normalize_desired(raw: &Value) -> ApiResult<Value> {
    let mut data = raw.as_object().cloned().unwrap_or_default();
    data.remove("paths");
    let node_id = data
        .get("node_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if !valid_identifier(&node_id) {
        return Err(ApiError::new(
            422,
            "Node id must be 1-64 characters: letters, numbers, '.', '_' or '-'.",
        ));
    }
    let storage_dir = data
        .get("storage_dir")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if storage_dir.is_empty() {
        return Err(ApiError::new(422, "storage_dir is required."));
    }
    // Legacy field kept for wire compatibility; pool capacity comes solely
    // from `storage_volumes`, which starts empty until the user adds one.
    let quota = data
        .get("quota_bytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let bind_host = data
        .get("bind_host")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if bind_host.is_empty() || bind_host.chars().any(char::is_whitespace) {
        return Err(ApiError::new(
            422,
            "Bind host must be a hostname or IP address.",
        ));
    }
    let bind_port = data.get("bind_port").and_then(|v| v.as_u64()).unwrap_or(0);
    if bind_port == 0 || bind_port > 65535 {
        return Err(ApiError::new(422, "bind_port must be between 1 and 65535."));
    }
    let owner = str_field(&Value::Object(data.clone()), "owner", "default");
    if owner.is_empty() {
        return Err(ApiError::new(422, "owner is required."));
    }
    let coordinator_url = {
        let v = str_field(&Value::Object(data.clone()), "coordinator_url", "");
        let v = v.trim_end_matches('/').to_string();
        if !v.is_empty() && !valid_http_url(&v) {
            return Err(ApiError::new(
                422,
                "URL must start with http:// or https://",
            ));
        }
        v
    };
    let advertise_url = {
        let v = str_field(&Value::Object(data.clone()), "advertise_url", "");
        let v = v.trim_end_matches('/').to_string();
        if !v.is_empty() && !valid_http_url(&v) {
            return Err(ApiError::new(
                422,
                "URL must start with http:// or https://",
            ));
        }
        v
    };
    let atrium_root = data
        .get("atrium_root")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let default_atrium_root = {
        let raw = data
            .get("default_atrium_root")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if raw.is_empty() {
            "~/Atrium".to_string()
        } else {
            raw.to_string()
        }
    };
    let personal_raw = data
        .get("personal_volumes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut personal_volumes = Vec::new();
    for item in personal_raw {
        personal_volumes.push(normalize_personal_volume(&item, &atrium_root)?);
    }
    let storage_raw = data
        .get("storage_volumes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut storage_volumes = Vec::new();
    for item in storage_raw {
        storage_volumes.push(normalize_storage_volume(&item)?);
    }
    let mut seen_storage = std::collections::HashSet::new();
    for vol in &storage_volumes {
        let key = path_key(vol["path"].as_str().unwrap_or(""));
        if !seen_storage.insert(key) {
            return Err(ApiError::new(
                422,
                format!(
                    "duplicate storage volume path: {}",
                    vol["path"].as_str().unwrap_or("")
                ),
            ));
        }
    }
    let mut seen_personal = std::collections::HashSet::new();
    for vol in &personal_volumes {
        let key = path_key(vol["path"].as_str().unwrap_or(""));
        if seen_storage.contains(&key) {
            return Err(ApiError::new(
                422,
                format!(
                    "personal volume path conflicts with a storage volume: {}",
                    vol["path"].as_str().unwrap_or("")
                ),
            ));
        }
        if !seen_personal.insert(key) {
            return Err(ApiError::new(
                422,
                format!(
                    "duplicate personal volume path: {}",
                    vol["path"].as_str().unwrap_or("")
                ),
            ));
        }
    }
    let location = {
        let l = str_field(&Value::Object(data.clone()), "location", "default");
        crate::geocode::canonical_location(&l)
    };
    let map_position = normalize_map_position(data.get("map_position"))?;
    let edge_bind = {
        let raw = data
            .get("edge_bind")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if raw.is_empty() {
            "0.0.0.0:8081".to_string()
        } else {
            raw.to_string()
        }
    };
    if edge_bind.parse::<std::net::SocketAddr>().is_err() {
        return Err(ApiError::new(
            422,
            "Edge bind must be an address like 0.0.0.0:8081.",
        ));
    }
    let edge_enabled = data
        .get("edge_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(json!({
        "node_id": node_id,
        "owner": owner,
        "location": location,
        "map_position": map_position.unwrap_or(Value::Null),
        "storage_dir": storage_dir,
        "quota_bytes": quota,
        "bind_host": bind_host,
        "bind_port": bind_port,
        "coordinator_url": coordinator_url,
        "advertise_url": advertise_url,
        "enabled": data.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
        "ingress_kbps": data.get("ingress_kbps").and_then(|v| v.as_u64()).unwrap_or(0),
        "egress_kbps": data.get("egress_kbps").and_then(|v| v.as_u64()).unwrap_or(0),
        "atrium_root": atrium_root,
        "default_atrium_root": default_atrium_root,
        "atrium_roots": data
            .get("atrium_roots")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default(),
        "root_overrides": data
            .get("root_overrides")
            .and_then(|v| v.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| {
                        v.as_str()
                            .map(|root| (k.trim_matches('/').to_string(), json!(root)))
                    })
                    .filter(|(k, root)| {
                        !k.is_empty() && !root.as_str().unwrap_or("").trim().is_empty()
                    })
                    .collect::<Map<String, Value>>()
            })
            .unwrap_or_default(),
        "local_only": data
            .get("local_only")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default(),
        "ignore_extra": data
            .get("ignore_extra")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default(),
        "personal_volumes": personal_volumes,
        "storage_volumes": storage_volumes,
        "edge_enabled": edge_enabled,
        "edge_bind": edge_bind,
    }))
}


/// Owners can edit their node settings, but only the dedicated admin Edge
/// endpoint may flip the Edge resolver fields. Preserve them across generic
/// desired-config saves.
fn preserve_edge_fields(desired: &mut Value, existing: &Value) {
    let Some(obj) = desired.as_object_mut() else {
        return;
    };
    if let Some(value) = existing.get("edge_enabled") {
        obj.insert("edge_enabled".into(), value.clone());
    }
    if let Some(value) = existing.get("edge_bind") {
        obj.insert("edge_bind".into(), value.clone());
    }
}

/// Load nodes, surfacing database errors instead of an empty map (an rqlite
/// blip must not look like "node not registered").
pub fn load_nodes_checked(state: &AppState) -> ApiResult<BTreeMap<String, Value>> {
    let rows = state
        .db
        .query(
            "SELECT id, name, hostname, version, registered_at, last_seen, desired, status FROM nodes ORDER BY id",
            &[],
        )
        .map_err(|e| ApiError::new(503, format!("mesh database unavailable: {e}")))?;
    let mut nodes = BTreeMap::new();
    for row in rows {
        let id = row_str(&row, "id");
        let name = row_str(&row, "name");
        let hostname = row_str(&row, "hostname");
        let version = row_str(&row, "version");
        let registered_at = row_f64(&row, "registered_at");
        let last_seen = row_f64(&row, "last_seen");
        let desired_raw = row_str(&row, "desired");
        let status_raw = row_opt_str(&row, "status");
        let desired = serde_json::from_str::<Value>(&desired_raw)
            .unwrap_or_else(|_| default_desired(state, &id));
        let status = status_raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let display_name = if name.is_empty() {
            if hostname.is_empty() {
                id.clone()
            } else {
                hostname.clone()
            }
        } else {
            name
        };
        nodes.insert(
            id.clone(),
            json!({
                "id": id,
                "name": display_name,
                "hostname": hostname,
                "version": version,
                "registered_at": registered_at,
                "last_seen": last_seen,
                "desired": desired,
                "status": status,
            }),
        );
    }
    Ok(nodes)
}

pub fn load_nodes(state: &AppState) -> BTreeMap<String, Value> {
    load_nodes_checked(state).unwrap_or_default()
}

pub fn save_nodes(state: &AppState, nodes: &BTreeMap<String, Value>) -> ApiResult<()> {
    let mut statements: Vec<(&str, Vec<Value>)> = Vec::new();
    let delete_sql = "DELETE FROM nodes";
    statements.push((delete_sql, Vec::new()));
    let insert_sql = "INSERT INTO nodes(id, name, hostname, version, registered_at, last_seen, desired, status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)";
    for (id, dev) in nodes {
        let status = match dev.get("status") {
            Some(Value::Null) | None => Value::Null,
            Some(v) => json!(serde_json::to_string(v).unwrap_or_else(|_| "null".into())),
        };
        statements.push((
            insert_sql,
            vec![
                json!(id),
                json!(dev["name"].as_str().unwrap_or(id)),
                json!(dev["hostname"].as_str().unwrap_or("")),
                json!(dev["version"].as_str().unwrap_or("")),
                json!(dev["registered_at"].as_f64().unwrap_or_else(now_secs)),
                json!(dev["last_seen"].as_f64().unwrap_or_else(now_secs)),
                json!(serde_json::to_string(&dev["desired"]).unwrap_or_else(|_| "{}".into())),
                status,
            ],
        ));
    }
    state
        .db
        .execute_batch(&statements)
        .map_err(|e| ApiError::internal(e.to_string()))
}

pub fn node_view(node: &Value) -> Value {
    let mut view = node.clone();
    let age = now_secs() - node["last_seen"].as_f64().unwrap_or(0.0);
    if let Some(obj) = view.as_object_mut() {
        obj.insert("online".into(), json!(age < 30.0));
    }
    view
}

fn settings_map(state: &AppState, key: &str) -> Map<String, Value> {
    crate::db::setting_json(&state.db, key)
        .ok()
        .flatten()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_settings_map(state: &AppState, key: &str, map: &Map<String, Value>) -> ApiResult<()> {
    crate::db::set_setting_json(&state.db, key, &Value::Object(map.clone()))
        .map_err(|e| ApiError::internal(e.to_string()))
}

/// Nodes authenticate their API calls with the token issued at registration.
pub fn check_node_token(state: &AppState, headers: &HeaderMap, node_id: &str) -> ApiResult<()> {
    let tokens = settings_map(state, "node_tokens");
    let Some(expected) = tokens.get(node_id).and_then(|v| v.as_str()) else {
        return Ok(());
    };
    let supplied = headers
        .get("x-node-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !crate::auth::constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError::forbidden("Invalid node token."));
    }
    Ok(())
}

/// Hand nodes that predate accounts (owner "default") to the first admin.
pub fn claim_default_owner(state: &AppState, username: &str) {
    let mut nodes = load_nodes(state);
    let mut changed = false;
    for node in nodes.values_mut() {
        let Some(desired) = node["desired"].as_object_mut() else {
            continue;
        };
        let owner = desired
            .get("owner")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if owner.is_empty() || owner == "default" {
            desired.insert("owner".into(), json!(username));
            if let Some(vols) = desired
                .get_mut("personal_volumes")
                .and_then(|v| v.as_array_mut())
            {
                for vol in vols {
                    if let Some(obj) = vol.as_object_mut() {
                        let vol_owner = obj
                            .get("owner")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if vol_owner.is_empty() || vol_owner == "default" {
                            obj.insert("owner".into(), json!(username));
                        }
                    }
                }
            }
            changed = true;
        }
    }
    if changed {
        let _ = save_nodes(state, &nodes);
    }
}

fn require_node_owner(state: &AppState, headers: &HeaderMap, node_id: &str) -> ApiResult<()> {
    let user = require_user(state, headers)?;
    let nodes = load_nodes(state);
    let node = nodes
        .get(node_id)
        .ok_or_else(|| ApiError::not_found("Node not found."))?;
    let owner = node["desired"]["owner"].as_str().unwrap_or("default");
    if user.role != "admin" && user.username != owner {
        return Err(ApiError::forbidden("You can only manage your own nodes."));
    }
    Ok(())
}

/// Queue a node action (start / stop / restart) for the node to pick up.
pub async fn command_node(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = crate::auth::require_user(&state, &headers)?;
    let nodes = load_nodes(&state);
    let node = nodes
        .get(&node_id)
        .ok_or_else(|| ApiError::not_found("Node not found."))?;
    let owner = node["desired"]["owner"].as_str().unwrap_or("default");
    if user.role != "admin" && user.username != owner {
        return Err(ApiError::forbidden("You can only manage your own nodes."));
    }
    let action = body["action"].as_str().unwrap_or("").trim().to_string();
    if !matches!(action.as_str(), "start" | "stop" | "restart") {
        return Err(ApiError::bad_request("action must be start, stop or restart"));
    }
    let mut commands = settings_map(&state, "node_commands");
    commands.insert(
        node_id.clone(),
        json!({"action": action, "requested_at": crate::db::now_ms()}),
    );
    save_settings_map(&state, "node_commands", &commands)?;
    Ok(Json(json!({"ok": true, "action": action})))
}

fn node_reports_key(node: &Value, key_id: &str) -> bool {
    if node["status"]["node_key_id"].as_str() == Some(key_id) {
        return true;
    }
    let result = &node["status"]["key_result"];
    result["ok"].as_bool() == Some(true) && result["key_id"].as_str() == Some(key_id)
}

/// Queue the user's current data key for all owned nodes that do not report
/// it yet. Keys are delivered on the node's next authenticated heartbeat, so
/// users never copy key files or press "send key".
pub fn queue_key_for_owner(
    state: &AppState,
    owner: &str,
    key_id: &str,
    key: &[u8; 32],
) -> ApiResult<usize> {
    if state.zero_trust {
        return Ok(0);
    }
    let nodes = load_nodes_checked(state)?;
    let mut pushes = settings_map(state, "node_key_push");
    let mut changed = false;
    let mut queued = 0usize;
    let now = crate::db::now_ms();
    for (id, node) in &nodes {
        let node_owner = node["desired"]["owner"]
            .as_str()
            .unwrap_or("default");
        if node_owner != owner || node["desired"]["enabled"].as_bool() == Some(false) {
            continue;
        }
        if node_reports_key(node, key_id) {
            if pushes.remove(id).is_some() {
                changed = true;
            }
            continue;
        }
        if pushes.get(id).and_then(|p| p["key_id"].as_str()) == Some(key_id) {
            continue;
        }
        pushes.insert(
            id.clone(),
            json!({
                "requested_at": now,
                "key_id": key_id,
                "key": atrium_core::crypto::b64(key),
            }),
        );
        changed = true;
        queued += 1;
    }
    if changed {
        save_settings_map(state, "node_key_push", &pushes)?;
    }
    Ok(queued)
}

/// Deliver the owner's key if one of their sessions unlocked it in this
/// process (for example while their node is registering or sending heartbeats).
fn auto_queue_owner_key(state: &AppState, owner: &str) {
    if state.zero_trust {
        return;
    }
    if let Some((key_id, key)) = crate::keys::unlocked_key_for_user(state, owner) {
        if let Err(err) = queue_key_for_owner(state, owner, &key_id, &key) {
            eprintln!("warning: queue encryption key for {owner}: {err:?}");
        }
    }
}

pub async fn node_register(
    State(state): State<Arc<AppState>>,
    _headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = body["id"].as_str().unwrap_or("").trim().to_string();
    if !valid_identifier(&id) {
        return Err(ApiError::new(422, "Invalid node id."));
    }
    // Once the mesh has an account, joining requires a per-admin enrollment
    // token. Its admin owner determines who owns the new node.
    let mut enrollment_owner: Option<String> = None;
    if crate::auth::setup_complete(&state) {
        let supplied = body["token"].as_str().unwrap_or("").trim();
        enrollment_owner = crate::enrollment::consume_for_node(&state, &id, supplied)?;
        let bootstrap_ok = {
            let supplied_bootstrap = body["bootstrap_token"].as_str().unwrap_or("").trim();
            let expected = std::env::var("ATRIUM_BOOTSTRAP_TOKEN").unwrap_or_default();
            let expected = expected.trim();
            !supplied_bootstrap.is_empty()
                && !expected.is_empty()
                && crate::auth::constant_time_eq(supplied_bootstrap.as_bytes(), expected.as_bytes())
        };
        if enrollment_owner.is_none() && !bootstrap_ok {
            return Err(ApiError::forbidden(
                "A valid enrollment token is required to register this node.",
            ));
        }
        if enrollment_owner.is_none() && bootstrap_ok {
            enrollment_owner = crate::auth::list_users(&state)
                .into_values()
                .find(|user| user.role == "admin")
                .map(|user| user.username);
        }
    }
    let name = body["name"].as_str().unwrap_or("").trim().to_string();
    let hostname = body["hostname"].as_str().unwrap_or("").trim().to_string();
    let version = body["version"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let defaults = match body.get("defaults") {
        Some(Value::Null) | None => None,
        Some(value) => Some(normalize_desired(value)?),
    };
    let mut nodes = load_nodes_checked(&state)?;
    let now = now_secs();
    if !nodes.contains_key(&id) {
        let mut desired = defaults.unwrap_or_else(|| default_desired(&state, &id));
        if let Some(owner) = enrollment_owner.as_deref() {
            desired["owner"] = json!(owner);
        }
        nodes.insert(
            id.clone(),
            json!({
                "id": id,
                "name": if !name.is_empty() { name.clone() } else if !hostname.is_empty() { hostname.clone() } else { id.clone() },
                "hostname": hostname,
                "version": version,
                "registered_at": now,
                "last_seen": now,
                "desired": desired,
                "status": Value::Null,
            }),
        );
    } else if let Some(node) = nodes.get_mut(&id) {
        if !hostname.is_empty() {
            node["hostname"] = json!(hostname);
        }
        if !version.is_empty() {
            node["version"] = json!(version);
        }
        if node["name"].as_str().unwrap_or("").is_empty() {
            node["name"] = json!(if !name.is_empty() {
                name
            } else if !hostname.is_empty() {
                hostname.clone()
            } else {
                id.clone()
            });
        }
        node["last_seen"] = json!(now);
    }
    let desired = nodes[&id]["desired"].clone();
    save_nodes(&state, &nodes)?;
    let coordinator_url = desired["coordinator_url"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let node_hostname = if hostname.is_empty() {
        id.clone()
    } else {
        hostname.clone()
    };
    let roles: Vec<String> = body["roles"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .filter(|r: &Vec<String>| !r.is_empty())
        .unwrap_or_else(|| vec!["storage".into()]);
    let tailscale_name = body["tailscale_name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let tailnet_ip = body["tailnet_ip"].as_str().unwrap_or("").trim().to_string();
    let control_url = body["control_url"]
        .as_str()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    if let Err(e) = crate::mesh::upsert_mesh_node(
        &state,
        &id,
        &node_hostname,
        &tailscale_name,
        &tailnet_ip,
        roles,
        &control_url,
        &coordinator_url,
    ) {
        eprintln!("warning: register node '{id}' in mesh_nodes: {e}");
    }
    let mut tokens = settings_map(&state, "node_tokens");
    let node_token = match tokens.get(&id).and_then(|v| v.as_str()) {
        Some(existing) if !existing.is_empty() => existing.to_string(),
        _ => {
            let token = hex::encode(crate::db::random_bytes(32));
            tokens.insert(id.clone(), json!(token));
            save_settings_map(&state, "node_tokens", &tokens)?;
            token
        }
    };
    if let Some(owner) = desired["owner"].as_str() {
        auto_queue_owner_key(&state, owner);
    }
    crate::storage::trigger_repair(&state);
    Ok(Json(json!({"node_id": id, "desired": desired, "node_token": node_token})))
}

pub async fn node_set_desired(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_node_token(&state, &headers, &node_id)?;
    let mut desired = normalize_desired(&body)?;
    let mut nodes = load_nodes_checked(&state)?;
    let node = nodes.get_mut(&node_id).ok_or_else(|| {
        ApiError::not_found("Node is not registered with this mesh.")
    })?;
    preserve_edge_fields(&mut desired, &node["desired"]);
    // The node agent may re-push its desired config after a reinstall or local
    // edit, but map position is owner-managed in the portal: keep the stored
    // value instead of trusting (or clearing) the node's copy.
    let existing_position = node["desired"]
        .get("map_position")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(obj) = desired.as_object_mut() {
        obj.insert("map_position".into(), existing_position);
    }
    node["desired"] = desired.clone();
    save_nodes(&state, &nodes)?;
    Ok(Json(json!({"desired": desired})))
}

/// Update only the storage volume list for a node. Used by the local storage
/// component CLI; authenticated by the node token like the other node APIs.
pub async fn node_set_storage_volumes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_node_token(&state, &headers, &node_id)?;
    let raw = body["storage_volumes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut volumes = Vec::new();
    for item in raw {
        volumes.push(normalize_storage_volume(&item)?);
    }
    let mut nodes = load_nodes_checked(&state)?;
    let node = nodes.get_mut(&node_id).ok_or_else(|| {
        ApiError::not_found("Node is not registered with this mesh.")
    })?;
    if let Some(obj) = node["desired"].as_object_mut() {
        obj.insert("storage_volumes".into(), Value::Array(volumes.clone()));
    }
    save_nodes(&state, &nodes)?;
    Ok(Json(json!({
        "ok": true,
        "node_id": node_id,
        "storage_volumes": volumes,
    })))
}

/// Receive a node's encrypted live filesystem manifest.
///
/// The node watches its Atrium roots and encrypts the relative path list with
/// the owner's data key; the control plane only stores the ciphertext, so
/// path names are never at rest in rqlite in plaintext.
pub async fn node_manifest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let tokens = settings_map(&state, "node_tokens");
    if !tokens.contains_key(&node_id) {
        return Err(ApiError::forbidden(
            "Node token is not configured; re-register the node first.",
        ));
    }
    check_node_token(&state, &headers, &node_id)?;
    let nodes = load_nodes_checked(&state)?;
    let node = nodes.get(&node_id).ok_or_else(|| {
        ApiError::not_found("Node is not registered with this mesh.")
    })?;
    let owner = node["desired"]["owner"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let owner = if owner.is_empty() { "default".to_string() } else { owner };
    let payload = body["payload"].as_str().unwrap_or("").trim();
    if payload.is_empty() {
        return Err(ApiError::bad_request("Manifest payload is required."));
    }
    if payload.len() > 16 * 1024 * 1024 {
        return Err(ApiError::new(413, "Manifest payload is too large."));
    }
    state
        .db
        .execute(
            "INSERT INTO node_manifests(node_id, owner, updated_at, payload) VALUES(?1,?2,?3,?4) ON CONFLICT(node_id) DO UPDATE SET owner=excluded.owner, updated_at=excluded.updated_at, payload=excluded.payload",
            &[json!(node_id), json!(owner), json!(now_secs()), json!(payload)],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({"ok": true})))
}

pub async fn node_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    check_node_token(&state, &headers, &node_id)?;
    let mut nodes = load_nodes_checked(&state)?;
    let node = nodes.get_mut(&node_id).ok_or_else(|| {
        ApiError::not_found("Node is not registered with this mesh.")
    })?;
    node["last_seen"] = json!(now_secs());
    if let Some(hostname) = body["hostname"].as_str().filter(|s| !s.is_empty()) {
        node["hostname"] = json!(hostname);
    }
    if let Some(version) = body["version"].as_str().filter(|s| !s.is_empty()) {
        node["version"] = json!(version);
    }
    node["status"] = body.get("status").cloned().unwrap_or_else(|| json!({}));

    // Settle an upgrade request: clear it once the node reports a result, or
    // once it reports a different version than the one it started from.
    let requested_at = node["desired"]["upgrade"]["requested_at"].as_u64();
    if let Some(requested_at) = requested_at {
        let result = &body["status"]["upgrade"];
        let result_for_this = result["requested_at"].as_u64() == Some(requested_at);
        // Progress reports (phase=downloading) carry finished=false and keep
        // the desired upgrade queued so the UI can show live progress.
        let finished = result
            .get("finished")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let from = node["desired"]["upgrade"]["from"].as_str().unwrap_or("");
        let now_version = body["version"].as_str().unwrap_or("");
        let changed = !from.is_empty() && !now_version.is_empty() && now_version != from;
        if (result_for_this && finished) || changed {
            if result_for_this && finished && !result["ok"].as_bool().unwrap_or(false) {
                let message = result["error"].as_str().unwrap_or("unknown error");
                crate::storage::add_warning(
                    &state,
                    &format!("Upgrade failed on {node_id}: {message}"),
                    "upgrade",
                );
            }
            if let Some(desired) = node["desired"].as_object_mut() {
                desired.remove("upgrade");
            }
        }
    }

    let desired = node["desired"].clone();
    let owner = desired["owner"].as_str().unwrap_or("default").to_string();
    save_nodes(&state, &nodes)?;
    crate::mesh::touch_mesh_node(&state, &node_id);

    // One-shot commands for this node: delivered with the status reply and
    // cleared when the node reports the matching result.
    let mut commands = settings_map(&state, "node_commands");
    let mut command = commands.get(&node_id).cloned();
    if let Some(cmd) = command.as_ref() {
        let result = &body["status"]["command_result"];
        if result["requested_at"].as_u64().is_some()
            && result["requested_at"].as_u64() == cmd["requested_at"].as_u64()
        {
            commands.remove(&node_id);
            save_settings_map(&state, "node_commands", &commands)?;
            command = None;
        }
    }
    let key_push = if state.zero_trust {
        None
    } else {
        let mut pushes = settings_map(&state, "node_key_push");
        let key_push = pushes.get(&node_id).cloned();
        if let Some(push) = key_push.as_ref() {
            let result = &body["status"]["key_result"];
            if result["requested_at"].as_u64().is_some()
                && result["requested_at"].as_u64() == push["requested_at"].as_u64()
            {
                pushes.remove(&node_id);
                save_settings_map(&state, "node_key_push", &pushes)?;
            }
        }
        // If the owner is signed in anywhere in the mesh, deliver the key to this
        // node as soon as it is missing or stale (including newly joined nodes).
        auto_queue_owner_key(&state, &owner);
        let pushes = settings_map(&state, "node_key_push");
        pushes.get(&node_id).cloned()
    };
    Ok(Json(json!({
        "desired": desired,
        "command": command,
        "key_push": key_push,
    })))
}

fn redact_volume_stats(
    status: &Value,
    labels: &[String],
    original_paths: &[String],
) -> Vec<Value> {
    let stats_volumes = status["stats"]["volumes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let total_used = status["stats"]["used_bytes"].as_u64().unwrap_or(0);
    labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let original = original_paths.get(index).cloned().unwrap_or_default();
            let used = stats_volumes
                .iter()
                .find(|entry| entry["path"].as_str() == Some(original.as_str()))
                .and_then(|entry| entry["used_bytes"].as_u64())
                .unwrap_or_else(|| {
                    if index == 0 && original_paths.len() == 1 {
                        total_used
                    } else {
                        0
                    }
                });
            json!({"path": label, "used_bytes": used})
        })
        .collect()
}

/// Other users' nodes are visible for mesh status, but their hostnames,
/// storage paths, volume names and logs must not leak. Replace them with
/// stable placeholders (`Node N`, `Volume N`) and keep only safe metrics.
fn redact_other_node(
    node: &Value,
    node_number: usize,
    hidden_id: usize,
    preserve_id: bool,
) -> Value {
    let label = format!("Node {node_number}");
    let synthetic_id = if preserve_id {
        node["id"].as_str().unwrap_or("").to_string()
    } else {
        format!("hidden-node-{hidden_id}")
    };
    let desired = &node["desired"];
    let extras = desired["storage_volumes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let (labels, original_paths): (Vec<String>, Vec<String>) = (
        (1..=extras.len()).map(|i| format!("Volume {i}")).collect(),
        extras
            .iter()
            .map(|vol| vol["path"].as_str().unwrap_or("").to_string())
            .collect(),
    );
    let sanitized_extras: Vec<Value> = extras
        .iter()
        .enumerate()
        .map(|(index, vol)| {
            json!({
                "path": labels[index],
                "quota_bytes": vol["quota_bytes"].as_u64().unwrap_or(0),
                "owner": vol["owner"].clone(),
            })
        })
        .collect();
    let mut desired_out = desired.clone();
    if let Some(obj) = desired_out.as_object_mut() {
        obj.insert("node_id".into(), json!(synthetic_id));
        obj.insert("storage_dir".into(), json!(""));
        obj.insert("storage_volumes".into(), json!(sanitized_extras));
        obj.insert("personal_volumes".into(), json!([]));
        obj.insert("atrium_root".into(), json!(""));
        obj.insert("atrium_roots".into(), json!([]));
        obj.insert("default_atrium_root".into(), json!(""));
        obj.insert("root_overrides".into(), json!({}));
        obj.insert("local_only".into(), json!([]));
        obj.insert("coordinator_url".into(), json!(""));
        obj.insert("advertise_url".into(), json!(""));
        obj.insert("bind_host".into(), json!(""));
        obj.insert("bind_port".into(), json!(0));
        // The independent map-position ZIP is owner metadata: only the owner
        // sees it. Other viewers (including administrators) get the
        // location/failure-domain fallback, like a node without a position.
        obj.insert("map_position".into(), Value::Null);
        if !preserve_id {
            obj.insert("edge_enabled".into(), json!(false));
            obj.insert("edge_bind".into(), json!(""));
        }
    }
    let mut status_out = node["status"].clone();
    if let Some(status_obj) = status_out.as_object_mut() {
        let volume_stats = redact_volume_stats(&node["status"], &labels, &original_paths);
        if let Some(stats) = status_obj.get_mut("stats").and_then(|v| v.as_object_mut()) {
            stats.insert("volumes".into(), json!(volume_stats));
        }
        status_obj.remove("log_tail");
        status_obj.remove("error");
        status_obj.remove("upgrade");
        if !preserve_id {
            status_obj.remove("key_result");
            status_obj.remove("node_key_id");
            status_obj.remove("edge");
        }
        if let Some(sync) = status_obj.get_mut("sync").and_then(|v| v.as_object_mut()) {
            sync.remove("volume_sync");
            sync.remove("volumes");
            sync.remove("warnings");
        }
    }
    let mut view = json!({
        "id": synthetic_id,
        "name": label,
        "hostname": "",
        "version": node["version"].clone(),
        "registered_at": node["registered_at"].clone(),
        "last_seen": node["last_seen"].clone(),
        "desired": desired_out,
        "status": status_out,
    });
    if let Some(obj) = view.as_object_mut() {
        let age = crate::db::now_secs() - node["last_seen"].as_f64().unwrap_or(0.0);
        obj.insert("online".into(), json!(age < 30.0));
    }
    view
}

/// Build the per-user node list with the exact same owner/redaction rules as
/// `/api/nodes`. Returns `(real_node_id, view)`: the real id is for internal
/// joins (latency samples), while `view` is safe to send to the user.
pub fn list_node_views_for_user(
    state: &AppState,
    user: &crate::auth::UserRec,
) -> ApiResult<Vec<(String, Value)>> {
    let nodes = load_nodes_checked(state)?;
    let mut per_owner: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut hidden_id = 0usize;
    let mut items = Vec::new();
    for (real_id, node) in nodes.iter() {
        let owner = node["desired"]["owner"]
            .as_str()
            .unwrap_or("default")
            .to_string();
        if owner == user.username {
            items.push((real_id.clone(), node_view(node)));
        } else {
            hidden_id += 1;
            let count = per_owner.entry(owner).or_insert(0);
            *count += 1;
            items.push((
                real_id.clone(),
                redact_other_node(node, *count, hidden_id, user.role == "admin"),
            ));
        }
    }
    Ok(items)
}

pub async fn list_nodes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    // Opening the Nodes page also catches up key delivery for newly joined
    // nodes, even after a control-plane restart cleared in-memory sessions.
    if let Some(key) = crate::keys::session_key(&state, &headers) {
        if let Some(key_id) = crate::keys::key_id_for(&state, &user.username) {
            let _ = queue_key_for_owner(&state, &user.username, &key_id, &key);
        }
    }
    let items: Vec<Value> = list_node_views_for_user(&state, &user)?
        .into_iter()
        .map(|(_, view)| view)
        .collect();
    Ok(Json(json!({"nodes": items})))
}

/// Admin-only: toggle the read-only Edge resolver for a node. Edge is an
/// additional capability; storage/volumes and mesh participation are untouched.
pub async fn set_node_edge(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    crate::auth::require_admin(&state, &headers)?;
    let mut nodes = load_nodes_checked(&state)?;
    let node = nodes
        .get_mut(&node_id)
        .ok_or_else(|| ApiError::not_found("Node not found."))?;
    let enabled = body["enabled"].as_bool().unwrap_or(false);
    let bind = body["bind"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            node["desired"]["edge_bind"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "0.0.0.0:8081".to_string());
    let addr = bind.parse::<std::net::SocketAddr>().map_err(|_| {
        ApiError::new(
            422,
            "Edge bind must be an address like 0.0.0.0:8081.",
        )
    })?;
    if node["desired"]["bind_port"].as_u64() == Some(addr.port() as u64) {
        return Err(ApiError::new(
            422,
            "Edge bind port conflicts with the node's storage port.",
        ));
    }
    if enabled && node["desired"]["enabled"].as_bool() == Some(false) {
        return Err(ApiError::conflict("Enable the node before enabling Edge."));
    }
    if let Some(obj) = node["desired"].as_object_mut() {
        obj.insert("edge_enabled".into(), json!(enabled));
        obj.insert("edge_bind".into(), json!(bind));
    }
    let view = node_view(node);
    save_nodes(&state, &nodes)?;
    Ok(Json(json!({"node": view})))
}

fn rqlite_overview_from_status(status: &Value) -> Value {
    let store = &status["store"];
    let leader_id = store["leader"]["node_id"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let mut nodes = Vec::new();
    let mut voters = 0usize;
    for node in store["nodes"].as_array().cloned().unwrap_or_default() {
        let id = node["id"].as_str().unwrap_or("").to_string();
        let suffrage = node["suffrage"].as_str().unwrap_or("").to_string();
        let is_voter = suffrage == "voter";
        if is_voter {
            voters += 1;
        }
        nodes.push(json!({
            "id": id,
            "addr": node["addr"],
            "suffrage": suffrage,
            "voter": is_voter,
            "leader": !leader_id.is_empty() && id == leader_id,
        }));
    }
    let mut warnings = Vec::new();
    if voters == 0 {
        warnings.push("No voting rqlite members were reported.".to_string());
    } else if voters == 2 {
        warnings.push(
            "2 voting members have no fault tolerance: both must be online for the mesh database to work."
                .to_string(),
        );
    } else if voters > 1 && voters % 2 == 0 {
        warnings.push(format!(
            "{voters} voting members is an even number; an odd count (1, 3, 5) is preferred."
        ));
    }
    json!({
        "healthy": status["store"].is_object(),
        "leader": leader_id,
        "state": store["raft"]["state"],
        "voters": voters,
        "warnings": warnings,
        "nodes": nodes,
    })
}

fn rqlite_overview(state: &AppState) -> ApiResult<Value> {
    let status = state
        .db
        .cluster_status()
        .map_err(|err| ApiError::new(502, format!("Could not read rqlite status: {err}")))?;
    Ok(rqlite_overview_from_status(&status))
}

/// Admin-only: current rqlite membership (voters, replicas, leader).
pub async fn admin_rqlite(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    crate::auth::require_admin(&state, &headers)?;
    Ok(Json(rqlite_overview(&state)?))
}

/// Admin-only: promote or demote a rqlite node. Changes are applied live via
/// the rqlite leader; no restart or installer flags are required.
pub async fn set_admin_rqlite_role(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    crate::auth::require_admin(&state, &headers)?;
    let voter = body["voter"]
        .as_bool()
        .ok_or_else(|| ApiError::bad_request("Expected {\"voter\": true|false}."))?;
    let overview = rqlite_overview(&state)?;
    let nodes = overview["nodes"].as_array().cloned().unwrap_or_default();
    let target = nodes
        .iter()
        .find(|n| n["id"].as_str() == Some(node_id.as_str()))
        .ok_or_else(|| ApiError::not_found("rqlite node not found."))?;
    let currently_voter = target["voter"].as_bool().unwrap_or(false);
    if voter && !currently_voter {
        state
            .db
            .promote_node(&node_id)
            .map_err(|err| ApiError::new(502, format!("Could not promote {node_id}: {err}")))?;
    } else if !voter && currently_voter {
        let voter_count = overview["voters"].as_u64().unwrap_or(0);
        if voter_count <= 1 {
            return Err(ApiError::conflict(
                "Cannot demote the last voting member: the mesh needs at least one voter.",
            ));
        }
        state
            .db
            .demote_node(&node_id)
            .map_err(|err| ApiError::new(502, format!("Could not demote {node_id}: {err}")))?;
    }
    let updated = rqlite_overview(&state)?;
    Ok(Json(json!({
        "ok": true,
        "node_id": node_id,
        "voter": voter,
        "rqlite": updated,
    })))
}

pub async fn update_node(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_node_owner(&state, &headers, &node_id)?;
    let mut desired = normalize_desired(&body)?;
    let updated_name = body["name"].as_str().unwrap_or("").trim().to_string();
    if let Some(obj) = desired.as_object_mut() {
        obj.remove("name");
    }
    let mut nodes = load_nodes(&state);
    let node = nodes
        .get_mut(&node_id)
        .ok_or_else(|| ApiError::not_found("Node not found."))?;
    if !updated_name.is_empty() {
        node["name"] = json!(updated_name);
    }
    preserve_edge_fields(&mut desired, &node["desired"]);
    // Map position: owners can set or explicitly clear it (`"map_position":
    // null`). Older clients that omit the field entirely keep the stored
    // position, and re-saving an unchanged position keeps its original
    // `updated_at` timestamp.
    let existing_position = node["desired"]
        .get("map_position")
        .filter(|v| v.is_object())
        .cloned();
    let supplied = body.get("map_position").is_some();
    let incoming = desired.get("map_position").cloned().unwrap_or(Value::Null);
    let merged_position = match (supplied, incoming) {
        (false, _) => existing_position.clone().unwrap_or(Value::Null),
        (true, Value::Null) => Value::Null,
        (true, new_position) => match &existing_position {
            Some(existing) if same_map_position(existing, &new_position) => existing.clone(),
            _ => new_position,
        },
    };
    if let Some(obj) = desired.as_object_mut() {
        obj.insert("map_position".into(), merged_position);
    }
    let owner = desired["owner"].as_str().unwrap_or("default").to_string();
    node["desired"] = desired;
    let view = node_view(node);
    save_nodes(&state, &nodes)?;
    auto_queue_owner_key(&state, &owner);
    crate::storage::trigger_repair(&state);
    Ok(Json(json!({"node": view})))
}

#[derive(serde::Deserialize)]
pub struct UpgradeRequest {
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub ids: Vec<String>,
}

/// Upgrade channel requested by the caller (`stable` unless `dev` is asked for).
fn upgrade_channel(raw: &str) -> String {
    atrium_server::version::normalize_channel(raw).to_string()
}

fn apply_upgrade(node: &mut Value, channel: &str) {
    let from = node["version"].as_str().unwrap_or("").to_string();
    node["desired"]["upgrade"] = json!({
        "channel": channel,
        "requested_at": crate::db::now_ms(),
        "from": from,
    });
}

pub async fn upgrade_node(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<UpgradeRequest>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let channel = upgrade_channel(&body.channel);
    let mut nodes = load_nodes_checked(&state)?;
    let node = nodes
        .get_mut(&node_id)
        .ok_or_else(|| ApiError::not_found("Node not found."))?;
    let owner = node["desired"]["owner"].as_str().unwrap_or("default");
    if user.role != "admin" && user.username != owner {
        return Err(ApiError::forbidden("You can only upgrade your own nodes."));
    }
    apply_upgrade(node, &channel);
    let view = node_view(node);
    save_nodes(&state, &nodes)?;
    Ok(Json(json!({ "node": view })))
}

pub async fn upgrade_nodes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<UpgradeRequest>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let channel = upgrade_channel(&body.channel);
    let mut nodes = load_nodes_checked(&state)?;
    let can_manage = |node: &Value| {
        user.role == "admin"
            || node["desired"]["owner"].as_str().unwrap_or("default") == user.username
    };
    let mut requested = Vec::new();
    let mut missing = Vec::new();
    let ids: Vec<String> = if body.ids.is_empty() {
        nodes
            .iter()
            .filter(|(_, node)| can_manage(node))
            .map(|(id, _)| id.clone())
            .collect()
    } else {
        body.ids.clone()
    };
    for id in &ids {
        match nodes.get(id) {
            Some(node) if !can_manage(node) => {
                return Err(ApiError::forbidden(
                    "You can only upgrade your own nodes.",
                ));
            }
            Some(_) => {}
            None => missing.push(id.clone()),
        }
    }
    for id in ids {
        if let Some(node) = nodes.get_mut(&id) {
            apply_upgrade(node, &channel);
            requested.push(id);
        }
    }
    save_nodes(&state, &nodes)?;
    Ok(Json(json!({
        "channel": channel,
        "requested": requested,
        "missing": missing,
    })))
}

pub async fn delete_node(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let mut nodes = load_nodes_checked(&state)?;
    let Some(node) = nodes.get(&node_id) else {
        return Err(ApiError::not_found("Node not found."));
    };
    let owner = node["desired"]["owner"].as_str().unwrap_or("default");
    if user.role != "admin" && owner != user.username {
        return Err(ApiError::forbidden("You can only remove your own nodes."));
    }
    nodes.remove(&node_id);
    save_nodes(&state, &nodes)?;
    let _ = state
        .db
        .execute("DELETE FROM node_manifests WHERE node_id = ?1", &[json!(node_id)]);
    Ok(Json(json!({"ok": true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_position_accepts_zip_and_zip_plus() {
        let position = normalize_map_position(Some(&json!({"postal_code": "10001-1234"})))
            .unwrap()
            .expect("valid position");
        assert_eq!(position["postal_code"], "10001-1234");
        assert_eq!(position["source"], "postal");
        assert!(position["updated_at"].as_f64().unwrap() > 0.0);

        let position = normalize_map_position(Some(&json!({"postal_code": "10001 1234"})))
            .unwrap()
            .expect("valid position");
        assert_eq!(position["postal_code"], "10001-1234");
    }

    #[test]
    fn map_position_rejects_coordinates_and_invalid_values() {
        assert!(normalize_map_position(None).unwrap().is_none());
        assert!(normalize_map_position(Some(&Value::Null)).unwrap().is_none());
        for invalid in [
            json!("10001"),
            json!({"lat": 40.7, "lon": -73.9}),
            json!({"postal_code": ""}),
            json!({"postal_code": "laptop"}),
            json!({"postal_code": "10001-123"}),
            json!({"postal_code": 10001}),
        ] {
            assert!(
                normalize_map_position(Some(&invalid)).is_err(),
                "expected rejection for {invalid}"
            );
        }
    }

    #[test]
    fn same_map_position_ignores_timestamp_and_detects_changes() {
        let a = json!({"postal_code": "10001-1234", "source": "postal", "updated_at": 100.0});
        let later = json!({"postal_code": "10001-1234", "source": "postal", "updated_at": 200.0});
        let moved = json!({"postal_code": "10001-5678", "source": "postal", "updated_at": 200.0});
        assert!(same_map_position(&a, &later));
        assert!(!same_map_position(&a, &moved));
    }

    #[test]
    fn normalize_desired_preserves_map_position_separately_from_location() {
        let desired = normalize_desired(&json!({
            "node_id": "node-a",
            "owner": "alice",
            "location": "10001-1234",
            "map_position": {"postal_code": "10001-5678"},
            "storage_dir": "/tmp/a",
            "bind_host": "0.0.0.0",
            "bind_port": 7363,
        }))
        .unwrap();
        assert_eq!(desired["location"], "10001");
        assert_eq!(desired["map_position"]["postal_code"], "10001-5678");

        let cleared = normalize_desired(&json!({
            "node_id": "node-a",
            "owner": "alice",
            "location": "10001",
            "map_position": null,
            "storage_dir": "/tmp/a",
            "bind_host": "0.0.0.0",
            "bind_port": 7363,
        }))
        .unwrap();
        assert_eq!(cleared["location"], "10001");
        assert!(cleared["map_position"].is_null());
    }

    #[test]
    fn redacting_other_nodes_hides_map_position() {
        let node = json!({
            "id": "secret-node",
            "name": "secret-name",
            "hostname": "secret-host",
            "version": "1",
            "registered_at": 1.0,
            "last_seen": now_secs(),
            "desired": {
                "node_id": "secret-node",
                "owner": "alice",
                "location": "10001",
                "map_position": {"postal_code": "10001-1234", "source": "postal"},
            },
            "status": {},
        });
        let redacted = redact_other_node(&node, 1, 1, false);
        assert!(redacted["desired"]["map_position"].is_null());
        assert!(!redacted.to_string().contains("10001-1234"));
    }

    #[test]
    fn rqlite_overview_reports_voters_and_warns_on_even_counts() {
        let status = json!({
            "store": {
                "leader": {"node_id": "node-a", "addr": "100.64.0.10:4002"},
                "raft": {"state": "Leader"},
                "nodes": [
                    {"id": "node-a", "addr": "100.64.0.10:4002", "suffrage": "voter"},
                    {"id": "node-b", "addr": "100.64.0.11:4002", "suffrage": "voter"},
                    {"id": "node-c", "addr": "100.64.0.12:4002", "suffrage": "non-voter"},
                ],
            }
        });
        let overview = rqlite_overview_from_status(&status);
        assert_eq!(overview["leader"], "node-a");
        assert_eq!(overview["voters"], 2);
        assert_eq!(overview["nodes"][0]["leader"], true);
        assert_eq!(overview["nodes"][2]["voter"], false);
        assert!(overview["warnings"][0]
            .as_str()
            .unwrap_or("")
            .contains("2 voting members"));
    }
}
