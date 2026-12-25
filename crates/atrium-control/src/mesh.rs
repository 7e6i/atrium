use crate::auth::{
    auth_mode, auth_payload, auth_providers, constant_time_eq, create_session, get_user,
    hash_password, local_auth_enabled, oidc_enabled, require_admin, require_user, setup_complete,
    validate_username, NETWORK_MODES, PUBLIC_NETWORK_MODES,
};
use crate::db::{
    now_ms, now_secs, random_bytes, random_token, row_f64, row_i64, row_str, set_setting_json,
    setting_json, PBKDF2_ITERATIONS,
};
use crate::error::{json_response, ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;

pub fn mesh_config_defaults(state: &AppState, headers: &HeaderMap) -> Value {
    let host = crate::state::host_from_headers(headers);
    let scheme = crate::state::env_trim("CONTROL_SCHEME", "http");
    let scheme = if scheme.is_empty() {
        "http".into()
    } else {
        scheme
    };
    // Behind `atrium edge` (or any proxy that sets X-Forwarded-Host), the edge
    // is also the coordinator entrypoint, so both URLs are the same origin.
    let behind_edge = headers.get("x-forwarded-host").is_some();
    let origin = crate::state::request_origin(headers);
    let control = {
        let configured = crate::state::env_trim("CONTROL_URL", "");
        if !configured.is_empty() {
            crate::state::trim_slash(&configured)
        } else {
            crate::state::trim_slash(&origin)
        }
    };
    let coordinator = if behind_edge {
        control.clone()
    } else if !state.coordinator_url.is_empty() {
        state.coordinator_url.clone()
    } else if !host.is_empty() {
        format!("{scheme}://{host}:7362")
    } else {
        "http://127.0.0.1:7362".into()
    };
    let mut network_mode = crate::state::env_trim("NETWORK_MODE", "tailscale").to_lowercase();
    if !NETWORK_MODES.contains(&network_mode.as_str()) {
        network_mode = "tailscale".into();
    }
    let join_token = {
        let configured = crate::state::env_trim("JOIN_TOKEN", "");
        if !configured.is_empty() {
            configured
        } else if let Some(existing) = setting_json(&state.db, "mesh_join_token")
            .ok()
            .flatten()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
        {
            existing
        } else {
            let token = format!("amj_{}", random_token(24));
            let _ = set_setting_json(&state.db, "mesh_join_token", &json!(token));
            token
        }
    };
    let auth_provider = {
        let p = crate::state::env_trim("AUTH_PROVIDER", "local").to_lowercase();
        if p.is_empty() {
            "local".to_string()
        } else {
            p
        }
    };
    let host_name = if host.is_empty() {
        "localhost".to_string()
    } else {
        host.clone()
    };
    json!({
        "name": crate::state::env_trim("MESH_NAME", "atrium"),
        "network_mode": network_mode,
        "control_url": crate::state::trim_slash(&control),
        "coordinator_url": crate::state::trim_slash(&coordinator),
        "services": {
            "control": {"domain": host_name, "url": crate::state::trim_slash(&control), "tailscale_ip": ""},
            "coordinator": {"domain": host_name, "url": crate::state::trim_slash(&coordinator), "tailscale_ip": ""},
        },
        "peers": {},
        "join_token": join_token,
        "join_token_owner": "",
        "created_at": now_ms(),
        "auth_provider": auth_provider,
        "public_url": crate::state::trim_slash(&crate::state::env_trim("PUBLIC_URL", "")),
        "ingress": {"mode": "none", "hostname": "", "public": false, "backends": []},
    })
}

pub fn save_mesh_config(state: &AppState, config: &Value) -> ApiResult<()> {
    set_setting_json(&state.db, "mesh_config", config)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Some(token) = config.get("join_token").and_then(|v| v.as_str()) {
        let _ = set_setting_json(&state.db, "mesh_join_token", &json!(token));
    }
    Ok(())
}

pub fn load_mesh_config(state: &AppState, headers: &HeaderMap) -> Value {
    let stored = setting_json(&state.db, "mesh_config").ok().flatten();
    let config = stored
        .as_ref()
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let defaults = mesh_config_defaults(state, headers);
    // Merge defaults then stored values; nested services/peers merge per key.
    let mut merged = defaults.as_object().cloned().unwrap_or_default();
    for (k, v) in config {
        if k == "services" || k == "peers" {
            let mut base = merged
                .get(&k)
                .and_then(|x| x.as_object())
                .cloned()
                .unwrap_or_default();
            if let Some(extra) = v.as_object() {
                for (ek, ev) in extra {
                    base.insert(ek.clone(), ev.clone());
                }
            }
            merged.insert(k, Value::Object(base));
        } else {
            merged.insert(k, v);
        }
    }
    if merged
        .get("join_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        merged.insert("join_token".into(), defaults["join_token"].clone());
    }
    // Do not persist here: this runs on every read, and storing the derived
    // defaults would freeze the first request's host (e.g. the loopback control
    // URL) into the mesh config before bootstrap. Only explicit writes
    // (bootstrap / PUT /api/mesh) persist.
    Value::Object(merged)
}

pub fn public_mesh_config(config: &Value) -> Value {
    let mut out = config.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.remove("join_token");
        obj.remove("join_token_owner");
    }
    out
}

