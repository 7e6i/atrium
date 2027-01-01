use crate::images::{image_by_id, images_json};
use crate::rates::{limit_value, num_f64, parse_rate_mbps};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use rusqlite::{params, Connection, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const INDEX_HTML: &[u8] = include_bytes!("../assets/static/index.html");
const STYLE_CSS: &[u8] = include_bytes!("../assets/static/style.css");
const APP_JS: &[u8] = include_bytes!("../assets/static/app.js");
const XTERM_CSS: &[u8] = include_bytes!("../assets/static/vendor/xterm.css");
const XTERM_JS: &[u8] = include_bytes!("../assets/static/vendor/xterm.js");
const ADDON_JS: &[u8] = include_bytes!("../assets/static/vendor/addon-fit.js");

const DEFAULT_PERMS: &str = r#"{"allow_containers":true,"allow_vms":false,"max_instances":2,"max_cpus":2,"max_memory_mb":2048,"max_disk_gb":20,"max_cpus_total":4,"max_memory_mb_total":4096,"max_disk_gb_total":40,"max_ingress_mbps":0,"max_egress_mbps":0,"allow_console":true,"allow_snapshots":true,"allowed_node_ids":[]}"#;

#[derive(Clone, Serialize)]
struct Job {
    id: String,
    #[serde(skip)]
    user_id: i64,
    kind: String,
    title: String,
    status: String,
    output: String,
    error: Option<String>,
    created_at: String,
    finished_at: Option<String>,
}

struct AppState {
    db: Mutex<Connection>,
    jobs: Mutex<HashMap<String, Job>>,
    http: ureq::Agent,
}

#[derive(Clone)]
struct User {
    id: i64,
    email: String,
    display_name: String,
    role: String,
    status: String,
    permissions_json: String,
    created_at: String,
}

#[derive(Clone)]
struct Node {
    id: i64,
    name: String,
    url: String,
    token: String,
    zone: String,
    status: String,
    bandwidth: Value,
    info: Value,
    last_seen_at: Option<String>,
    created_at: String,
}

#[derive(Clone)]
struct Instance {
    id: i64,
    node_id: i64,
    owner_user_id: i64,
    name: String,
    kind: String,
    image: String,
    spec_json: String,
    limits_json: String,
    created_at: String,
    node_name: String,
    owner_name: String,
}

#[derive(Debug)]
struct ApiErr {
    status: StatusCode,
    msg: String,
}

impl ApiErr {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self { status, msg: msg.into() }
    }
    fn bad(msg: impl Into<String>) -> Self { Self::new(StatusCode::BAD_REQUEST, msg) }
    fn not_found(msg: impl Into<String>) -> Self { Self::new(StatusCode::NOT_FOUND, msg) }
    fn forbidden(msg: impl Into<String>) -> Self { Self::new(StatusCode::FORBIDDEN, msg) }
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

fn sha256_hex(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_password(password: &str) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let mut out = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, 200_000, &mut out);
    let salt_hex = salt.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let hash_hex = out.iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!("pbkdf2_sha256$200000${salt_hex}${hash_hex}")
}

fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2_sha256" { return false; }
    let Ok(rounds) = parts[1].parse::<u32>() else { return false; };
    let bytes = |hex: &str| -> Option<Vec<u8>> {
        if hex.len() % 2 != 0 { return None; }
        (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()).collect()
    };
    let (Some(salt), Some(expected)) = (bytes(parts[2]), bytes(parts[3])) else { return false; };
    let mut out = vec![0u8; expected.len()];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, rounds, &mut out);
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&expected).unwrap_or_else(|_| unreachable!());
    let _ = mac;
    // constant-time compare
    let mut diff = 0u8;
    for (a, b) in out.iter().zip(expected.iter()) { diff |= a ^ b; }
    diff == 0
}

fn user_from_row(r: &Row) -> rusqlite::Result<User> {
    Ok(User {
        id: r.get("id")?, email: r.get("email")?, display_name: r.get("display_name")?,
        role: r.get("role")?, status: r.get("status")?, permissions_json: r.get("permissions_json")?,
        created_at: r.get("created_at")?,
    })
}

fn node_from_row(r: &Row) -> rusqlite::Result<Node> {
    let bw: String = r.get("bandwidth_json")?;
    let info: String = r.get("info_json")?;
    Ok(Node {
        id: r.get("id")?, name: r.get("name")?, url: r.get("url")?, token: r.get("token")?,
        zone: r.get("zone")?, status: r.get("status")?,
        bandwidth: serde_json::from_str(&bw).unwrap_or(json!({})),
        info: serde_json::from_str(&info).unwrap_or(json!({})),
        last_seen_at: r.get("last_seen_at")?, created_at: r.get("created_at")?,
    })
}

fn instance_from_row(r: &Row) -> rusqlite::Result<Instance> {
    Ok(Instance {
        id: r.get("id")?, node_id: r.get("node_id")?, owner_user_id: r.get("owner_user_id")?,
        name: r.get("name")?, kind: r.get("kind")?, image: r.get("image")?,
        spec_json: r.get("spec_json")?, limits_json: r.get("limits_json")?,
        created_at: r.get("created_at")?, node_name: r.get("node_name")?,
        owner_name: r.get("owner_name")?,
    })
}

fn public_user(u: &User) -> Value {
    let perms = if u.role == "owner" {
        json!({"all":true,"allow_containers":true,"allow_vms":true,"allow_console":true,"allow_snapshots":true,"unlimited":true})
    } else {
        normalize_permissions(serde_json::from_str(&u.permissions_json).ok().as_ref()).unwrap_or_else(|_| serde_json::from_str(DEFAULT_PERMS).unwrap())
    };
    json!({"id": u.id, "email": u.email, "display_name": u.display_name, "role": u.role, "status": u.status, "permissions": perms, "created_at": u.created_at})
}

fn public_node(n: &Node, online: Option<bool>) -> Value {
    let mut v = json!({
        "id": n.id, "name": n.name, "url": n.url, "zone": n.zone, "status": n.status,
        "bandwidth": n.bandwidth, "info": n.info, "last_seen_at": n.last_seen_at, "created_at": n.created_at
    });
    if let Some(o) = online { v["online"] = json!(o); }
    v
}

fn normalize_permissions(raw: Option<&Value>) -> Result<Value, String> {
    let mut perms: Value = serde_json::from_str(DEFAULT_PERMS).unwrap();
    let Some(obj) = raw.and_then(|r| r.as_object()) else { return Ok(perms); };
    for key in ["allow_containers", "allow_vms", "allow_console", "allow_snapshots"] {
        if let Some(v) = obj.get(key) { perms[key] = json!(v.as_bool().unwrap_or(false)); }
    }
    let bounds = [
        ("max_instances", 1i64, 100i64), ("max_cpus", 1, 64), ("max_memory_mb", 128, 65536),
        ("max_disk_gb", 2, 1000), ("max_cpus_total", 1, 512), ("max_memory_mb_total", 128, 262144),
        ("max_disk_gb_total", 2, 10000), ("max_ingress_mbps", 0, 100000), ("max_egress_mbps", 0, 100000),
    ];
    for (key, lo, hi) in bounds {
        if let Some(v) = obj.get(key) {
            if v.is_null() || v == "" { continue; }
            let n = v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .ok_or_else(|| format!("Permission '{key}' must be an integer."))?;
            if n < lo || n > hi { return Err(format!("Permission '{key}' must be between {lo} and {hi}.")); }
            perms[key] = json!(n);
        }
    }
    for (total, single) in [("max_cpus_total", "max_cpus"), ("max_memory_mb_total", "max_memory_mb"), ("max_disk_gb_total", "max_disk_gb")] {
        if perms[total].as_i64().unwrap_or(0) < perms[single].as_i64().unwrap_or(0) {
            perms[total] = perms[single].clone();
        }
    }
    if let Some(arr) = obj.get("allowed_node_ids").and_then(|v| v.as_array()) {
        let mut ids: Vec<i64> = vec![];
        for v in arr {
            if let Some(id) = v.as_i64() { if !ids.contains(&id) { ids.push(id); } }
        }
        perms["allowed_node_ids"] = json!(ids);
    }
    Ok(perms)
}

fn guest_perms(u: &User) -> Value {
    normalize_permissions(serde_json::from_str(&u.permissions_json).ok().as_ref())
        .unwrap_or_else(|_| serde_json::from_str(DEFAULT_PERMS).unwrap())
}

fn ok_json(v: Value) -> Response { (StatusCode::OK, Json(v)).into_response() }
fn err_resp(status: StatusCode, msg: &str) -> Response { (status, Json(json!({"ok": false, "error": msg}))).into_response() }
fn api_result(r: Result<Value, ApiErr>, status: StatusCode) -> Response {
    match r { Ok(v) => (status, Json(v)).into_response(), Err(e) => err_resp(e.status, &e.msg) }
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get("cookie")?.to_str().ok()?;
    for part in cookie.split(';') {
        if let Some(v) = part.trim().strip_prefix("atrium_session=") {
            return Some(v.to_string());
        }
    }
    None
}

