use crate::db::{
    now_secs, random_bytes, row_i64, row_opt_str, row_str, session_token, setting_json,
    PBKDF2_ITERATIONS, SESSION_TTL_SECONDS,
};
use crate::error::{json_response, ApiError, ApiResult};
use crate::state::{env_trim, request_origin, AppState};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use pbkdf2::pbkdf2_hmac;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::time::Duration;

pub const COOKIE_NAME: &str = "atrium_session";
pub const NETWORK_MODES: [&str; 4] = ["tailscale", "public-dns", "cloudflare-tunnel", "local"];
pub const PUBLIC_NETWORK_MODES: [&str; 2] = ["public-dns", "cloudflare-tunnel"];
pub const AUTH_MODES: [&str; 3] = ["local", "hybrid", "oidc"];

#[derive(Clone, Debug)]
pub struct UserRec {
    pub username: String,
    pub salt: String,
    pub hash: String,
    pub iterations: u32,
    pub role: String,
    pub provider: String,
    pub subject: String,
    pub display_name: String,
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn hash_password(password: &str, salt: &[u8], iterations: u32) -> String {
    let mut out = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations, &mut out);
    hex::encode(out)
}

fn user_from_row(row: &crate::db::Row) -> UserRec {
    UserRec {
        username: row_str(row, "username"),
        salt: row_str(row, "salt"),
        hash: row_str(row, "hash"),
        iterations: row_i64(row, "iterations").max(1) as u32,
        role: row_opt_str(row, "role").unwrap_or_else(|| "member".into()),
        provider: row_opt_str(row, "provider").unwrap_or_else(|| "local".into()),
        subject: row_opt_str(row, "subject").unwrap_or_default(),
        display_name: row_opt_str(row, "display_name").unwrap_or_default(),
    }
}

pub fn get_user(state: &AppState, username: &str) -> Option<UserRec> {
    state
        .db
        .query_one(
            "SELECT username, salt, hash, iterations, role, provider, subject, display_name FROM users WHERE username = ?1",
            &[json!(username)],
        )
        .ok()
        .flatten()
        .as_ref()
        .map(user_from_row)
}

pub fn list_users(state: &AppState) -> BTreeMap<String, UserRec> {
    let mut users = BTreeMap::new();
    if let Ok(rows) = state.db.query(
        "SELECT username, salt, hash, iterations, role, provider, subject, display_name FROM users ORDER BY username",
        &[],
    ) {
        for row in rows {
            let user = user_from_row(&row);
            users.insert(user.username.clone(), user);
        }
    }
    users
}

pub fn user_count_checked(state: &AppState) -> Option<usize> {
    state
        .db
        .query_one("SELECT COUNT(*) AS n FROM users", &[])
        .ok()
        .flatten()
        .map(|row| row_i64(&row, "n").max(0) as usize)
}

pub fn user_count(state: &AppState) -> usize {
    user_count_checked(state).unwrap_or(0)
}

pub fn admin_count(state: &AppState) -> usize {
    state
        .db
        .query_one("SELECT COUNT(*) AS n FROM users WHERE role = 'admin'", &[])
        .ok()
        .flatten()
        .map(|row| row_i64(&row, "n").max(0) as usize)
        .unwrap_or(0)
}

pub fn setup_complete(state: &AppState) -> bool {
    // If the database cannot answer right now, treat the mesh as already set
    // up: a failed query must never turn the login page into the first-run
    // setup wizard (or let someone create a second administrator).
    let Some(count) = user_count_checked(state) else {
        return true;
    };
    if count > 0 {
        return true;
    }
    matches!(
        setting_json(&state.db, "mesh_bootstrapped").ok().flatten(),
        Some(Value::Bool(true))
    )
}

pub fn validate_username(raw: &str) -> ApiResult<String> {
    let username = raw.trim().to_string();
    if !crate::state::valid_identifier(&username) {
        return Err(ApiError::bad_request(
            "Username must be 1-64 characters: letters, numbers, '.', '_' or '-'.",
        ));
    }
    Ok(username)
}

pub fn create_session(state: &AppState, username: &str) -> String {
    let token = session_token();
    let now = now_secs();
    let _ = state.db.execute_batch(&[
        ("DELETE FROM sessions WHERE expires < ?1", vec![json!(now)]),
        (
            "INSERT INTO sessions(token, username, expires) VALUES(?1, ?2, ?3)",
            vec![
                json!(token),
                json!(username),
                json!(now + SESSION_TTL_SECONDS as f64),
            ],
        ),
    ]);
    token
}

pub fn session_cookie(token: &str) -> String {
    format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECONDS}; Path=/")
}