pub fn validate_network_mode(mode: &str, auth_provider: &str) -> ApiResult<String> {
    let mode = if mode.trim().is_empty() {
        "tailscale".to_string()
    } else {
        mode.trim().to_lowercase()
    };
    if !NETWORK_MODES.contains(&mode.as_str()) {
        return Err(ApiError::bad_request(format!(
            "network_mode must be one of: {}",
            NETWORK_MODES.join(", ")
        )));
    }
    let provider = if auth_provider.trim().is_empty() {
        if oidc_enabled() { "oidc" } else { "local" }.to_string()
    } else {
        auth_provider.trim().to_lowercase()
    };
    if PUBLIC_NETWORK_MODES.contains(&mode.as_str()) && provider != "oidc" {
        return Err(ApiError::bad_request(
            "Public network modes require an OIDC authentication provider. Configure ATRIUM_OIDC_ISSUER and ATRIUM_OIDC_CLIENT_ID and choose auth_provider=oidc (or use Tailscale/local mode).",
        ));
    }
    if provider == "oidc" && !oidc_enabled() {
        return Err(ApiError::bad_request(
            "OIDC auth_provider selected but no OIDC provider is configured on the control plane.",
        ));
    }
    Ok(mode)
}

pub const INGRESS_MODES: [&str; 5] = [
    "none",
    "tailnet-dns",
    "tailnet-lb",
    "public-edge",
    "cloudflare-tunnel",
];

pub fn validate_ingress(raw: &Value, auth_provider: &str) -> ApiResult<Value> {
    let mut mode = raw["mode"].as_str().unwrap_or("none").trim().to_lowercase();
    if !INGRESS_MODES.contains(&mode.as_str()) {
        return Err(ApiError::bad_request(format!(
            "ingress.mode must be one of: {}",
            INGRESS_MODES.join(", ")
        )));
    }
    let inferred_public = matches!(
        mode.as_str(),
        "public-edge" | "cloudflare-tunnel"
    );
    let public = raw["public"].as_bool().unwrap_or(inferred_public);
    if public && inferred_public == false {
        mode = "public-edge".into();
    }
    if public && auth_provider != "oidc" && !oidc_enabled() {
        return Err(ApiError::bad_request(
            "Public ingress requires OIDC authentication (tailnet-only ingress modes may use local password auth).",
        ));
    }
    if public && auth_provider != "oidc" {
        return Err(ApiError::bad_request(
            "Public ingress requires auth_provider=oidc.",
        ));
    }
    let hostname = raw["hostname"].as_str().unwrap_or("").trim().to_lowercase();
    let backends: Vec<String> = raw["backends"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(|s| s.trim().trim_end_matches('/').to_string())
                })
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    for backend in &backends {
        if !crate::state::valid_http_url(backend) {
            return Err(ApiError::bad_request(format!(
                "ingress backend must be an http(s) URL: {backend}"
            )));
        }
    }
    Ok(json!({
        "mode": mode,
        "hostname": hostname,
        "public": public,
        "backends": backends,
    }))
}