fn current_user(state: &AppState, headers: &HeaderMap) -> Option<User> {
    let token = cookie_token(headers)?;
    let conn = state.db.lock().unwrap();
    let row = conn.query_row(
        "SELECT s.expires_at, u.* FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ?",
        params![sha256_hex(&token)],
        |r| {
            let expires: String = r.get("expires_at")?;
            let u = user_from_row(r)?;
            Ok((expires, u))
        },
    ).ok()?;
    let (expires, user) = row;
    let exp = chrono::DateTime::parse_from_rfc3339(&expires).ok()?;
    if exp <= chrono::Utc::now() || user.status != "active" { return None; }
    Some(user)
}

fn require_user(state: &AppState, headers: &HeaderMap) -> Result<User, ApiErr> {
    current_user(state, headers).ok_or_else(|| ApiErr::new(StatusCode::UNAUTHORIZED, "Authentication required."))
}

fn require_owner(state: &AppState, headers: &HeaderMap) -> Result<User, ApiErr> {
    let u = require_user(state, headers)?;
    if u.role != "owner" { return Err(ApiErr::forbidden("Owner (mesh admin) permission required.")); }
    Ok(u)
}

fn set_cookie_response(mut resp: Response, token: &str) -> Response {
    let value = format!("atrium_session={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age=604800");
    if let Ok(v) = axum::http::HeaderValue::from_str(&value) { resp.headers_mut().insert("set-cookie", v); }
    resp
}

fn clear_cookie_response(mut resp: Response) -> Response {
    let value = "atrium_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0";
    if let Ok(v) = axum::http::HeaderValue::from_str(value) { resp.headers_mut().insert("set-cookie", v); }
    resp
}

fn setup_required(state: &AppState) -> bool {
    let conn = state.db.lock().unwrap();
    let mesh = conn.query_row("SELECT id FROM mesh WHERE id = 1", [], |r| r.get::<_, i64>(0)).ok();
    let owner = conn.query_row("SELECT id FROM users WHERE role = 'owner' LIMIT 1", [], |r| r.get::<_, i64>(0)).ok();
    mesh.is_none() || owner.is_none()
}

fn mesh_info(state: &AppState) -> Value {
    let conn = state.db.lock().unwrap();
    conn.query_row("SELECT name, created_at FROM mesh WHERE id = 1", [], |r| {
        Ok(json!({"name": r.get::<_, String>(0)?, "created_at": r.get::<_, String>(1)?}))
    }).unwrap_or_else(|_| json!({}))
}

fn create_session(conn: &Connection, user_id: i64) -> String {
    let token = random_token(32);
    let expires = (chrono::Utc::now() + chrono::Duration::days(7)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let _ = conn.execute("INSERT INTO sessions (token_hash, user_id, expires_at, created_at) VALUES (?, ?, ?, ?)",
        params![sha256_hex(&token), user_id, expires, now_iso()]);
    token
}

// ---------------------------------------------------------------------------
// Device HTTP + domain helpers
// ---------------------------------------------------------------------------
fn device_req(http: &ureq::Agent, node: &Node, method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> Result<Value, String> {
    let url = format!("{}{}", node.url.trim_end_matches('/'), path);
    let agent: ureq::Agent = http.clone();
    let _ = timeout;
    let mut req = agent.request(method, &url).set("Authorization", &format!("Bearer {}", node.token));
    let result = match body {
        Some(b) => req.send_json(b.clone()),
        None => req.call(),
    };
    match result {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("Node returned invalid JSON: {e}")),
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            let msg = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["error"].as_str().map(String::from))
                .unwrap_or_else(|| format!("Node '{}' returned HTTP {code}", node.name));
            Err(msg)
        }
        Err(e) => Err(format!("Cannot reach node '{}': {e}", node.name)),
    }
}