pub fn clear_cookie() -> String {
    format!("{COOKIE_NAME}=; HttpOnly; SameSite=Lax; Max-Age=0; Path=/")
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE).iter() {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

/// The raw session cookie value for this request, used as the key for
/// in-memory unlocked data keys.
pub fn session_token_of(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, COOKIE_NAME)
}

fn database_unavailable(err: impl std::fmt::Display) -> ApiError {
    ApiError::new(503, format!("mesh database unavailable: {err}"))
}

/// Resolve the session cookie to a user.
///
/// `Ok(None)` means the caller is genuinely not signed in (no cookie, an
/// unknown session or an expired one). A failing database query is an error,
/// never `Ok(None)`: during a brief rqlite leader election every request
/// would otherwise look unauthorized and log the user out.
pub fn current_user_checked(
    state: &AppState,
    headers: &HeaderMap,
) -> ApiResult<Option<UserRec>> {
    let Some(token) = cookie_value(headers, COOKIE_NAME) else {
        return Ok(None);
    };
    let row = state
        .db
        .query_one(
            "SELECT username, expires FROM sessions WHERE token = ?1",
            &[json!(token)],
        )
        .map_err(database_unavailable)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let expires = crate::db::row_f64(&row, "expires");
    if expires < now_secs() {
        let _ = state
            .db
            .execute("DELETE FROM sessions WHERE token = ?1", &[json!(token)]);
        return Ok(None);
    }
    let username = row_str(&row, "username");
    let user = state
        .db
        .query_one(
            "SELECT username, salt, hash, iterations, role, provider, subject, display_name FROM users WHERE username = ?1",
            &[json!(username)],
        )
        .map_err(database_unavailable)?;
    Ok(user.as_ref().map(user_from_row))
}

pub fn current_user(state: &AppState, headers: &HeaderMap) -> Option<UserRec> {
    current_user_checked(state, headers).ok().flatten()
}

pub fn require_user(state: &AppState, headers: &HeaderMap) -> ApiResult<UserRec> {
    current_user_checked(state, headers)?
        .ok_or_else(|| ApiError::unauthorized("Not authenticated"))
}

pub fn require_admin(state: &AppState, headers: &HeaderMap) -> ApiResult<UserRec> {
    let user = require_user(state, headers)?;
    if user.role != "admin" {
        return Err(ApiError::forbidden("Administrator access required."));
    }
    Ok(user)
}

pub fn oidc_config() -> Value {
    let issuer = env_trim("OIDC_ISSUER", "");
    let issuer = issuer.trim_end_matches('/').to_string();
    let client_id = env_trim("OIDC_CLIENT_ID", "");
    json!({
        "issuer": issuer,
        "client_id": client_id,
        "client_secret": env_trim("OIDC_CLIENT_SECRET", ""),
        "scopes": env_trim("OIDC_SCOPES", "openid profile email"),
        "redirect_uri": env_trim("OIDC_REDIRECT_URI", ""),
        "label": env_trim("OIDC_LABEL", "Single sign-on (OIDC)"),
        "configured": !issuer.is_empty() && !client_id.is_empty(),
    })
}

pub fn auth_mode() -> String {
    let configured = env_trim("AUTH_MODE", "").to_lowercase();
    if AUTH_MODES.contains(&configured.as_str()) {
        return configured;
    }
    if oidc_config()["configured"].as_bool().unwrap_or(false) {
        "hybrid".to_string()
    } else {
        "local".to_string()
    }
}

pub fn local_auth_enabled() -> bool {
    matches!(auth_mode().as_str(), "local" | "hybrid")
}

pub fn oidc_enabled() -> bool {
    matches!(auth_mode().as_str(), "hybrid" | "oidc")
        && oidc_config()["configured"].as_bool().unwrap_or(false)
}

pub fn auth_providers() -> Vec<Value> {
    let cfg = oidc_config();
    let mut providers = Vec::new();
    if local_auth_enabled() {
        providers.push(json!({
            "id": "local",
            "type": "password",
            "label": "Username and password",
            "enabled": true,
        }));
    }
    let enabled = oidc_enabled();
    providers.push(json!({
        "id": "oidc",
        "type": "oidc",
        "label": cfg["label"],
        "enabled": enabled,
        "issuer": if cfg["issuer"].as_str().unwrap_or("").is_empty() { Value::Null } else { cfg["issuer"].clone() },
        "login_url": if enabled { Value::String("/api/auth/oidc/login".into()) } else { Value::Null },
    }));
    providers
}