pub fn mesh_warnings(config: &Value) -> Vec<String> {
    let mut warnings = Vec::new();
    let mode = config["network_mode"].as_str().unwrap_or("tailscale");
    if PUBLIC_NETWORK_MODES.contains(&mode) && auth_mode() == "local" {
        warnings.push(format!(
            "{mode} exposes the control plane publicly while only local password auth is enabled."
        ));
    }
    let ingress = &config["ingress"];
    let ingress_mode = ingress["mode"].as_str().unwrap_or("none");
    if ingress["public"].as_bool().unwrap_or(false) && auth_mode() == "local" {
        warnings.push(format!(
            "{ingress_mode} ingress exposes the control plane publicly while only local password auth is enabled."
        ));
    }
    if PUBLIC_NETWORK_MODES.contains(&mode)
        && config["control_url"]
            .as_str()
            .unwrap_or("")
            .starts_with("http://")
        && !config["allow_insecure_http"].as_bool().unwrap_or(false)
    {
        warnings.push(
            "Public mesh control_url is HTTP; terminate TLS (ACME/tunnel) before exposing it."
                .to_string(),
        );
    }
    if mode == "cloudflare-tunnel"
        && config
            .get("tunnel")
            .map(|v| v.is_null() || v.as_object().map(|o| o.is_empty()).unwrap_or(false))
            .unwrap_or(true)
    {
        warnings.push(
            "cloudflare-tunnel mode is selected but no tunnel connector is configured yet."
                .to_string(),
        );
    }
    warnings
}

pub async fn mesh_config_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<Value> {
    let config = load_mesh_config(&state, &headers);
    Json(json!({
        "mesh": public_mesh_config(&config),
        "network_modes": NETWORK_MODES,
        "auth": {"mode": auth_mode(), "providers": auth_providers()},
    }))
}

pub async fn setup_status_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<Value> {
    let config = public_mesh_config(&load_mesh_config(&state, &headers));
    let needs_setup = !setup_complete(&state);
    Json(json!({
        "needs_setup": needs_setup,
        "accounts_exist": !needs_setup,
        "mesh": config,
        "auth_mode": auth_mode(),
        "providers": auth_providers(),
        "network_modes": NETWORK_MODES,
        "public_modes": PUBLIC_NETWORK_MODES,
    }))
}