fn get_nodes(conn: &Connection) -> Result<Vec<Node>, ApiErr> {
    let mut stmt = conn.prepare("SELECT * FROM nodes ORDER BY name").map_err(|e| ApiErr::bad(e.to_string()))?;
    let rows = stmt.query_map([], node_from_row).map_err(|e| ApiErr::bad(e.to_string()))?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

fn get_node(conn: &Connection, id: i64) -> Result<Node, ApiErr> {
    conn.query_row("SELECT * FROM nodes WHERE id = ?", params![id], node_from_row)
        .map_err(|_| ApiErr::not_found("Node not found."))
}

fn get_instance(conn: &Connection, name: &str) -> Result<Instance, ApiErr> {
    conn.query_row(
        "SELECT i.*, n.name AS node_name, u.display_name AS owner_name FROM instances i JOIN nodes n ON n.id = i.node_id JOIN users u ON u.id = i.owner_user_id WHERE i.name = ?",
        params![name], instance_from_row,
    ).map_err(|_| ApiErr::not_found(format!("No instance named '{name}'.")))
}

fn access_instance(conn: &Connection, user: &User, name: &str, permission: Option<&str>) -> Result<(Instance, Node), ApiErr> {
    let inst = get_instance(conn, name)?;
    if user.role != "owner" && inst.owner_user_id != user.id {
        return Err(ApiErr::not_found(format!("No instance named '{name}'.")));
    }
    if let Some(perm) = permission {
        if user.role != "owner" && guest_perms(user)[perm] != true {
            return Err(ApiErr::forbidden("You do not have permission to do that."));
        }
    }
    let node = get_node(conn, inst.node_id)?;
    Ok((inst, node))
}

fn node_bw(node: &Node) -> (f64, f64) {
    (num_f64(&node.bandwidth, "ingress_mbps", 0.0), num_f64(&node.bandwidth, "egress_mbps", 0.0))
}

fn node_alloc(conn: &Connection, node_id: i64, exclude: Option<&str>) -> (f64, f64) {
    let mut ingress = 0.0;
    let mut egress = 0.0;
    if let Ok(mut stmt) = conn.prepare("SELECT name, limits_json FROM instances WHERE node_id = ?") {
        if let Ok(rows) = stmt.query_map(params![node_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (name, lim) in rows.flatten() {
                if exclude == Some(name.as_str()) { continue; }
                let v: Value = serde_json::from_str(&lim).unwrap_or(json!({}));
                ingress += num_f64(&v, "ingress_mbps", 0.0);
                egress += num_f64(&v, "egress_mbps", 0.0);
            }
        }
    }
    (ingress, egress)
}

fn resolve_bw(req_i: f64, req_e: f64, perms: Option<&Value>, node: &Node, used_i: f64, used_e: f64) -> Result<(f64, f64), ApiErr> {
    let (bud_i, bud_e) = node_bw(node);
    let cap_i = perms.map(|p| num_f64(p, "max_ingress_mbps", 0.0)).unwrap_or(0.0);
    let cap_e = perms.map(|p| num_f64(p, "max_egress_mbps", 0.0)).unwrap_or(0.0);
    let one = |mut req: f64, cap: f64, used: f64, budget: f64, label: &str| -> Result<f64, ApiErr> {
        if cap > 0.0 {
            if req <= 0.0 { req = cap; }
            else if req > cap + 1e-9 { return Err(ApiErr::forbidden(format!("Requested {label} limit {req} Mbps exceeds your per-instance allowance ({cap} Mbps)."))); }
        }
        if budget > 0.0 {
            let remaining = (budget - used).max(0.0);
            if req <= 0.0 {
                req = remaining;
                if req <= 0.0 { return Err(ApiErr::new(StatusCode::CONFLICT, format!("No {label} bandwidth budget remaining on node '{}' ({budget} Mbps total). Ask the mesh admin to adjust the budget.", node.name))); }
            } else if req > remaining + 1e-9 {
                return Err(ApiErr::conflict(format!("Requested {label} limit {req} Mbps exceeds the remaining node budget ({remaining} Mbps of {budget} Mbps).")));
            }
        }
        Ok(req)
    };
    Ok((one(req_i, cap_i, used_i, bud_i, "download")?, one(req_e, cap_e, used_e, bud_e, "upload")?))
}

impl ApiErr {
    fn conflict(msg: impl Into<String>) -> Self { Self::new(StatusCode::CONFLICT, msg) }
}

fn create_audit(conn: &Connection, actor: Option<i64>, action: &str, details: Value) {
    let _ = conn.execute("INSERT INTO audit (actor_user_id, action, details_json, created_at) VALUES (?, ?, ?, ?)",
        params![actor, action, details.to_string(), now_iso()]);
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------
fn new_job(state: &Arc<AppState>, user_id: i64, kind: &str, title: String, fut: impl std::future::Future<Output = Result<String, String>> + Send + 'static) -> Job {
    let job = Job {
        id: random_hex(6), user_id, kind: kind.to_string(), title,
        status: "running".into(), output: String::new(), error: None,
        created_at: now_iso(), finished_at: None,
    };
    state.jobs.lock().unwrap().insert(job.id.clone(), job.clone());
    let state2 = state.clone();
    let id = job.id.clone();
    tokio::spawn(async move {
        let result = fut.await;
        let mut jobs = state2.jobs.lock().unwrap();
        if let Some(j) = jobs.get_mut(&id) {
            match result {
                Ok(out) => { j.status = "success".into(); j.output = out; }
                Err(e) => { j.status = "error".into(); j.error = Some(e); }
            }
            j.finished_at = Some(now_iso());
        }
    });
    job
}

// ---------------------------------------------------------------------------
// Overview
// ---------------------------------------------------------------------------
fn build_overview(state: &AppState, user: &User) -> Result<Value, ApiErr> {
    let nodes = { let conn = state.db.lock().unwrap(); get_nodes(&conn)? };
    let mut live_by_node: HashMap<i64, (bool, Vec<Value>)> = HashMap::new();
    for node in &nodes {
        let mut online = false;
        let mut live: Vec<Value> = vec![];
        if let Ok(info) = device_req(&state.http, node, "GET", "/api/info", None, Duration::from_secs(3)) {
            let conn = state.db.lock().unwrap();
            let _ = conn.execute("UPDATE nodes SET info_json = ?, last_seen_at = ? WHERE id = ?", params![info.to_string(), now_iso(), node.id]);
            online = true;
            drop(conn);
            if let Ok(resp) = device_req(&state.http, node, "GET", "/api/instances", None, Duration::from_secs(4)) {
                live = resp["instances"].as_array().cloned().unwrap_or_default();
            } else { online = false; }
        }
        live_by_node.insert(node.id, (online, live));
    }
    {
        let conn = state.db.lock().unwrap();
        let owner_id: Option<i64> = conn.query_row("SELECT id FROM users WHERE role = 'owner' LIMIT 1", [], |r| r.get(0)).ok();
        if user.role == "owner" {
            if let Some(owner_id) = owner_id {
                let mut known: Vec<String> = conn.prepare("SELECT name FROM instances").ok()
                    .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(0)).ok().map(|rows| rows.flatten().collect())).unwrap_or_default();
                for node in &nodes {
                    let (online, live) = live_by_node.get(&node.id).cloned().unwrap_or((false, vec![]));
                    if !online { continue; }
                    for inst in live {
                        let Some(name) = inst["name"].as_str() else { continue; };
                        if known.iter().any(|k| k == name) { continue; }
                        let mem_mb = parse_mem_mb(inst["memory"].as_str().unwrap_or(""));
                        let disk_gb = parse_disk_gb(inst["disk"].as_str().unwrap_or(""));
                        let cpus = inst["cpu"].as_str().and_then(|s| s.parse::<i64>().ok()).unwrap_or(1);
                        let spec = json!({"cpus": cpus, "memory_mb": mem_mb, "disk_gb": disk_gb});
                        let limits = json!({"ingress_mbps": num_f64(&inst, "ingress_mbps", 0.0), "egress_mbps": num_f64(&inst, "egress_mbps", 0.0)});
                        let _ = conn.execute(
                            "INSERT OR IGNORE INTO instances (node_id, owner_user_id, name, kind, image, spec_json, limits_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                            params![node.id, owner_id, name, inst["kind"].as_str().unwrap_or("container"), inst["image"].as_str().unwrap_or(""), spec.to_string(), limits.to_string(), inst["created_at"].as_str().unwrap_or(&now_iso())],
                        );
                        known.push(name.to_string());
                    }
                }
            }
        }
    }
    let mut instances: Vec<Value> = vec![];
    {
        let conn = state.db.lock().unwrap();
        let mut stmt = conn.prepare("SELECT i.*, n.name AS node_name, u.display_name AS owner_name FROM instances i JOIN nodes n ON n.id = i.node_id JOIN users u ON u.id = i.owner_user_id ORDER BY i.name").map_err(|e| ApiErr::bad(e.to_string()))?;
        let rows: Vec<Instance> = stmt.query_map([], instance_from_row).map_err(|e| ApiErr::bad(e.to_string()))?.flatten().collect();
        for row in rows {
            let (online, live) = live_by_node.get(&row.node_id).cloned().unwrap_or((false, vec![]));
            let found = live.iter().find(|x| x["name"] == row.name);
            if online && found.is_none() {
                let _ = conn.execute("DELETE FROM instances WHERE id = ?", params![row.id]);
                continue;
            }
            if user.role != "owner" && row.owner_user_id != user.id { continue; }
            let spec: Value = serde_json::from_str(&row.spec_json).unwrap_or(json!({}));
            let limits: Value = serde_json::from_str(&row.limits_json).unwrap_or(json!({}));
            let mut item = json!({
                "id": row.id, "name": row.name, "node_id": row.node_id, "node_name": row.node_name,
                "owner_user_id": row.owner_user_id, "owner_name": row.owner_name, "kind": row.kind,
                "image": row.image, "spec": spec, "limits": limits,
                "ingress_mbps": num_f64(&limits, "ingress_mbps", 0.0), "egress_mbps": num_f64(&limits, "egress_mbps", 0.0),
                "created_at": row.created_at, "status": "node offline", "ips": [], "snapshot_count": 0
            });
            if let Some(m) = found {
                item["status"] = m["status"].clone();
                item["ips"] = m["ips"].clone();
                item["description"] = m["description"].clone();
                item["image_desc"] = m["image"].clone();
                if !m["cpu"].as_str().unwrap_or("").is_empty() { item["cpu"] = m["cpu"].clone(); }
                if !m["memory"].as_str().unwrap_or("").is_empty() { item["memory"] = m["memory"].clone(); }
                if !m["disk"].as_str().unwrap_or("").is_empty() { item["disk"] = m["disk"].clone(); }
                item["ingress_mbps"] = json!(num_f64(m, "ingress_mbps", num_f64(&limits, "ingress_mbps", 0.0)));
                item["egress_mbps"] = json!(num_f64(m, "egress_mbps", num_f64(&limits, "egress_mbps", 0.0)));
                item["snapshot_count"] = json!(m["snapshot_count"].as_u64().unwrap_or(0) as i64);
            }
            instances.push(item);
        }
    }
    let total = instances.len();
    let running = instances.iter().filter(|i| i["status"].as_str().unwrap_or("").eq_ignore_ascii_case("running")).count();
    let containers = instances.iter().filter(|i| i["kind"] == "container").count();
    let vms = instances.iter().filter(|i| i["kind"] == "vm").count();
    let mut out_nodes = vec![];
    let mut guest_count = Value::Null;
    if user.role == "owner" {
        for node in &nodes {
            let online = live_by_node.get(&node.id).map(|x| x.0).unwrap_or(false);
            out_nodes.push(public_node(node, Some(online)));
        }
        let conn = state.db.lock().unwrap();
        guest_count = json!(conn.query_row("SELECT COUNT(*) FROM users WHERE role = 'guest'", [], |r| r.get::<_, i64>(0)).unwrap_or(0));
    }
    Ok(json!({
        "mesh": mesh_info(state),
        "user": public_user(user),
        "images": images_json(),
        "nodes": out_nodes,
        "instances": instances,
        "counts": {"total": total, "running": running, "containers": containers, "vms": vms},
        "guest_count": guest_count,
        "server_time": now_iso()
    }))
}

fn parse_mem_mb(s: &str) -> i64 {
    let lower = s.trim().to_lowercase();
    if let Some(v) = lower.strip_suffix("gib").or_else(|| lower.strip_suffix("gb")) {
        return (v.trim().parse::<f64>().unwrap_or(0.0) * 1024.0) as i64;
    }
    if let Some(v) = lower.strip_suffix("mib").or_else(|| lower.strip_suffix("mb")) {
        return v.trim().parse::<f64>().unwrap_or(0.0) as i64;
    }
    0
}
fn parse_disk_gb(s: &str) -> i64 {
    let lower = s.trim().to_lowercase();
    if let Some(v) = lower.strip_suffix("gib").or_else(|| lower.strip_suffix("gb")) {
        return v.trim().parse::<f64>().unwrap_or(0.0) as i64;
    }
    if let Some(v) = lower.strip_suffix("mib").or_else(|| lower.strip_suffix("mb")) {
        return (v.trim().parse::<f64>().unwrap_or(0.0) / 1024.0) as i64;
    }
    0
}

// ---------------------------------------------------------------------------
// Auth handlers
// ---------------------------------------------------------------------------
async fn health() -> Response { ok_json(json!({"ok": true, "status": "ok", "version": env!("CARGO_PKG_VERSION")})) }

async fn auth_me(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let user = current_user(&state, &headers);
    ok_json(json!({
        "ok": true,
        "setup_required": setup_required(&state),
        "mesh": mesh_info(&state),
        "user": user.as_ref().map(public_user)
    }))
}

async fn setup_post(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    if !setup_required(&state) { return err_resp(StatusCode::CONFLICT, "This mesh is already set up."); }
    let mesh_name = payload["mesh_name"].as_str().unwrap_or("").trim().to_string();
    if mesh_name.is_empty() || mesh_name.len() > 64 { return err_resp(StatusCode::BAD_REQUEST, "Mesh name must be between 1 and 64 characters."); }
    let email = payload["email"].as_str().unwrap_or("").trim().to_lowercase();
    if !email.contains('@') || !email.contains('.') { return err_resp(StatusCode::BAD_REQUEST, "Enter a valid email address for the owner account."); }
    let display_name = payload["display_name"].as_str().unwrap_or("").trim().to_string();
    let display_name = if display_name.is_empty() { email.split('@').next().unwrap_or("owner").to_string() } else { display_name };
    let password = payload["password"].as_str().unwrap_or("");
    if password.len() < 8 { return err_resp(StatusCode::BAD_REQUEST, "Password must be at least 8 characters."); }
    let conn = state.db.lock().unwrap();
    if conn.execute("INSERT INTO mesh (id, name, created_at) VALUES (1, ?, ?)", params![mesh_name, now_iso()]).is_err() {
        return err_resp(StatusCode::CONFLICT, "This mesh is already set up.");
    }
    let _ = conn.execute("INSERT INTO users (email, display_name, password_hash, role, status, permissions_json, created_at) VALUES (?, ?, ?, 'owner', 'active', '{}', ?)",
        params![email, display_name, hash_password(password), now_iso()]);
    let user_id = conn.last_insert_rowid();
    let token = create_session(&conn, user_id);
    let user = conn.query_row("SELECT * FROM users WHERE id = ?", params![user_id], user_from_row).ok();
    drop(conn);
    let resp = ok_json(json!({"ok": true, "user": user.as_ref().map(public_user), "mesh": mesh_info(&state)}));
    set_cookie_response(resp, &token)
}

async fn login_post(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let email = payload["email"].as_str().unwrap_or("").trim().to_lowercase();
    let password = payload["password"].as_str().unwrap_or("");
    let conn = state.db.lock().unwrap();
    let row = conn.query_row("SELECT * FROM users WHERE email = ?", params![email], |r| Ok((user_from_row(r)?, r.get::<_, String>("password_hash")?))).ok();
    let Some((user, hash)) = row else { return err_resp(StatusCode::UNAUTHORIZED, "Invalid email or password."); };
    if !verify_password(password, &hash) { return err_resp(StatusCode::UNAUTHORIZED, "Invalid email or password."); }
    if user.status != "active" { return err_resp(StatusCode::FORBIDDEN, "This account has been suspended."); }
    let token = create_session(&conn, user.id);
    drop(conn);
    let resp = ok_json(json!({"ok": true, "user": public_user(&user), "mesh": mesh_info(&state)}));
    set_cookie_response(resp, &token)
}

async fn logout_post(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_token(&headers) {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute("DELETE FROM sessions WHERE token_hash = ?", params![sha256_hex(&token)]);
    }
    clear_cookie_response(ok_json(json!({"ok": true})))
}

async fn invite_get(State(state): State<Arc<AppState>>, Path(token): Path<String>) -> Response {
    let conn = state.db.lock().unwrap();
    let row = conn.query_row("SELECT * FROM invites WHERE token_hash = ?", params![sha256_hex(&token)], |r| {
        Ok((r.get::<_, Option<String>>("email")?, r.get::<_, String>("permissions_json")?, r.get::<_, String>("expires_at")?, r.get::<_, Option<i64>>("used_by")?))
    }).ok();
    drop(conn);
    let Some((email, perms_json, expires_at, used_by)) = row else { return err_resp(StatusCode::NOT_FOUND, "Invite not found."); };
    if used_by.is_some() { return err_resp(StatusCode::GONE, "This invite has already been used."); }
    let expired = chrono::DateTime::parse_from_rfc3339(&expires_at).map(|d| d <= chrono::Utc::now()).unwrap_or(true);
    if expired { return err_resp(StatusCode::GONE, "This invite has expired."); }
    let perms: Value = serde_json::from_str(&perms_json).unwrap_or(json!({}));
    ok_json(json!({"ok": true, "invite": {"mesh_name": mesh_info(&state)["name"], "email": email, "permissions": perms, "expires_at": expires_at}}))
}

async fn invite_accept(State(state): State<Arc<AppState>>, Path(token): Path<String>, Json(payload): Json<Value>) -> Response {
    let conn = state.db.lock().unwrap();
    let row = conn.query_row("SELECT * FROM invites WHERE token_hash = ?", params![sha256_hex(&token)], |r| {
        Ok((r.get::<_, i64>("id")?, r.get::<_, Option<String>>("email")?, r.get::<_, String>("permissions_json")?, r.get::<_, String>("expires_at")?, r.get::<_, Option<i64>>("used_by")?))
    }).ok();
    let Some((invite_id, inv_email, perms_json, expires_at, used_by)) = row else { return err_resp(StatusCode::NOT_FOUND, "Invite not found."); };
    if used_by.is_some() { return err_resp(StatusCode::GONE, "This invite has already been used."); }
    let expired = chrono::DateTime::parse_from_rfc3339(&expires_at).map(|d| d <= chrono::Utc::now()).unwrap_or(true);
    if expired { return err_resp(StatusCode::GONE, "This invite has expired."); }
    let email = inv_email.unwrap_or_else(|| payload["email"].as_str().unwrap_or("").trim().to_lowercase());
    if !email.contains('@') || !email.contains('.') { return err_resp(StatusCode::BAD_REQUEST, "Enter a valid email address."); }
    let display_name = payload["display_name"].as_str().unwrap_or("").trim().to_string();
    let display_name = if display_name.is_empty() { email.split('@').next().unwrap_or("guest").to_string() } else { display_name };
    let password = payload["password"].as_str().unwrap_or("");
    if password.len() < 8 { return err_resp(StatusCode::BAD_REQUEST, "Password must be at least 8 characters."); }
    if conn.query_row("SELECT id FROM users WHERE email = ?", params![email], |r| r.get::<_, i64>(0)).is_ok() {
        return err_resp(StatusCode::CONFLICT, "An account with that email already exists on this mesh.");
    }
    let perms = normalize_permissions(serde_json::from_str(&perms_json).ok().as_ref()).unwrap_or_else(|_| serde_json::from_str(DEFAULT_PERMS).unwrap());
    let _ = conn.execute("INSERT INTO users (email, display_name, password_hash, role, status, permissions_json, created_at) VALUES (?, ?, ?, 'guest', 'active', ?, ?)",
        params![email, display_name, hash_password(password), perms.to_string(), now_iso()]);
    let user_id = conn.last_insert_rowid();
    let _ = conn.execute("UPDATE invites SET used_at = ?, used_by = ? WHERE id = ?", params![now_iso(), user_id, invite_id]);
    let token = create_session(&conn, user_id);
    let user = conn.query_row("SELECT * FROM users WHERE id = ?", params![user_id], user_from_row).ok();
    create_audit(&conn, Some(user_id), "invite.accept", json!({"email": email}));
    drop(conn);
    let resp = ok_json(json!({"ok": true, "user": user.as_ref().map(public_user), "mesh": mesh_info(&state)}));
    set_cookie_response(resp, &token)
}

// ---------------------------------------------------------------------------
// Overview / nodes / invites / users API
// ---------------------------------------------------------------------------
async fn overview_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match require_user(&state, &headers) {
        Ok(user) => match build_overview(&state, &user) {
            Ok(mut v) => { v["ok"] = json!(true); v["setup_required"] = json!(setup_required(&state)); ok_json(v) }
            Err(e) => err_resp(e.status, &e.msg),
        },
        Err(e) => err_resp(e.status, &e.msg),
    }
}