pub fn auth_payload(state: &AppState, headers: &HeaderMap, user: &UserRec) -> Value {
    let _ = headers;
    json!({
        "authenticated": true,
        "username": user.username,
        "role": user.role,
        "is_admin": user.role == "admin",
        "needs_setup": !setup_complete(state),
        "mode": "central",
        "capabilities": {"mesh": true},
        "auth_mode": auth_mode(),
        "providers": auth_providers(),
    })
}

pub fn unauthenticated_payload(state: &AppState, headers: &HeaderMap) -> Value {
    let _ = headers;
    json!({
        "authenticated": false,
        "username": Value::Null,
        "role": Value::Null,
        "is_admin": false,
        "needs_setup": !setup_complete(state),
        "mode": "central",
        "capabilities": {"mesh": true},
        "auth_mode": auth_mode(),
        "providers": auth_providers(),
    })
}

pub async fn auth_providers_handler() -> Json<Value> {
    Json(json!({
        "auth_mode": auth_mode(),
        "local_enabled": local_auth_enabled(),
        "providers": auth_providers(),
    }))
}

pub async fn auth_me_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    match current_user_checked(&state, &headers)? {
        Some(user) => Ok(Json(auth_payload(&state, &headers, &user))),
        None => Ok(Json(unauthenticated_payload(&state, &headers))),
    }
}

pub async fn auth_setup_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    if !local_auth_enabled() {
        return Err(ApiError::forbidden(
            "Local password setup is disabled by the auth provider configuration.",
        ));
    }
    let username = validate_username(body["username"].as_str().unwrap_or(""))?;
    let password = body["password"].as_str().unwrap_or("");
    if password.chars().count() < 8 {
        return Err(ApiError::new(
            422,
            "Password must be at least 8 characters.",
        ));
    }
    let salt = random_bytes(16);
    let hash = hash_password(password, &salt, PBKDF2_ITERATIONS);
    let Some(existing_users) = user_count_checked(&state) else {
        return Err(ApiError::internal(
            "The mesh database is temporarily unavailable; try again.",
        ));
    };
    if existing_users > 0 {
        return Err(ApiError::conflict("A local account already exists."));
    }
    state
        .db
        .execute(
            "INSERT INTO users(username, salt, hash, iterations, role, provider) VALUES(?1,?2,?3,?4,?5,?6)",
            &[
                json!(username),
                json!(hex::encode(salt)),
                json!(hash),
                json!(PBKDF2_ITERATIONS),
                json!("admin"),
                json!("local"),
            ],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    // Nodes registered before any account existed (owner "default") belong
    // to the first administrator from now on.
    crate::nodes::claim_default_owner(&state, &username);
    let token = create_session(&state, &username);
    let user = get_user(&state, &username).ok_or_else(|| ApiError::internal("user missing"))?;
    let mut response = json_response(
        auth_payload(&state, &headers, &user),
        StatusCode::OK,
        Some(&session_cookie(&token)),
    );
    if !state.zero_trust {
        let login_key = crate::keys::ensure_local_key(&state, &username, password)?;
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
    Ok(response)
}

pub async fn auth_login_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    if !local_auth_enabled() {
        return Err(ApiError::forbidden(
            "Password sign-in is disabled; use the configured identity provider.",
        ));
    }
    let username = body["username"].as_str().unwrap_or("").trim().to_string();
    let password = body["password"].as_str().unwrap_or("");
    let Some(user) = get_user(&state, &username) else {
        tokio::time::sleep(Duration::from_millis(150)).await;
        return Err(ApiError::unauthorized("Invalid username or password."));
    };
    if user.provider != "local" {
        return Err(ApiError::forbidden(
            "This account signs in through an external identity provider.",
        ));
    }
    let salt = hex::decode(&user.salt).unwrap_or_default();
    let actual = hash_password(password, &salt, user.iterations.max(1));
    let matched = constant_time_eq(user.hash.as_bytes(), actual.as_bytes());
    if !matched {
        tokio::time::sleep(Duration::from_millis(150)).await;
        return Err(ApiError::unauthorized("Invalid username or password."));
    }
    let token = create_session(&state, &username);
    let mut response = json_response(
        auth_payload(&state, &headers, &user),
        StatusCode::OK,
        Some(&session_cookie(&token)),
    );
    if !state.zero_trust {
        let login_key = crate::keys::ensure_local_key(&state, &username, password)?;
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
    Ok(response)
}

pub async fn auth_logout_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Ok(user) = require_user(&state, &headers) {
        crate::repos::forget_owner(&state.coordinator_url, &user.username);
        if let Ok(mut keys) = state.unlocked_users.lock() {
            keys.remove(&user.username);
        }
    }
    if let Some(token) = cookie_value(&headers, COOKIE_NAME) {
        if let Ok(mut keys) = state.unlocked.lock() {
            keys.remove(&token);
        }
        let _ = state
            .db
            .execute("DELETE FROM sessions WHERE token = ?1", &[json!(token)]);
    }
    let mut response = json_response(json!({ "ok": true }), StatusCode::OK, Some(&clear_cookie()));
    if let Ok(value) = axum::http::HeaderValue::from_str(&crate::keys::clear_key_cookie()) {
        response
            .headers_mut()
            .append(axum::http::header::SET_COOKIE, value);
    }
    response
}