pub async fn mesh_bootstrap_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let username = validate_username(body["admin_username"].as_str().unwrap_or("admin"))?;
    let password = body["admin_password"].as_str().unwrap_or("");
    if password.chars().count() < 8 {
        return Err(ApiError::new(
            422,
            "Password must be at least 8 characters.",
        ));
    }
    let provider = body["auth_provider"]
        .as_str()
        .unwrap_or("local")
        .trim()
        .to_lowercase();
    if provider != "local" && provider != "oidc" {
        return Err(ApiError::bad_request(
            "auth_provider must be 'local' or 'oidc'.",
        ));
    }
    let network_mode = validate_network_mode(
        body["network_mode"].as_str().unwrap_or("tailscale"),
        &provider,
    )?;
    if provider == "local" && !local_auth_enabled() {
        return Err(ApiError::forbidden(
            "Local password auth is disabled by the server auth configuration.",
        ));
    }
    if setup_complete(&state) {
        return Err(ApiError::conflict(
            "This control plane already has a mesh/accounts; create a new mesh on a fresh control plane or join this one.",
        ));
    }
    if provider == "local" {
        let salt = random_bytes(16);
        let hash = hash_password(password, &salt, PBKDF2_ITERATIONS);
        state
            .db
            .execute(
                "INSERT INTO users(username, salt, hash, iterations, role, provider, display_name) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                &[
                    json!(username),
                    json!(hex::encode(salt)),
                    json!(hash),
                    json!(PBKDF2_ITERATIONS),
                    json!("admin"),
                    json!("local"),
                    json!(username),
                ],
            )
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    let defaults = mesh_config_defaults(&state, &headers);
    let host = body["control_plane_host"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            defaults["services"]["control"]["domain"]
                .as_str()
                .unwrap_or("localhost")
                .to_string()
        });
    let control = {
        let raw = body["control_url"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| defaults["control_url"].as_str().unwrap_or("").to_string());
        crate::state::trim_slash(&raw)
    };
    let coordinator = {
        let raw = body["coordinator_url"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                defaults["coordinator_url"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            });
        crate::state::trim_slash(&raw)
    };
    let name = body["mesh_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("atrium");
    let join_token = format!("amj_{}", random_token(24));
    let mut mesh = defaults.clone();
    let obj = mesh.as_object_mut().unwrap();
    obj.insert("name".into(), json!(name));
    obj.insert("network_mode".into(), json!(network_mode));
    obj.insert("control_url".into(), json!(control));
    obj.insert("coordinator_url".into(), json!(coordinator));
    obj.insert("auth_provider".into(), json!(provider));
    obj.insert(
        "services".into(),
        json!({
            "control": {"domain": host, "url": control, "tailscale_ip": ""},
            "coordinator": {"domain": host, "url": coordinator, "tailscale_ip": ""},
        }),
    );
    obj.insert("peers".into(), json!({}));
    obj.insert("join_token".into(), json!(join_token));
    obj.insert("join_token_owner".into(), json!(username));
    obj.insert("created_at".into(), json!(now_ms()));
    let ingress_raw = body
        .get("ingress")
        .cloned()
        .unwrap_or_else(|| json!({"mode": "none", "public": false}));
    let ingress = validate_ingress(&ingress_raw, &provider)?;
    obj.insert("ingress".into(), ingress);
    if PUBLIC_NETWORK_MODES.contains(&network_mode.as_str())
        && defaults["public_url"].as_str().unwrap_or("").is_empty()
    {
        obj.insert("public_url".into(), json!(control));
    }
    save_mesh_config(&state, &mesh)?;
    let _ = set_setting_json(&state.db, "mesh_join_token", &mesh["join_token"]);
    set_setting_json(&state.db, "mesh_bootstrapped", &Value::Bool(true))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    crate::nodes::claim_default_owner(&state, &username);
    let mut result = json!({
        "ok": true,
        "mesh": public_mesh_config(&mesh),
        "join_token": mesh["join_token"],
        "warnings": mesh_warnings(&mesh),
    });
    if provider == "local" {
        let login_key = if !state.zero_trust {
            Some(crate::keys::ensure_local_key(&state, &username, password)?)
        } else {
            None
        };
        let token = create_session(&state, &username);
        let user = get_user(&state, &username).ok_or_else(|| ApiError::internal("user missing"))?;
        let mut auth = auth_payload(&state, &headers, &user);
        if let (Some(dst), Some(src)) = (result.as_object_mut(), auth.as_object_mut()) {
            for (k, v) in std::mem::take(src) {
                dst.insert(k, v);
            }
        }
        let mut response = json_response(
            result,
            StatusCode::OK,
            Some(&crate::auth::session_cookie(&token)),
        );
        if let Some(login_key) = login_key {
            crate::keys::remember_and_cookie(
                &state,
                &headers,
                &token,
                &username,
                &login_key.key,
                &mut response,
            );
            crate::keys::sync_key_to_owner_nodes(
                &state,
                &username,
                &login_key.key_id,
                &login_key.key,
            );
        }
        return Ok(response);
    }
    let unauth = crate::auth::unauthenticated_payload(&state, &headers);
    if let (Some(dst), Some(src)) = (result.as_object_mut(), unauth.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert("needs_setup".into(), json!(false));
    }
    Ok(json_response(result, StatusCode::OK, None))
}

fn server_join_info_from_status(status: &Value) -> Value {
    let store = &status["store"];
    let leader_id = store["leader"]["node_id"].as_str().unwrap_or("");
    let mut voters = Vec::new();
    for node in store["nodes"].as_array().cloned().unwrap_or_default() {
        if node["suffrage"].as_str().unwrap_or("") != "voter" {
            continue;
        }
        let addr = node["addr"].as_str().unwrap_or("").trim();
        if addr.is_empty() {
            continue;
        }
        let id = node["id"].as_str().unwrap_or("");
        voters.push(json!({
            "id": id,
            "addr": addr,
            "leader": !leader_id.is_empty() && id == leader_id,
        }));
    }
    let rqlite_join = voters
        .iter()
        .find(|v| v["leader"].as_bool() == Some(true))
        .or_else(|| voters.first())
        .and_then(|v| v["addr"].as_str())
        .unwrap_or("")
        .to_string();
    json!({
        "rqlite_join": rqlite_join,
        "leader": leader_id,
        "voters": voters,
    })
}