async fn nodes_post(State(state): State<Arc<AppState>>, headers: HeaderMap, Json(payload): Json<Value>) -> Response {
    let owner = match require_owner(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let name = payload["name"].as_str().unwrap_or("").trim().to_string();
    let valid_name = !name.is_empty() && name.len() <= 51 && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !valid_name { return err_resp(StatusCode::BAD_REQUEST, "Node name may use letters, numbers, dots, underscores and hyphens."); }
    let url = payload["url"].as_str().unwrap_or("").trim().trim_end_matches('/').to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") { return err_resp(StatusCode::BAD_REQUEST, "Node URL must start with http:// or https://."); }
    let token = payload["token"].as_str().unwrap_or("").trim().to_string();
    if token.len() < 16 { return err_resp(StatusCode::BAD_REQUEST, "Node token looks too short (copy it from the node's node.json)."); }
    let zone = payload["zone"].as_str().unwrap_or("").trim().chars().take(64).collect::<String>();
    let ingress = match limit_value(payload.get("ingress_mbps"), "Download budget") { Ok(v) => v, Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) };
    let egress = match limit_value(payload.get("egress_mbps"), "Upload budget") { Ok(v) => v, Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) };
    let probe = Node { id: 0, name: name.clone(), url: url.clone(), token: token.clone(), zone: zone.clone(), status: "active".into(), bandwidth: json!({}), info: json!({}), last_seen_at: None, created_at: now_iso() };
    let info = match device_req(&state.http, &probe, "GET", "/api/info", None, Duration::from_secs(10)) {
        Ok(v) => v, Err(e) => return err_resp(StatusCode::BAD_GATEWAY, &format!("Could not verify node: {e}")),
    };
    let conn = state.db.lock().unwrap();
    let res = conn.execute("INSERT INTO nodes (name, url, token, zone, bandwidth_json, info_json, last_seen_at, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![name, url, token, zone, json!({"ingress_mbps": ingress, "egress_mbps": egress}).to_string(), info.to_string(), now_iso(), now_iso()]);
    if res.is_err() { return err_resp(StatusCode::CONFLICT, &format!("A node named '{name}' already exists.")); }
    let id = conn.last_insert_rowid();
    let node = get_node(&conn, id).unwrap();
    create_audit(&conn, Some(owner.id), "node.add", json!({"node": name}));
    drop(conn);
    (StatusCode::CREATED, Json(json!({"ok": true, "node": public_node(&node, Some(true))}))).into_response()
}