pub fn redirect_uri(headers: &HeaderMap) -> String {
    let cfg = oidc_config();
    let explicit = cfg["redirect_uri"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if !explicit.is_empty() {
        return explicit;
    }
    format!("{}/api/auth/oidc/callback", request_origin(headers))
}

pub async fn list_users_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_user(&state, &headers)?;
    let users = list_users(&state);
    let names: Vec<String> = users.keys().cloned().collect();
    let mut roles = serde_json::Map::new();
    for (name, rec) in &users {
        roles.insert(name.clone(), json!(rec.role));
    }
    Ok(Json(json!({"users": names, "roles": roles})))
}

pub async fn create_user_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    if !local_auth_enabled() {
        return Err(ApiError::forbidden(
            "Local password accounts are disabled by the auth configuration.",
        ));
    }
    let username = validate_username(body["username"].as_str().unwrap_or(""))?;
    let password = body["password"].as_str().unwrap_or("");
    if password.chars().count() < 8 {
        return Err(ApiError::new(
            422,
            "Password must be at least 8 characters.",
        ));
    }
    let role = body["role"]
        .as_str()
        .unwrap_or("member")
        .trim()
        .to_lowercase();
    if role != "admin" && role != "member" {
        return Err(ApiError::bad_request("Role must be 'admin' or 'member'."));
    }
    if get_user(&state, &username).is_some() {
        return Err(ApiError::conflict("User already exists."));
    }
    let salt = random_bytes(16);
    let hash = hash_password(password, &salt, PBKDF2_ITERATIONS);
    state
        .db
        .execute(
            "INSERT INTO users(username, salt, hash, iterations, role, provider) VALUES(?1,?2,?3,?4,?5,?6)",
            &[
                json!(username),
                json!(hex::encode(salt)),
                json!(hash),
                json!(PBKDF2_ITERATIONS),
                json!(role),
                json!("local"),
            ],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !state.zero_trust {
        let login_key = crate::keys::ensure_local_key(&state, &username, password)?;
        crate::keys::sync_key_to_owner_nodes(
            &state,
            &username,
            &login_key.key_id,
            &login_key.key,
        );
    }
    Ok(Json(
        json!({"ok": true, "username": username, "role": role}),
    ))
}

pub async fn update_user_role_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(username): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    let role = body["role"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if role != "admin" && role != "member" {
        return Err(ApiError::bad_request("Role must be 'admin' or 'member'."));
    }
    let Some(user) = get_user(&state, &username) else {
        return Err(ApiError::not_found("User not found."));
    };
    if user.role == "admin" && role != "admin" && admin_count(&state) <= 1 {
        return Err(ApiError::bad_request(
            "Cannot demote the last administrator.",
        ));
    }
    state
        .db
        .execute(
            "UPDATE users SET role = ?1 WHERE username = ?2",
            &[json!(role), json!(username)],
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "username": username,
        "role": role,
    })))
}

pub async fn delete_user_handler(
    State(state): State<std::sync::Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(username): axum::extract::Path<String>,
) -> ApiResult<Json<Value>> {
    let actor = require_admin(&state, &headers)?;
    if username == actor.username {
        return Err(ApiError::bad_request("Cannot delete the signed-in user."));
    }
    let Some(rec) = get_user(&state, &username) else {
        return Err(ApiError::not_found("User not found."));
    };
    if rec.role == "admin" && admin_count(&state) <= 1 {
        return Err(ApiError::bad_request(
            "Cannot delete the last administrator.",
        ));
    }
    let _ = state.db.execute_batch(&[
        (
            "DELETE FROM users WHERE username = ?1",
            vec![json!(username)],
        ),
        (
            "DELETE FROM sessions WHERE username = ?1",
            vec![json!(username)],
        ),
        (
            "DELETE FROM user_keys WHERE username = ?1",
            vec![json!(username)],
        ),
    ]);
    if let Ok(mut keys) = state.unlocked_users.lock() {
        keys.remove(&username);
    }
    Ok(Json(json!({"ok": true})))
}