fn server_join_info(state: &AppState) -> Value {
    match state.db.cluster_status() {
        Ok(status) => server_join_info_from_status(&status),
        Err(err) => json!({
            "rqlite_join": "",
            "leader": "",
            "voters": [],
            "error": err.to_string(),
        }),
    }
}

fn join_token_owner(state: &AppState, config: &Value) -> String {
    let configured = config["join_token_owner"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if !configured.is_empty() {
        if let Some(user) = crate::auth::get_user(state, &configured) {
            if user.role == "admin" {
                return configured;
            }
        }
    }
    crate::auth::list_users(state)
        .into_values()
        .find(|u| u.role == "admin")
        .map(|u| u.username)
        .unwrap_or_default()
}

pub async fn mesh_join_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let config = load_mesh_config(&state, &headers);
    let supplied = body["token"].as_str().unwrap_or("").trim();
    let server_join = server_join_info(&state);
    let owner = if let Some(owner) = crate::enrollment::validate_for_join(&state, supplied)? {
        owner
    } else {
        let expected = config["join_token"].as_str().unwrap_or("");
        if expected.is_empty() || !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
            return Err(ApiError::forbidden("Invalid mesh join token"));
        }
        join_token_owner(&state, &config)
    };
    Ok(Json(json!({
        "ok": true,
        "mesh": public_mesh_config(&config),
        "owner": owner,
        "auth": {"mode": auth_mode(), "providers": auth_providers()},
        "server_join": server_join,
    })))
}

pub async fn mesh_get_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_user(&state, &headers)?;
    Ok(Json(json!({"mesh": load_mesh_config(&state, &headers)})))
}

pub async fn mesh_status_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<Value> {
    let raw = load_mesh_config(&state, &headers);
    let config = public_mesh_config(&raw);
    let rqlite_url = state.db.url().to_string();
    let rqlite_status = state.db.status();
    let leases = {
        let mut out = Vec::new();
        if let Ok(rows) = state.db.query(
            "SELECT name, owner, expires FROM mesh_leases WHERE expires > ?1",
            &[json!(now_secs())],
        ) {
            for row in rows {
                out.push(json!({
                    "name": crate::db::row_str(&row, "name"),
                    "owner": crate::db::row_str(&row, "owner"),
                    "expires": crate::db::row_f64(&row, "expires"),
                }));
            }
        }
        out
    };
    Json(json!({
        "mesh": config,
        "warnings": mesh_warnings(&raw),
        "auth": {"mode": auth_mode(), "providers": auth_providers()},
        "metadata": {
            "backend": state.db.mode(),
            "rqlite_url": rqlite_url,
            "rqlite": rqlite_status,
        },
        "leases": leases,
        "nodes": list_mesh_nodes(&state),
    }))
}