async fn node_update(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<i64>, Json(payload): Json<Value>) -> Response {
    let owner = match require_owner(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let conn = state.db.lock().unwrap();
    let a = match get_node(&conn, id) { Ok(n) => n, Err(e) => return err_resp(e.status, &e.msg) };
    drop(conn);
    let url = payload["url"].as_str().map(|s| s.trim().trim_end_matches('/').to_string()).unwrap_or_else(|| a.url.clone());
    if !url.starts_with("http://") && !url.starts_with("https://") { return err_resp(StatusCode::BAD_REQUEST, "Node URL must start with http:// or https://."); }
    let token = payload["token"].as_str().map(String::from).unwrap_or_else(|| a.token.clone());
    let zone = payload["zone"].as_str().map(|s| s.chars().take(64).collect::<String>()).unwrap_or_else(|| a.zone.clone());
    let mut bw = a.bandwidth.clone();
    if payload.get("ingress_mbps").is_some() {
        match limit_value(payload.get("ingress_mbps"), "Download budget") { Ok(v) => bw["ingress_mbps"] = json!(v), Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) }
    }
    if payload.get("egress_mbps").is_some() {
        match limit_value(payload.get("egress_mbps"), "Upload budget") { Ok(v) => bw["egress_mbps"] = json!(v), Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) }
    }
    let mut info = a.info.clone();
    if url != a.url || token != a.token {
        let probe = Node { url: url.clone(), token: token.clone(), ..a.clone() };
        match device_req(&state.http, &probe, "GET", "/api/info", None, Duration::from_secs(10)) {
            Ok(v) => info = v, Err(e) => return err_resp(StatusCode::BAD_GATEWAY, &format!("Could not verify node: {e}")),
        }
    }
    let conn = state.db.lock().unwrap();
    let _ = conn.execute("UPDATE nodes SET url = ?, token = ?, zone = ?, bandwidth_json = ?, info_json = ? WHERE id = ?",
        params![url, token, zone, bw.to_string(), info.to_string(), id]);
    let node = get_node(&conn, id).unwrap();
    create_audit(&conn, Some(owner.id), "node.update", json!({"node": node.name}));
    drop(conn);
    ok_json(json!({"ok": true, "node": public_node(&node, Some(true))}))
}

async fn node_delete(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    let owner = match require_owner(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let conn = state.db.lock().unwrap();
    let name: Option<String> = conn.query_row("SELECT name FROM nodes WHERE id = ?", params![id], |r| r.get(0)).ok();
    if name.is_none() { return err_resp(StatusCode::NOT_FOUND, "Node not found."); }
    let _ = conn.execute("DELETE FROM nodes WHERE id = ?", params![id]);
    create_audit(&conn, Some(owner.id), "node.remove", json!({"node": name}));
    ok_json(json!({"ok": true}))
}

async fn invites_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match require_owner(&state, &headers) { Ok(_) => {}, Err(e) => return err_resp(e.status, &e.msg) }
    let conn = state.db.lock().unwrap();
    let mut stmt = match conn.prepare("SELECT i.*, u.display_name AS used_by_name FROM invites i LEFT JOIN users u ON u.id = i.used_by ORDER BY i.id DESC") { Ok(s) => s, Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()) };
    let rows = stmt.query_map([], |r| {
        let perms: String = r.get("permissions_json")?;
        let expires: String = r.get("expires_at")?;
        let used_by: Option<i64> = r.get("used_by")?;
        let valid = used_by.is_none() && chrono::DateTime::parse_from_rfc3339(&expires).map(|d| d > chrono::Utc::now()).unwrap_or(false);
        Ok(json!({
            "id": r.get::<_, i64>("id")?, "email": r.get::<_, Option<String>>("email")?, "role": r.get::<_, String>("role")?,
            "permissions": serde_json::from_str::<Value>(&perms).unwrap_or(json!({})), "expires_at": expires,
            "used_at": r.get::<_, Option<String>>("used_at")?, "used_by": used_by, "used_by_name": r.get::<_, Option<String>>("used_by_name")?,
            "valid": valid, "created_at": r.get::<_, String>("created_at")?
        }))
    }).ok().map(|rows| rows.flatten().collect::<Vec<_>>()).unwrap_or_default();
    ok_json(json!({"ok": true, "invites": rows}))
}

async fn invites_post(State(state): State<Arc<AppState>>, headers: HeaderMap, Json(payload): Json<Value>) -> Response {
    let owner = match require_owner(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let email = payload["email"].as_str().unwrap_or("").trim().to_lowercase();
    let email = if email.is_empty() { None } else { Some(email) };
    if let Some(e) = &email { if !e.contains('@') || !e.contains('.') { return err_resp(StatusCode::BAD_REQUEST, "Invalid email address."); } }
    let hours = payload["expires_hours"].as_i64().unwrap_or(72);
    if !(1..=720).contains(&hours) { return err_resp(StatusCode::BAD_REQUEST, "Invite expiry must be between 1 and 720 hours."); }
    let perms = match normalize_permissions(payload.get("permissions")) { Ok(v) => v, Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) };
    let token = random_token(24);
    let expires = (chrono::Utc::now() + chrono::Duration::hours(hours)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let conn = state.db.lock().unwrap();
    let _ = conn.execute("INSERT INTO invites (token_hash, email, role, permissions_json, expires_at, created_by, created_at) VALUES (?, ?, 'guest', ?, ?, ?, ?)",
        params![sha256_hex(&token), email, perms.to_string(), expires, owner.id, now_iso()]);
    let id = conn.last_insert_rowid();
    create_audit(&conn, Some(owner.id), "invite.create", json!({"email": email}));
    drop(conn);
    (StatusCode::CREATED, Json(json!({"ok": true, "invite": {"id": id, "token": token, "accept_url": format!("/invite/{token}"), "email": email, "role": "guest", "permissions": perms, "expires_at": expires}}))).into_response()
}

async fn invite_delete(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    match require_owner(&state, &headers) { Ok(_) => {}, Err(e) => return err_resp(e.status, &e.msg) }
    let conn = state.db.lock().unwrap();
    let _ = conn.execute("DELETE FROM invites WHERE id = ?", params![id]);
    ok_json(json!({"ok": true}))
}

async fn users_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match require_owner(&state, &headers) { Ok(_) => {}, Err(e) => return err_resp(e.status, &e.msg) }
    let conn = state.db.lock().unwrap();
    let mut stmt = match conn.prepare("SELECT * FROM users ORDER BY id") { Ok(s) => s, Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()) };
    let users: Vec<User> = stmt.query_map([], user_from_row).ok().map(|r| r.flatten().collect()).unwrap_or_default();
    let mut out = vec![];
    for u in users {
        let mut item = public_user(&u);
        if u.role == "guest" {
            item["instance_count"] = json!(conn.query_row("SELECT COUNT(*) FROM instances WHERE owner_user_id = ?", params![u.id], |r| r.get::<_, i64>(0)).unwrap_or(0));
        }
        out.push(item);
    }
    ok_json(json!({"ok": true, "users": out}))
}

