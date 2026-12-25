//! Admin-issued invite codes for onboarding new mesh accounts.

use crate::auth::{
    auth_payload, constant_time_eq, create_session, get_user, hash_password, local_auth_enabled,
    require_admin, session_cookie, setup_complete, validate_username,
};
use crate::db::{
    now_secs, random_bytes, random_token, setting_json, set_setting_json, PBKDF2_ITERATIONS,
};
use crate::error::{json_response, ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde_json::{json, Map, Value};
use std::sync::Arc;

const INVITES_SETTING: &str = "mesh_invites";

fn load_invites(state: &AppState) -> Map<String, Value> {
    setting_json(&state.db, INVITES_SETTING)
        .ok()
        .flatten()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn save_invites(state: &AppState, invites: &Map<String, Value>) -> ApiResult<()> {
    set_setting_json(&state.db, INVITES_SETTING, &Value::Object(invites.clone()))
        .map_err(|e| ApiError::internal(e.to_string()))
}

fn active_invites(invites: &mut Map<String, Value>) -> Vec<Value> {
    let now = now_secs();
    let expired: Vec<String> = invites
        .iter()
        .filter(|(_, value)| value["expires_at"].as_f64().unwrap_or(0.0) <= now)
        .map(|(token, _)| token.clone())
        .collect();
    for token in expired {
        invites.remove(&token);
    }
    let mut list: Vec<Value> = invites
        .iter()
        .map(|(token, value)| {
            json!({
                "token": token,
                "role": value["role"].as_str().unwrap_or("member"),
                "created_by": value["created_by"].as_str().unwrap_or(""),
                "created_at": value["created_at"].as_f64().unwrap_or(0.0),
                "expires_at": value["expires_at"].as_f64().unwrap_or(0.0),
            })
        })
        .collect();
    list.sort_by(|a, b| {
        a["created_at"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&b["created_at"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    list
}

/// Admin: create an invite code for a new user account.
pub async fn create_invite_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let admin = require_admin(&state, &headers)?;
    let role = body["role"]
        .as_str()
        .unwrap_or("member")
        .trim()
        .to_lowercase();
    if role != "admin" && role != "member" {
        return Err(ApiError::bad_request("Role must be 'admin' or 'member'."));
    }
    let expires_hours = body["expires_hours"]
        .as_u64()
        .unwrap_or(168)
        .clamp(1, 24 * 30);
    let now = now_secs();
    let expires_at = now + (expires_hours as f64) * 3600.0;
    let token = format!("ami_{}", random_token(24));
    let mut invites = load_invites(&state);
    invites.insert(
        token.clone(),
        json!({
            "role": role,
            "created_by": admin.username,
            "created_at": now,
            "expires_at": expires_at,
        }),
    );
    save_invites(&state, &invites)?;
    Ok(Json(json!({
        "ok": true,
        "invite": {
            "token": token,
            "role": role,
            "created_by": admin.username,
            "created_at": now,
            "expires_at": expires_at,
        }
    })))
}

/// Admin: list current unexpired invites.
pub async fn list_invites_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    let mut invites = load_invites(&state);
    let before = invites.len();
    let list = active_invites(&mut invites);
    if invites.len() != before {
        let _ = save_invites(&state, &invites);
    }
    Ok(Json(json!({ "invites": list })))
}

/// Admin: revoke an invite code.
pub async fn revoke_invite_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    let mut invites = load_invites(&state);
    if invites.remove(&token).is_none() {
        return Err(ApiError::not_found("Invite not found."));
    }
    save_invites(&state, &invites)?;
    Ok(Json(json!({"ok": true})))
}

/// Public onboarding: create a new member account using an admin invite code.
pub async fn register_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<axum::response::Response> {
    if !local_auth_enabled() {
        return Err(ApiError::forbidden(
            "Local password accounts are disabled; use the configured identity provider.",
        ));
    }
    if !setup_complete(&state) {
        return Err(ApiError::conflict(
            "No administrator account exists yet. Complete first-run admin setup first.",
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
    let supplied_token = body["invite_code"].as_str().unwrap_or("").trim();
    if supplied_token.is_empty() {
        return Err(ApiError::bad_request("An invite code is required."));
    }
    if get_user(&state, &username).is_some() {
        return Err(ApiError::conflict("User already exists."));
    }
    let mut invites = load_invites(&state);
    let now = now_secs();
    let found = invites
        .iter()
        .find(|(token, _)| constant_time_eq(token.as_bytes(), supplied_token.as_bytes()))
        .map(|(token, value)| (token.clone(), value.clone()));
    let Some((token, invite)) = found else {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        return Err(ApiError::forbidden("Invalid or expired invite code."));
    };
    if invite["expires_at"].as_f64().unwrap_or(0.0) <= now {
        invites.remove(&token);
        let _ = save_invites(&state, &invites);
        return Err(ApiError::forbidden("Invalid or expired invite code."));
    }
    let role = invite["role"].as_str().unwrap_or("member");
    let role = if role == "admin" { "admin" } else { "member" };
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
    invites.remove(&token);
    save_invites(&state, &invites)?;
    let login_key = if !state.zero_trust {
        Some(crate::keys::ensure_local_key(&state, &username, password)?)
    } else {
        None
    };
    let session = create_session(&state, &username);
    let user = get_user(&state, &username).ok_or_else(|| ApiError::internal("user missing"))?;
    let mut response = json_response(
        auth_payload(&state, &headers, &user),
        StatusCode::OK,
        Some(&session_cookie(&session)),
    );
    if let Some(login_key) = login_key {
        crate::keys::remember_and_cookie(
            &state,
            &headers,
            &session,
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