pub async fn mesh_put_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let admin = require_admin(&state, &headers)?;
    let current = load_mesh_config(&state, &headers);
    let auth_provider = body["auth_provider"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| current["auth_provider"].as_str().unwrap_or("local"))
        .to_lowercase();
    if auth_provider != "local" && auth_provider != "oidc" {
        return Err(ApiError::bad_request(
            "auth_provider must be 'local' or 'oidc'.",
        ));
    }
    let network_mode = validate_network_mode(
        body["network_mode"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| current["network_mode"].as_str())
            .unwrap_or("tailscale"),
        &auth_provider,
    )?;
    let mut updated = current.as_object().cloned().unwrap_or_default();
    let name = body["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("atrium");
    updated.insert("name".into(), json!(name));
    updated.insert("network_mode".into(), json!(network_mode));
    let control = body["control_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::state::trim_slash)
        .unwrap_or_else(|| current["control_url"].as_str().unwrap_or("").to_string());
    let coordinator = body["coordinator_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::state::trim_slash)
        .unwrap_or_else(|| {
            current["coordinator_url"]
                .as_str()
                .unwrap_or("")
                .to_string()
        });
    updated.insert("control_url".into(), json!(control));
    updated.insert("coordinator_url".into(), json!(coordinator));
    if let Some(services) = body
        .get("services")
        .filter(|v| v.as_object().map(|o| !o.is_empty()).unwrap_or(false))
    {
        updated.insert("services".into(), services.clone());
    }
    if let Some(peers) = body.get("peers").filter(|v| v.is_object()) {
        updated.insert("peers".into(), peers.clone());
    }
    updated.insert("auth_provider".into(), json!(auth_provider));
    let public_url = body["public_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::state::trim_slash)
        .unwrap_or_else(|| current["public_url"].as_str().unwrap_or("").to_string());
    updated.insert("public_url".into(), json!(public_url));
    if let Some(tunnel) = body
        .get("tunnel")
        .filter(|v| v.as_object().map(|o| !o.is_empty()).unwrap_or(false))
    {
        updated.insert("tunnel".into(), tunnel.clone());
    }
    if let Some(ingress_raw) = body.get("ingress").filter(|v| v.is_object()) {
        let ingress = validate_ingress(ingress_raw, &auth_provider)?;
        updated.insert("ingress".into(), ingress);
    } else if !updated.contains_key("ingress") {
        updated.insert(
            "ingress".into(),
            json!({"mode": "none", "hostname": "", "public": false, "backends": []}),
        );
    }
    let rotate = body["rotate_token"].as_bool().unwrap_or(false)
        || updated
            .get("join_token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty();
    if rotate {
        updated.insert(
            "join_token".into(),
            json!(format!("amj_{}", random_token(24))),
        );
        updated.insert("join_token_owner".into(), json!(admin.username));
    } else if updated
        .get("join_token_owner")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        updated.insert("join_token_owner".into(), json!(admin.username));
    }
    let updated_value = Value::Object(updated);
    save_mesh_config(&state, &updated_value)?;
    Ok(Json(json!({
        "ok": true,
        "mesh": updated_value,
        "warnings": mesh_warnings(&updated_value),
    })))
}

fn mesh_node_from_row(row: &crate::db::Row) -> Value {
    let roles: Value = serde_json::from_str(&row_str(row, "roles")).unwrap_or_else(|_| json!([]));
    json!({
        "id": row_str(row, "id"),
        "hostname": row_str(row, "hostname"),
        "tailscale_name": row_str(row, "tailscale_name"),
        "tailnet_ip": row_str(row, "tailnet_ip"),
        "roles": roles,
        "control_url": row_str(row, "control_url"),
        "coordinator_url": row_str(row, "coordinator_url"),
        "healthy": row_i64(row, "healthy") != 0,
        "last_seen": row_f64(row, "last_seen"),
    })
}

pub fn list_mesh_nodes(state: &AppState) -> Vec<Value> {
    state
        .db
        .query(
            "SELECT id, hostname, tailscale_name, tailnet_ip, roles, control_url, coordinator_url, healthy, last_seen FROM mesh_nodes ORDER BY id",
            &[],
        )
        .unwrap_or_default()
        .iter()
        .map(mesh_node_from_row)
        .collect()
}

pub async fn register_mesh_node_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = body["id"].as_str().unwrap_or("").trim().to_string();
    if !crate::state::valid_identifier(&id) {
        return Err(ApiError::new(422, "Invalid node id."));
    }
    let hostname = body["hostname"].as_str().unwrap_or("").trim().to_string();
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
    let coordinator_url = body["coordinator_url"]
        .as_str()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    for (label, url) in [
        ("control_url", &control_url),
        ("coordinator_url", &coordinator_url),
    ] {
        if !url.is_empty() && !crate::state::valid_http_url(url) {
            return Err(ApiError::new(
                422,
                format!("{label} must start with http:// or https://"),
            ));
        }
    }
    let roles: Vec<String> = body["roles"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_else(|| vec!["storage".to_string()]);
    let healthy = body["healthy"].as_bool().unwrap_or(true);
    let now = now_secs();
    state
        .db
        .execute(
            "INSERT OR REPLACE INTO mesh_nodes(id, hostname, tailscale_name, tailnet_ip, roles, control_url, coordinator_url, healthy, last_seen) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            &[
                json!(id),
                json!(hostname),
                json!(tailscale_name),
                json!(tailnet_ip),
                json!(serde_json::to_string(&roles).unwrap_or_else(|_| "[]".into())),
                json!(control_url),
                json!(coordinator_url),
                json!(if healthy { 1 } else { 0 }),
                json!(now),
            ],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let row = state
        .db
        .query_one(
            "SELECT id, hostname, tailscale_name, tailnet_ip, roles, control_url, coordinator_url, healthy, last_seen FROM mesh_nodes WHERE id = ?1",
            &[json!(id)],
        )
        .ok()
        .flatten()
        .ok_or_else(|| ApiError::internal("node disappeared"))?;
    Ok(Json(json!({"ok": true, "node": mesh_node_from_row(&row)})))
}

pub async fn list_mesh_nodes_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_user(&state, &headers)?;
    Ok(Json(json!({"nodes": list_mesh_nodes(&state)})))
}

pub async fn delete_mesh_node_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    state
        .db
        .execute("DELETE FROM mesh_nodes WHERE id = ?1", &[json!(id)])
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({"ok": true})))
}