async fn user_update(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<i64>, Json(payload): Json<Value>) -> Response {
    let owner = match require_owner(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let conn = state.db.lock().unwrap();
    let target = match conn.query_row("SELECT * FROM users WHERE id = ?", params![id], user_from_row) { Ok(u) => u, Err(_) => return err_resp(StatusCode::NOT_FOUND, "User not found.") };
    if target.role == "owner" { return err_resp(StatusCode::BAD_REQUEST, "The mesh owner account cannot be modified here."); }
    let perms = if payload.get("permissions").is_some() {
        match normalize_permissions(payload.get("permissions")) { Ok(v) => v.to_string(), Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) }
    } else { target.permissions_json.clone() };
    let status = payload["status"].as_str().map(String::from).unwrap_or_else(|| target.status.clone());
    if status != "active" && status != "suspended" { return err_resp(StatusCode::BAD_REQUEST, "Status must be active or suspended."); }
    let _ = conn.execute("UPDATE users SET permissions_json = ?, status = ? WHERE id = ?", params![perms, status, id]);
    if status != "active" { let _ = conn.execute("DELETE FROM sessions WHERE user_id = ?", params![id]); }
    let updated = conn.query_row("SELECT * FROM users WHERE id = ?", params![id], user_from_row).unwrap();
    create_audit(&conn, Some(owner.id), "user.update", json!({"user": updated.email, "status": updated.status}));
    ok_json(json!({"ok": true, "user": public_user(&updated)}))
}

async fn user_delete(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    let owner = match require_owner(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let conn = state.db.lock().unwrap();
    let target = match conn.query_row("SELECT * FROM users WHERE id = ?", params![id], user_from_row) { Ok(u) => u, Err(_) => return err_resp(StatusCode::NOT_FOUND, "User not found.") };
    if target.role == "owner" { return err_resp(StatusCode::BAD_REQUEST, "The mesh owner account cannot be deleted."); }
    let owned: i64 = conn.query_row("SELECT COUNT(*) FROM instances WHERE owner_user_id = ?", params![id], |r| r.get(0)).unwrap_or(0);
    if owned > 0 { return err_resp(StatusCode::CONFLICT, "This guest still owns instances. Delete their instances before removing the account."); }
    let _ = conn.execute("DELETE FROM sessions WHERE user_id = ?", params![id]);
    let _ = conn.execute("DELETE FROM users WHERE id = ?", params![id]);
    create_audit(&conn, Some(owner.id), "user.delete", json!({"user": target.email}));
    ok_json(json!({"ok": true}))
}

// ---------------------------------------------------------------------------
// Instances
// ---------------------------------------------------------------------------
fn validate_create(payload: &Value) -> Result<Value, ApiErr> {
    let name = payload["name"].as_str().unwrap_or("").trim();
    let valid = (3..=63).contains(&name.len()) && name.as_bytes()[0].is_ascii_lowercase()
        && name.as_bytes()[name.len() - 1].is_ascii_alphanumeric()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid { return Err(ApiErr::bad("Name must be 3–63 characters, lowercase letters/numbers/hyphens, start with a letter and end with a letter or number.")); }
    let kind = payload["kind"].as_str().unwrap_or("container");
    if kind != "container" && kind != "vm" { return Err(ApiErr::bad("Kind must be container or vm.")); }
    let image_id = payload["image"].as_str().unwrap_or("");
    let image = image_by_id(image_id).ok_or_else(|| ApiErr::bad("Choose one of the supported images."))?;
    if !image["kinds"].as_array().map(|a| a.iter().any(|k| k == kind)).unwrap_or(false) {
        return Err(ApiErr::bad(format!("{} does not support {kind}.", image["name"].as_str().unwrap_or("Image"))));
    }
    let cpus = payload["cpus"].as_i64().unwrap_or(1);
    let memory = payload["memory_mb"].as_i64().unwrap_or(512);
    let disk = payload["disk_gb"].as_i64().unwrap_or(8);
    if !(1..=64).contains(&cpus) { return Err(ApiErr::bad("CPUs must be between 1 and 64.")); }
    if !(128..=65536).contains(&memory) { return Err(ApiErr::bad("Memory must be between 128 MiB and 64 GiB.")); }
    let min_disk = if kind == "vm" { 8 } else { 2 };
    if disk < min_disk || disk > 1000 { return Err(ApiErr::bad(format!("Disk must be between {min_disk} and 1000 GiB."))); }
    let ingress = limit_value(payload.get("ingress_mbps"), "Download limit").map_err(ApiErr::bad)?;
    let egress = limit_value(payload.get("egress_mbps"), "Upload limit").map_err(ApiErr::bad)?;
    let node_id = match payload.get("node_id") {
        Some(Value::Number(n)) => Some(n.as_i64().unwrap_or(0)),
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.parse::<i64>().map_err(|_| ApiErr::bad("Invalid node id."))?),
        _ => None,
    };
    Ok(json!({
        "name": name, "kind": kind, "image": image, "image_id": image_id,
        "cpus": cpus, "memory_mb": memory, "disk_gb": disk,
        "ingress_mbps": ingress, "egress_mbps": egress, "node_id": node_id,
        "start": payload["start"].as_bool().unwrap_or(true)
    }))
}

fn check_quotas(conn: &Connection, user: &User, spec: &Value) -> Result<(), ApiErr> {
    if user.role == "owner" { return Ok(()); }
    let perms = guest_perms(user);
    let mut specs: Vec<Value> = vec![];
    if let Ok(mut stmt) = conn.prepare("SELECT spec_json FROM instances WHERE owner_user_id = ?") {
        if let Ok(rows) = stmt.query_map(params![user.id], |r| r.get::<_, String>(0)) {
            for s in rows.flatten() { specs.push(serde_json::from_str(&s).unwrap_or(json!({}))); }
        }
    }
    let n = |v: &Value, k: &str| v[k].as_i64().unwrap_or(0);
    if specs.len() as i64 >= n(&perms, "max_instances") { return Err(ApiErr::forbidden(format!("Instance quota reached ({} allowed).", n(&perms, "max_instances")))); }
    if spec["cpus"].as_i64().unwrap_or(0) > n(&perms, "max_cpus") { return Err(ApiErr::forbidden(format!("CPUs per instance is limited to {}.", n(&perms, "max_cpus")))); }
    if spec["memory_mb"].as_i64().unwrap_or(0) > n(&perms, "max_memory_mb") { return Err(ApiErr::forbidden(format!("Memory per instance is limited to {} MiB.", n(&perms, "max_memory_mb")))); }
    if spec["disk_gb"].as_i64().unwrap_or(0) > n(&perms, "max_disk_gb") { return Err(ApiErr::forbidden(format!("Disk per instance is limited to {} GiB.", n(&perms, "max_disk_gb")))); }
    let sum = |key: &str| specs.iter().map(|s| n(s, key)).sum::<i64>();
    if sum("cpus") + n(spec, "cpus") > n(&perms, "max_cpus_total") { return Err(ApiErr::forbidden(format!("Total CPU quota reached ({} vCPUs).", n(&perms, "max_cpus_total")))); }
    if sum("memory_mb") + n(spec, "memory_mb") > n(&perms, "max_memory_mb_total") { return Err(ApiErr::forbidden(format!("Total memory quota reached ({} MiB).", n(&perms, "max_memory_mb_total")))); }
    if sum("disk_gb") + n(spec, "disk_gb") > n(&perms, "max_disk_gb_total") { return Err(ApiErr::forbidden(format!("Total disk quota reached ({} GiB).", n(&perms, "max_disk_gb_total")))); }
    Ok(())
}

