//! Client-facing server helpers for the zero-trust architecture.
//!
//! The server never sees plaintext data or the unwrapped data key. It only
//! stores an opaque, client-encrypted key vault blob per user so a new device
//! can unlock the account's data key after the user enters their local vault
//! passphrase (which is never transmitted here).

use crate::auth::require_user;
use crate::db::{setting_json, set_setting_json};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;

const MAX_VAULT_BYTES: usize = 64 * 1024;

fn vault_setting_key(username: &str) -> String {
    format!("client_vault:{username}")
}

/// `GET /api/client/vault`: opaque client-encrypted data-key backup.
pub async fn get_vault_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let vault = setting_json(&state.db, &vault_setting_key(&user.username))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({"vault": vault})))
}

/// `PUT /api/client/vault`: store the client's encrypted vault blob.
///
/// The blob is produced and unwrapped entirely on the client. The server only
/// validates its size/JSON shape and stores ciphertext.
pub async fn put_vault_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let vault = body.get("vault").cloned().ok_or_else(|| {
        ApiError::bad_request("Expected {\"vault\": <client-encrypted key vault>}.")
    })?;
    if vault.is_null() {
        return Err(ApiError::bad_request("vault cannot be null."));
    }
    let encoded = serde_json::to_vec(&vault).map_err(|e| ApiError::internal(e.to_string()))?;
    if encoded.len() > MAX_VAULT_BYTES {
        return Err(ApiError::bad_request("vault blob is too large."));
    }
    set_setting_json(&state.db, &vault_setting_key(&user.username), &vault)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({"ok": true})))
}

/// `GET /api/client/config`: routing/bootstrap hints for a signed-in client.
pub async fn client_config_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    Ok(Json(json!({
        "username": user.username,
        "role": user.role,
        "coordinator_url": state.coordinator_url,
        "control_url": state.control_url,
        "zero_trust": state.zero_trust,
    })))
}