pub fn upsert_mesh_node(
    state: &AppState,
    id: &str,
    hostname: &str,
    tailscale_name: &str,
    tailnet_ip: &str,
    roles: Vec<String>,
    control_url: &str,
    coordinator_url: &str,
) -> Result<(), String> {
    let now = now_secs();
    state
        .db
        .execute(
            "INSERT INTO mesh_nodes(id, hostname, tailscale_name, tailnet_ip, roles, control_url, coordinator_url, healthy, last_seen) VALUES(?1,?2,?3,?4,?5,?6,?7,1,?8) \
             ON CONFLICT(id) DO UPDATE SET hostname=excluded.hostname, tailscale_name=excluded.tailscale_name, tailnet_ip=excluded.tailnet_ip, roles=excluded.roles, control_url=excluded.control_url, coordinator_url=excluded.coordinator_url, healthy=1, last_seen=excluded.last_seen",
            &[
                json!(id),
                json!(hostname),
                json!(tailscale_name),
                json!(tailnet_ip),
                json!(serde_json::to_string(&roles).unwrap_or_else(|_| "[]".into())),
                json!(control_url),
                json!(coordinator_url),
                json!(now),
            ],
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn touch_mesh_node(state: &AppState, id: &str) {
    let _ = state.db.execute(
        "UPDATE mesh_nodes SET healthy = 1, last_seen = ?1 WHERE id = ?2",
        &[json!(now_secs()), json!(id)],
    );
}

pub fn register_control_node(state: &AppState) {
    let (ts_name, ts_ip) = crate::state::tailscale_identity();
    let hostname = crate::state::hostname();
    let id = {
        let configured = crate::state::env_trim("NODE_ID", "");
        if configured.is_empty() {
            if ts_name.is_empty() {
                hostname.clone()
            } else {
                ts_name.split('.').next().unwrap_or(&ts_name).to_string()
            }
        } else {
            configured
        }
    };
    let roles_raw = crate::state::env_trim("NODE_ROLES", "control");
    let mut roles: Vec<String> = roles_raw
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if !roles.iter().any(|r| r == "control") {
        roles.push("control".into());
    }
    let port = crate::state::env_trim("APP_PORT", "7361");
    let control_url = if !state.control_url.trim().is_empty() {
        state.control_url.trim_end_matches('/').to_string()
    } else if !ts_name.is_empty() {
        format!("http://{ts_name}:{port}")
    } else {
        format!("http://{hostname}:{port}")
    };
    let coordinator_url = state.coordinator_url.clone();
    if let Err(e) = upsert_mesh_node(
        state,
        &id,
        &hostname,
        &ts_name,
        &ts_ip,
        roles,
        &control_url,
        &coordinator_url,
    ) {
        eprintln!("warning: register control node in mesh_nodes: {e}");
    } else {
        println!("Registered mesh node '{id}' at {control_url}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_join_info_prefers_leader_and_includes_only_voters() {
        let status = json!({
            "store": {
                "leader": {"node_id": "node-b", "addr": "100.64.0.11:4002"},
                "nodes": [
                    {"id": "node-a", "addr": "100.64.0.10:4002", "suffrage": "voter"},
                    {"id": "node-b", "addr": "100.64.0.11:4002", "suffrage": "voter"},
                    {"id": "node-c", "addr": "100.64.0.12:4002", "suffrage": "non-voter"},
                ],
            }
        });
        let info = server_join_info_from_status(&status);
        assert_eq!(info["rqlite_join"], "100.64.0.11:4002");
        assert_eq!(info["leader"], "node-b");
        assert_eq!(info["voters"].as_array().unwrap().len(), 2);
        assert_eq!(info["voters"][1]["leader"], true);
    }
}