async fn instances_post(State(state): State<Arc<AppState>>, headers: HeaderMap, Json(payload): Json<Value>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let spec = match validate_create(&payload) { Ok(s) => s, Err(e) => return err_resp(e.status, &e.msg) };
    let name = spec["name"].as_str().unwrap().to_string();
    let kind = spec["kind"].as_str().unwrap().to_string();
    let (node, ingress, egress, owner_id) = {
        let conn = state.db.lock().unwrap();
        if get_instance(&conn, &name).is_ok() { return err_resp(StatusCode::CONFLICT, &format!("An instance named '{name}' already exists.")); }
        let mut nodes = match get_nodes(&conn) { Ok(n) => n, Err(e) => return err_resp(e.status, &e.msg) };
        let perms = if user.role == "owner" { json!({}) } else { guest_perms(&user) };
        if user.role != "owner" {
            if kind == "container" && perms["allow_containers"] != true { return err_resp(StatusCode::FORBIDDEN, "Your account is not allowed to create system containers."); }
            if kind == "vm" && perms["allow_vms"] != true { return err_resp(StatusCode::FORBIDDEN, "Your account is not allowed to create virtual machines."); }
            if let Some(ids) = perms["allowed_node_ids"].as_array() {
                if !ids.is_empty() { nodes.retain(|n| ids.iter().any(|id| id.as_i64() == Some(n.id))); }
            }
        }
        if let Some(nid) = spec["node_id"].as_i64() { nodes.retain(|n| n.id == nid); }
        let node = nodes.into_iter().find(|n| kind != "vm" || n.info["kvm"].as_bool() != Some(false));
        let Some(node) = node else { return err_resp(StatusCode::CONFLICT, "No matching node is available for this instance."); };
        if let Err(e) = check_quotas(&conn, &user, &spec) { return err_resp(e.status, &e.msg); }
        let (used_i, used_e) = node_alloc(&conn, node.id, None);
        let perms_opt = if user.role == "owner" { None } else { Some(perms) };
        let (ingress, egress) = match resolve_bw(num_f64(&spec, "ingress_mbps", 0.0), num_f64(&spec, "egress_mbps", 0.0), perms_opt.as_ref(), &node, used_i, used_e) {
            Ok(v) => v, Err(e) => return err_resp(e.status, &e.msg),
        };
        (node, ingress, egress, user.id)
    };
    let state2 = state.clone();
    let spec_clone = spec.clone();
    let node_clone = node.clone();
    let title = format!("Create {kind} '{name}' from {} on {}", spec["image"]["name"].as_str().unwrap_or("image"), node.name);
    let job = new_job(&state, user.id, "create", title, async move {
        let p = json!({
            "name": spec_clone["name"], "kind": kind, "image": spec_clone["image_id"],
            "cpus": spec_clone["cpus"], "memory_mb": spec_clone["memory_mb"], "disk_gb": spec_clone["disk_gb"],
            "start": spec_clone["start"], "ingress_mbps": ingress, "egress_mbps": egress
        });
        let resp = device_req(&state2.http, &node_clone, "POST", "/api/instances", Some(&p), Duration::from_secs(1800)).map_err(|e| e)?;
        let spec_json = json!({"cpus": spec_clone["cpus"], "memory_mb": spec_clone["memory_mb"], "disk_gb": spec_clone["disk_gb"], "start": spec_clone["start"]}).to_string();
        let limits_json = json!({"ingress_mbps": ingress, "egress_mbps": egress}).to_string();
        let conn = state2.db.lock().unwrap();
        let r = conn.execute("INSERT INTO instances (node_id, owner_user_id, name, kind, image, spec_json, limits_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![node_clone.id, owner_id, name, kind, resp["instance"]["image"].as_str().unwrap_or(""), spec_json, limits_json, now_iso()]);
        if r.is_err() {
            drop(conn);
            let _ = device_req(&state2.http, &node_clone, "POST", &format!("/api/instances/{name}/action"), Some(&json!({"action": "delete"})), Duration::from_secs(120));
            return Err(format!("An instance named '{name}' already exists."));
        }
        Ok(format!("Created {kind} '{name}' on node '{}'", node_clone.name))
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "job": job}))).into_response()
}

async fn instance_action_post(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(name): Path<String>, Json(payload): Json<Value>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let action = payload["action"].as_str().unwrap_or("").to_string();
    if !["start", "stop", "restart", "freeze", "unfreeze", "delete"].contains(&action.as_str()) { return err_resp(StatusCode::BAD_REQUEST, "Unknown action."); }
    let (_, node) = {
        let conn = state.db.lock().unwrap();
        match access_instance(&conn, &user, &name, None) { Ok(v) => v, Err(e) => return err_resp(e.status, &e.msg) }
    };
    let state2 = state.clone();
    let name2 = name.clone();
    let action2 = action.clone();
    let title = format!("{} '{name}'", action);
    let job = new_job(&state, user.id, "action", title, async move {
        let path = format!("/api/instances/{}/action", urlencoding(&name2));
        let resp = device_req(&state2.http, &node, "POST", &path, Some(&json!({"action": action2})), Duration::from_secs(300))?;
        if action2 == "delete" {
            let conn = state2.db.lock().unwrap();
            let _ = conn.execute("DELETE FROM instances WHERE name = ?", params![name2]);
        }
        Ok(resp["output"].as_str().unwrap_or("Done").to_string())
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "job": job}))).into_response()
}

fn urlencoding(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn limits_post(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(name): Path<String>, Json(payload): Json<Value>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let req_i = match limit_value(payload.get("ingress_mbps"), "Download limit") { Ok(v) => v, Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) };
    let req_e = match limit_value(payload.get("egress_mbps"), "Upload limit") { Ok(v) => v, Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e) };
    let (ingress, egress, node) = {
        let conn = state.db.lock().unwrap();
        let (_row, node) = match access_instance(&conn, &user, &name, None) { Ok(v) => v, Err(e) => return err_resp(e.status, &e.msg) };
        let (used_i, used_e) = node_alloc(&conn, node.id, Some(&name));
        let perms = if user.role == "owner" { None } else { Some(guest_perms(&user)) };
        match resolve_bw(req_i, req_e, perms.as_ref(), &node, used_i, used_e) {
            Ok((i, e)) => (i, e, node),
            Err(e) => return err_resp(e.status, &e.msg),
        }
    };
    let state2 = state.clone();
    let name2 = name.clone();
    let job = new_job(&state, user.id, "limits", format!("Update bandwidth limits for '{name}'"), async move {
        let path = format!("/api/instances/{}/limits", urlencoding(&name2));
        let resp = device_req(&state2.http, &node, "POST", &path, Some(&json!({"ingress_mbps": ingress, "egress_mbps": egress})), Duration::from_secs(120))?;
        let conn = state2.db.lock().unwrap();
        let _ = conn.execute("UPDATE instances SET limits_json = ? WHERE name = ?", params![json!({"ingress_mbps": ingress, "egress_mbps": egress}).to_string(), name2]);
        Ok(resp["output"].as_str().unwrap_or("Limits updated").to_string())
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "job": job}))).into_response()
}

async fn snapshots_get(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let node = {
        let conn = state.db.lock().unwrap();
        match access_instance(&conn, &user, &name, Some("allow_snapshots")) { Ok((_, n)) => n, Err(e) => return err_resp(e.status, &e.msg) }
    };
    match device_req(&state.http, &node, "GET", &format!("/api/instances/{}/snapshots", urlencoding(&name)), None, Duration::from_secs(30)) {
        Ok(v) => ok_json(json!({"ok": true, "snapshots": v["snapshots"]})),
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, &e),
    }
}

async fn snapshots_post(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(name): Path<String>, Json(payload): Json<Value>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let node = {
        let conn = state.db.lock().unwrap();
        match access_instance(&conn, &user, &name, Some("allow_snapshots")) { Ok((_, n)) => n, Err(e) => return err_resp(e.status, &e.msg) }
    };
    let snap = payload["name"].as_str().map(String::from).filter(|s| !s.is_empty());
    let state2 = state.clone();
    let name2 = name.clone();
    let job = new_job(&state, user.id, "snapshot", format!("Create snapshot of '{name}'"), async move {
        let body = if let Some(s) = &snap { json!({"name": s}) } else { json!({}) };
        let resp = device_req(&state2.http, &node, "POST", &format!("/api/instances/{}/snapshots", urlencoding(&name2)), Some(&body), Duration::from_secs(300))?;
        Ok(resp["output"].as_str().unwrap_or("Snapshot created").to_string())
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "job": job}))).into_response()
}

async fn snapshot_restore(State(state): State<Arc<AppState>>, headers: HeaderMap, Path((name, snap)): Path<(String, String)>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let node = {
        let conn = state.db.lock().unwrap();
        match access_instance(&conn, &user, &name, Some("allow_snapshots")) { Ok((_, n)) => n, Err(e) => return err_resp(e.status, &e.msg) }
    };
    let state2 = state.clone();
    let job = new_job(&state, user.id, "snapshot", format!("Restore '{name}' to snapshot {snap}"), async move {
        let resp = device_req(&state2.http, &node, "POST", &format!("/api/instances/{}/snapshots/{}/restore", urlencoding(&name), urlencoding(&snap)), Some(&json!({})), Duration::from_secs(300))?;
        Ok(resp["output"].as_str().unwrap_or("Restored").to_string())
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "job": job}))).into_response()
}

async fn snapshot_delete(State(state): State<Arc<AppState>>, headers: HeaderMap, Path((name, snap)): Path<(String, String)>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let node = {
        let conn = state.db.lock().unwrap();
        match access_instance(&conn, &user, &name, Some("allow_snapshots")) { Ok((_, n)) => n, Err(e) => return err_resp(e.status, &e.msg) }
    };
    let state2 = state.clone();
    let job = new_job(&state, user.id, "snapshot", format!("Delete snapshot {name}/{snap}"), async move {
        let resp = device_req(&state2.http, &node, "DELETE", &format!("/api/instances/{}/snapshots/{}", urlencoding(&name), urlencoding(&snap)), None, Duration::from_secs(300))?;
        Ok(resp["output"].as_str().unwrap_or("Deleted").to_string())
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "job": job}))).into_response()
}

