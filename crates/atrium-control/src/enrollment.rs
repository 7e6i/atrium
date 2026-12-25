//! Per-administrator server enrollment tokens.
//!
//! A logged-in administrator mints a short-lived token bound to their own
//! account. Setup uses the token once to initialize a new server; the token
//! can only claim one node id (but that same node may re-register with it).

use crate::auth::{constant_time_eq, require_admin};
use crate::db::{now_secs, random_token, setting_json, set_setting_json};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Map, Value};
use std::sync::Arc;

const ENROLLMENT_SETTING: &str = "server_enrollment_tokens";

fn load_tokens(state: &AppState) -> Map<String, Value> {
    setting_json(&state.db, ENROLLMENT_SETTING)
        .ok()
        .flatten()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn save_tokens(state: &AppState, tokens: &Map<String, Value>) -> ApiResult<()> {
    set_setting_json(&state.db, ENROLLMENT_SETTING, &Value::Object(tokens.clone()))
        .map_err(|e| ApiError::internal(e.to_string()))
}

fn prune_expired(tokens: &mut Map<String, Value>) -> bool {
    let before = tokens.len();
    let now = now_secs();
    let expired: Vec<String> = tokens
        .iter()
        .filter(|(_, value)| value["expires_at"].as_f64().unwrap_or(0.0) <= now)
        .map(|(token, _)| token.clone())
        .collect();
    for token in expired {
        tokens.remove(&token);
    }
    tokens.len() != before
}

fn find_token(tokens: &Map<String, Value>, supplied: &str) -> Option<(String, Value)> {
    tokens
        .iter()
        .find(|(token, _)| constant_time_eq(token.as_bytes(), supplied.as_bytes()))
        .map(|(token, value)| (token.clone(), value.clone()))
}

fn valid_admin_owner(state: &AppState, token: &Value) -> ApiResult<String> {
    let owner = token["admin"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if owner.is_empty() {
        return Err(ApiError::forbidden("Enrollment token has no owner."));
    }
    match crate::auth::get_user(state, &owner) {
        Some(user) if user.role == "admin" => Ok(owner),
        _ => Err(ApiError::forbidden(
            "Enrollment token owner is no longer an administrator.",
        )),
    }
}

/// Validate an enrollment token for `/api/mesh/join`.
///
/// Returns `Ok(Some(owner))` for a valid enrollment token, `Ok(None)` when the
/// supplied value is not an enrollment token (so legacy mesh join tokens can
/// still be checked), and `Err` for an expired/revoked/owner-invalid token.
pub fn validate_for_join(state: &AppState, supplied: &str) -> ApiResult<Option<String>> {
    if supplied.trim().is_empty() {
        return Ok(None);
    }
    let mut tokens = load_tokens(state);
    let before = tokens.len();
    prune_expired(&mut tokens);
    if tokens.len() != before {
        let _ = save_tokens(state, &tokens);
    }
    let Some((_, token)) = find_token(&tokens, supplied) else {
        return Ok(None);
    };
    // A matching expired token was pruned above; treat it as invalid.
    Ok(Some(valid_admin_owner(state, &token)?))
}

/// Consume/bind an enrollment token for one node registration.
///
/// Returns `Ok(Some(owner))` if the supplied value is a valid enrollment
/// token. The first node id claims the token; only that same node id may
/// re-register with it.
pub fn consume_for_node(state: &AppState, node_id: &str, supplied: &str) -> ApiResult<Option<String>> {
    if supplied.trim().is_empty() {
        return Ok(None);
    }
    let mut tokens = load_tokens(state);
    let before = tokens.len();
    prune_expired(&mut tokens);
    if tokens.len() != before {
        let _ = save_tokens(state, &tokens);
    }
    let Some((token_key, mut token)) = find_token(&tokens, supplied) else {
        return Ok(None);
    };
    let owner = valid_admin_owner(state, &token)?;
    if let Some(bound) = token["used_by_node_id"].as_str().filter(|s| !s.trim().is_empty()) {
        if bound != node_id {
            return Err(ApiError::forbidden(
                "This enrollment token has already been used by another server.",
            ));
        }
    } else {
        let now = now_secs();
        if let Some(obj) = token.as_object_mut() {
            obj.insert("used_by_node_id".into(), json!(node_id));
            obj.insert("used_at".into(), json!(now));
        }
        tokens.insert(token_key, token);
        save_tokens(state, &tokens)?;
    }
    Ok(Some(owner))
}

/// Admin: mint an enrollment token bound to the signed-in administrator.
pub async fn create_enrollment_token_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let admin = require_admin(&state, &headers)?;
    let expires_hours = body["expires_hours"]
        .as_u64()
        .unwrap_or(24)
        .clamp(1, 24 * 30);
    let now = now_secs();
    let expires_at = now + (expires_hours as f64) * 3600.0;
    let plaintext = format!("ame_{}", random_token(24));
    let mut tokens = load_tokens(&state);
    prune_expired(&mut tokens);
    tokens.insert(
        plaintext.clone(),
        json!({
            "admin": admin.username,
            "created_at": now,
            "expires_at": expires_at,
        }),
    );
    save_tokens(&state, &tokens)?;
    Ok(Json(json!({
        "ok": true,
        "token": plaintext,
        "owner": admin.username,
        "created_at": now,
        "expires_at": expires_at,
    })))
}

/// Admin: list active enrollment tokens and their claim state.
pub async fn list_enrollment_tokens_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    let mut tokens = load_tokens(&state);
    let before = tokens.len();
    prune_expired(&mut tokens);
    if tokens.len() != before {
        let _ = save_tokens(&state, &tokens);
    }
    let mut list: Vec<Value> = tokens
        .iter()
        .map(|(token, value)| {
            json!({
                "token": token,
                "owner": value["admin"].as_str().unwrap_or(""),
                "created_at": value["created_at"].as_f64().unwrap_or(0.0),
                "expires_at": value["expires_at"].as_f64().unwrap_or(0.0),
                "used_by_node_id": value["used_by_node_id"],
                "used_at": value["used_at"],
            })
        })
        .collect();
    list.sort_by(|a, b| {
        b["created_at"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["created_at"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(Json(json!({"tokens": list})))
}

/// Admin: revoke an enrollment token.
pub async fn revoke_enrollment_token_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> ApiResult<Json<Value>> {
    require_admin(&state, &headers)?;
    let mut tokens = load_tokens(&state);
    let Some((key, _)) = find_token(&tokens, &token) else {
        return Err(ApiError::not_found("Enrollment token not found."));
    };
    tokens.remove(&key);
    save_tokens(&state, &tokens)?;
    Ok(Json(json!({"ok": true})))
}