async fn job_get(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let jobs = state.jobs.lock().unwrap();
    match jobs.get(&id) {
        Some(job) if job.user_id == user.id || user.role == "owner" => ok_json(json!({"ok": true, "job": job})),
        _ => err_resp(StatusCode::NOT_FOUND, "Job not found."),
    }
}

// ---------------------------------------------------------------------------
// Console WebSocket proxy
// ---------------------------------------------------------------------------
async fn console_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_user(&state, &headers) { Ok(u) => u, Err(e) => return err_resp(e.status, &e.msg) };
    let node = {
        let conn = state.db.lock().unwrap();
        match access_instance(&conn, &user, &name, Some("allow_console")) { Ok((_, n)) => n, Err(e) => return err_resp(e.status, &e.msg) }
    };
    let cols: u64 = q.get("cols").and_then(|v| v.parse().ok()).unwrap_or(100).clamp(10, 400);
    let rows: u64 = q.get("rows").and_then(|v| v.parse().ok()).unwrap_or(30).clamp(2, 200);
    let mut url = node.url.trim_end_matches('/').to_string();
    if url.starts_with("https://") { url = url.replacen("https://", "wss://", 1); }
    else if url.starts_with("http://") { url = url.replacen("http://", "ws://", 1); }
    let url = format!("{}/api/instances/{}/console?cols={cols}&rows={rows}", url, urlencoding(&name));
    let mut request = match url.into_client_request() { Ok(r) => r, Err(e) => return err_resp(StatusCode::BAD_GATEWAY, &e.to_string()) };
    if let Ok(val) = format!("Bearer {}", node.token).parse() { request.headers_mut().insert("Authorization", val); }
    let (node_ws, _) = match tokio_tungstenite::connect_async(request).await {
        Ok(v) => v,
        Err(e) => return err_resp(StatusCode::BAD_GATEWAY, &format!("Cannot open node console: {e}")),
    };
    ws.on_upgrade(move |socket| relay_console(socket, node_ws))
}

async fn relay_console(browser: WebSocket, node_ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>) {
    let (mut bw_tx, mut bw_rx) = browser.split();
    let (mut nd_tx, mut nd_rx) = node_ws.split();
    loop {
        tokio::select! {
            msg = bw_rx.next() => {
                match msg {
                    Some(Ok(Message::Text(t))) => { if nd_tx.send(WsMessage::Text(t.to_string())).await.is_err() { break; } }
                    Some(Ok(Message::Binary(b))) => { if nd_tx.send(WsMessage::Binary(b.to_vec())).await.is_err() { break; } }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
            msg = nd_rx.next() => {
                match msg {
                    Some(Ok(WsMessage::Text(t))) => { if bw_tx.send(Message::Text(t.to_string().into())).await.is_err() { break; } }
                    Some(Ok(WsMessage::Binary(b))) => { if bw_tx.send(Message::Binary(b.into())).await.is_err() { break; } }
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Static + router
// ---------------------------------------------------------------------------
async fn index() -> Response {
    ([(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")], INDEX_HTML).into_response()
}

async fn static_asset(Path(path): Path<String>) -> Response {
    let (bytes, ctype): (&'static [u8], &'static str) = match path.as_str() {
        "style.css" => (STYLE_CSS, "text/css; charset=utf-8"),
        "app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        "vendor/xterm.css" => (XTERM_CSS, "text/css; charset=utf-8"),
        "vendor/xterm.js" => (XTERM_JS, "text/javascript; charset=utf-8"),
        "vendor/addon-fit.js" => (ADDON_JS, "text/javascript; charset=utf-8"),
        "index.html" => (INDEX_HTML, "text/html; charset=utf-8"),
        _ => return err_resp(StatusCode::NOT_FOUND, "Not found."),
    };
    ([(axum::http::header::CONTENT_TYPE, ctype), (axum::http::header::CACHE_CONTROL, "no-cache")], bytes).into_response()
}

async fn fallback() -> Response { err_resp(StatusCode::NOT_FOUND, "Not found.") }

fn init_db(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;\nPRAGMA foreign_keys=ON;\n
        CREATE TABLE IF NOT EXISTS mesh (id INTEGER PRIMARY KEY CHECK (id = 1), name TEXT NOT NULL, created_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY AUTOINCREMENT, mesh_id INTEGER NOT NULL DEFAULT 1, email TEXT NOT NULL UNIQUE, display_name TEXT NOT NULL, password_hash TEXT NOT NULL, role TEXT NOT NULL CHECK(role IN ('owner','guest')), status TEXT NOT NULL DEFAULT 'active', permissions_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS sessions (token_hash TEXT PRIMARY KEY, user_id INTEGER NOT NULL, expires_at TEXT NOT NULL, created_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS invites (id INTEGER PRIMARY KEY AUTOINCREMENT, mesh_id INTEGER NOT NULL DEFAULT 1, token_hash TEXT NOT NULL UNIQUE, email TEXT, role TEXT NOT NULL DEFAULT 'guest', permissions_json TEXT NOT NULL, expires_at TEXT NOT NULL, used_at TEXT, used_by INTEGER, created_by INTEGER, created_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS nodes (id INTEGER PRIMARY KEY AUTOINCREMENT, mesh_id INTEGER NOT NULL DEFAULT 1, name TEXT NOT NULL UNIQUE, url TEXT NOT NULL, token TEXT NOT NULL, zone TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'active', bandwidth_json TEXT NOT NULL DEFAULT '{\"ingress_mbps\":0,\"egress_mbps\":0}', info_json TEXT NOT NULL DEFAULT '{}', last_seen_at TEXT, created_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS instances (id INTEGER PRIMARY KEY AUTOINCREMENT, mesh_id INTEGER NOT NULL DEFAULT 1, node_id INTEGER NOT NULL, owner_user_id INTEGER NOT NULL, name TEXT NOT NULL UNIQUE, kind TEXT NOT NULL, image TEXT NOT NULL DEFAULT '', spec_json TEXT NOT NULL DEFAULT '{}', limits_json TEXT NOT NULL DEFAULT '{\"ingress_mbps\":0,\"egress_mbps\":0}', created_at TEXT NOT NULL, FOREIGN KEY(node_id) REFERENCES nodes(id) ON DELETE CASCADE, FOREIGN KEY(owner_user_id) REFERENCES users(id));
        CREATE TABLE IF NOT EXISTS audit (id INTEGER PRIMARY KEY AUTOINCREMENT, mesh_id INTEGER NOT NULL DEFAULT 1, actor_user_id INTEGER, action TEXT NOT NULL, details_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL);"
    ).map_err(|e| e.to_string())
}

pub async fn run(host: String, port: u16, db_path: String) -> Result<(), String> {
    if let Some(parent) = FsPath::new(&db_path).parent() {
        if !parent.as_os_str().is_empty() { let _ = std::fs::create_dir_all(parent); }
    }
    let conn = Connection::open(&db_path).map_err(|e| format!("cannot open {db_path}: {e}"))?;
    init_db(&conn)?;
    let state = Arc::new(AppState {
        db: Mutex::new(conn),
        jobs: Mutex::new(HashMap::new()),
        http: ureq::AgentBuilder::new().timeout(Duration::from_secs(15)).build(),
    });
    let app = Router::new()
        .route("/", get(index))
        .route("/invite/{token}", get(index))
        .route("/static/{*path}", get(static_asset))
        .route("/api/health", get(health))
        .route("/api/auth/me", get(auth_me))
        .route("/api/setup", post(setup_post))
        .route("/api/auth/login", post(login_post))
        .route("/api/auth/logout", post(logout_post))
        .route("/api/invites/{id}/accept", post(invite_accept))
        .route("/api/overview", get(overview_get))
        .route("/api/nodes", post(nodes_post))
        .route("/api/nodes/{id}", post(node_update).delete(node_delete))
        .route("/api/invites", get(invites_get).post(invites_post))
        .route("/api/invites/{id}", get(invite_get).delete(invite_delete))
        .route("/api/users", get(users_get))
        .route("/api/users/{id}", post(user_update).delete(user_delete))
        .route("/api/instances", post(instances_post))
        .route("/api/instances/{name}/action", post(instance_action_post))
        .route("/api/instances/{name}/limits", post(limits_post))
        .route("/api/instances/{name}/snapshots", get(snapshots_get).post(snapshots_post))
        .route("/api/instances/{name}/snapshots/{snap}/restore", post(snapshot_restore))
        .route("/api/instances/{name}/snapshots/{snap}", delete(snapshot_delete))
        .route("/api/instances/{name}/console", get(console_ws))
        .route("/api/jobs/{id}", get(job_get))
        .fallback(fallback)
        .with_state(state);
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| format!("cannot bind {addr}: {e}"))?;
    println!("Atrium hub listening on http://{addr}");
    println!("Database: {db_path}");
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}
