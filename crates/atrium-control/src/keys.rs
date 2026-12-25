//! Per-user encryption keys: automatic setup, password wrapping and rotation.
//!
//! Atrium roots stay plaintext (they are the working copy on your machine).
//! Everything written to the pool is encrypted with a random per-user data key.
//! The server stores only the **wrapped** data key: the key-encryption key is
//! derived from the account's login password, so signing in automatically
//! unlocks the data key and no separate encryption passphrase exists.
//!
//! When the password changes the same data key is re-wrapped under the new
//! password (existing backups stay readable) and queued for the user's nodes.

use crate::auth::{require_user, session_token_of, UserRec};
use crate::db::{
    now_secs, random_bytes, row_f64, row_i64, row_str, set_setting_json, SESSION_TTL_SECONDS,
};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use atrium_core::crypto::{
    b64, derive_kek, seal, to_key, unb64, DEFAULT_ITERATIONS, KEY_LEN, SALT_LEN,
};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;

/// Key wrapping uses PBKDF2-HMAC-SHA256 with a per-key salt.
pub const PASSWORD_KDF: &str = "pbkdf2-sha256";
pub const ALLOWED_KDF: [&str; 1] = [PASSWORD_KDF];

fn stored_key(state: &AppState, username: &str) -> Option<crate::db::Row> {
    state
        .db
        .query_one(
            "SELECT key_id, kdf, salt, nonce, wrapped_key, iterations, created_at \
             FROM user_keys WHERE username = ?1",
            &[json!(username)],
        )
        .ok()
        .flatten()
}

fn unwrap_stored_raw(row: &crate::db::Row, secret: &str) -> Option<[u8; KEY_LEN]> {
    let salt = unb64(&row_str(row, "salt")).ok()?;
    let wrapped = unb64(&row_str(row, "wrapped_key")).ok()?;
    let iterations = row_i64(row, "iterations").max(1) as u32;
    let kek = derive_kek(secret, &salt, iterations);
    let opened = atrium_core::crypto::open(&kek, &wrapped, b"atrium-data-key").ok()?;
    to_key(&opened).ok()
}

fn material_for_key(
    data_key: &[u8; KEY_LEN],
    secret: &str,
    key_id: String,
    kdf: &str,
) -> ApiResult<Value> {
    let salt = random_bytes(SALT_LEN);
    let kek = derive_kek(secret, &salt, DEFAULT_ITERATIONS);
    let wrapped = seal(&kek, data_key, b"atrium-data-key")
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json!({
        "kdf": kdf,
        "salt": b64(&salt),
        "nonce": b64(&wrapped[..12]),
        "wrapped_key": b64(&wrapped),
        "iterations": DEFAULT_ITERATIONS,
        "key_id": key_id,
    }))
}

fn new_key(secret: &str, kdf: &str) -> ApiResult<([u8; KEY_LEN], Value)> {
    let data_key = to_key(&random_bytes(KEY_LEN)).map_err(|e| ApiError::internal(e.to_string()))?;
    let key_id = format!("key_{}", crate::db::random_token(8));
    let material = material_for_key(&data_key, secret, key_id, kdf)?;
    Ok((data_key, material))
}

fn key_material_values(username: &str, material: &Value) -> Vec<Value> {
    vec![
        json!(username),
        json!(material["key_id"]),
        json!(material["kdf"]),
        json!(material["salt"]),
        json!(material["nonce"]),
        json!(material["wrapped_key"]),
        json!(material["iterations"]
            .as_u64()
            .unwrap_or(DEFAULT_ITERATIONS as u64)),
        json!(now_secs()),
    ]
}

const STORE_KEY_SQL: &str =
    "INSERT OR REPLACE INTO user_keys(username, key_id, kdf, salt, nonce, wrapped_key, iterations, created_at) \
     VALUES(?1,?2,?3,?4,?5,?6,?7,?8)";

fn store_key(state: &AppState, username: &str, material: &Value) -> ApiResult<String> {
    let key_id = material["key_id"].as_str().unwrap_or("key").to_string();
    state
        .db
        .execute(STORE_KEY_SQL, &key_material_values(username, material))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(key_id)
}

/// Insert the data key into the per-process session maps for `token`.
pub fn remember_session_key(
    state: &AppState,
    token: &str,
    username: &str,
    key: &[u8; KEY_LEN],
) {
    if let Ok(mut map) = state.unlocked.lock() {
        map.insert(token.to_string(), *key);
    }
    if let Ok(mut users) = state.unlocked_users.lock() {
        users.insert(username.to_string(), *key);
    }
}

/// Current unlocked data key for a user, if any of their sessions unlocked it
/// in this control process. Used to deliver the key to nodes automatically.
pub fn unlocked_key_for_user(state: &AppState, username: &str) -> Option<(String, [u8; KEY_LEN])> {
    let key_id = key_id_for(state, username)?;
    let key = state
        .unlocked_users
        .lock()
        .ok()
        .and_then(|map| map.get(username).copied())?;
    Some((key_id, key))
}

/// Queue a user's data key for every node they own that does not report it.
pub fn sync_key_to_owner_nodes(
    state: &AppState,
    username: &str,
    key_id: &str,
    key: &[u8; KEY_LEN],
) {
    if let Err(err) = crate::nodes::queue_key_for_owner(state, username, key_id, key) {
        eprintln!("warning: queue encryption key for {username}: {err:?}");
    }
}

pub const KEY_COOKIE: &str = "atrium_key";

fn key_cookie_value(headers: &HeaderMap, key: &[u8; KEY_LEN]) -> String {
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or("").trim() == "https")
        .unwrap_or(false);
    let secure = if secure { "; Secure" } else { "" };
    // HttpOnly: scripts (and XSS) never see it; Strict: not sent cross-site.
    // Lasts as long as the login session so reopening the browser does not
    // ask for a second encryption passphrase.
    format!(
        "{KEY_COOKIE}={}; HttpOnly; SameSite=Strict; Max-Age={SESSION_TTL_SECONDS}; Path=/{secure}",
        hex::encode(key)
    )
}

pub fn clear_key_cookie() -> String {
    format!("{KEY_COOKIE}=; HttpOnly; SameSite=Strict; Max-Age=0; Path=/")
}

fn attach_key_cookie(response: &mut Response, headers: &HeaderMap, key: &[u8; KEY_LEN]) {
    if let Ok(value) = HeaderValue::from_str(&key_cookie_value(headers, key)) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

fn with_key_cookie(json: Value, headers: &HeaderMap, key: &[u8; KEY_LEN]) -> Response {
    let mut response = Json(json).into_response();
    attach_key_cookie(&mut response, headers, key);
    response
}

/// Data key for the current session, if unlocked. The in-memory map covers
/// the node that unwrapped the password; the HttpOnly key cookie lets every
/// node in the mesh serve requests without sharing the raw key at rest.
pub fn session_key(state: &AppState, headers: &HeaderMap) -> Option<[u8; KEY_LEN]> {
    if let Some(token) = session_token_of(headers) {
        if let Some(key) = state
            .unlocked
            .lock()
            .ok()
            .and_then(|map| map.get(&token).copied())
        {
            return Some(key);
        }
    }
    let raw = crate::auth::cookie_value(headers, KEY_COOKIE)?;
    let bytes = hex::decode(raw.trim()).ok()?;
    to_key(&bytes).ok()
}

pub fn key_id_for(state: &AppState, username: &str) -> Option<String> {
    stored_key(state, username).map(|row| row_str(&row, "key_id"))
}

pub fn user_has_key(state: &AppState, username: &str) -> bool {
    stored_key(state, username).is_some()
}

pub struct LoginKey {
    pub key_id: String,
    pub key: [u8; KEY_LEN],
    pub created: bool,
}

/// Ensure a local account has a password-wrapped data key and unwrap it for
/// this login. Alpha has no migration path: if an old/unreadable key row is
/// still present, replace it with a fresh key wrapped under the password.
pub fn ensure_local_key(state: &AppState, username: &str, password: &str) -> ApiResult<LoginKey> {
    if let Some(row) = stored_key(state, username) {
        if let Some(key) = unwrap_stored_raw(&row, password) {
            let _ = set_setting_json(&state.db, "encryption_enabled", &json!(true));
            return Ok(LoginKey {
                key_id: row_str(&row, "key_id"),
                key,
                created: false,
            });
        }
    }
    let (key, material) = new_key(password, PASSWORD_KDF)?;
    let key_id = store_key(state, username, &material)?;
    let _ = set_setting_json(&state.db, "encryption_enabled", &json!(true));
    Ok(LoginKey {
        key_id,
        key,
        created: true,
    })
}

fn oidc_wrap_secret(state: &AppState) -> ApiResult<String> {
    let existing = crate::db::setting_json(&state.db, "oidc_key_wrap_secret")
        .ok()
        .flatten()
        .and_then(|value| value.as_str().map(str::to_string))
        .filter(|value| !value.trim().is_empty());
    if let Some(secret) = existing {
        return Ok(secret);
    }
    let secret = crate::db::random_token(32);
    set_setting_json(
        &state.db,
        "oidc_key_wrap_secret",
        &Value::String(secret.clone()),
    )
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(secret)
}

/// Ensure an OIDC account has a data key. OIDC has no local password, so the
/// key is wrapped by a per-mesh secret in rqlite and unlocked by the callback.
pub fn ensure_oidc_key(
    state: &AppState,
    username: &str,
) -> ApiResult<([u8; KEY_LEN], String)> {
    let secret = oidc_wrap_secret(state)?;
    if let Some(row) = stored_key(state, username) {
        if let Some(key) = unwrap_stored_raw(&row, &secret) {
            let _ = set_setting_json(&state.db, "encryption_enabled", &json!(true));
            return Ok((key, row_str(&row, "key_id")));
        }
    }
    let (key, material) = new_key(&secret, PASSWORD_KDF)?;
    let key_id = store_key(state, username, &material)?;
    let _ = set_setting_json(&state.db, "encryption_enabled", &json!(true));
    Ok((key, key_id))
}

/// Attach the session's key to a response after login/setup, so the browser
/// stays unlocked without any manual step.
pub fn remember_and_cookie(
    state: &AppState,
    headers: &HeaderMap,
    token: &str,
    username: &str,
    key: &[u8; KEY_LEN],
    response: &mut Response,
) {
    remember_session_key(state, token, username, key);
    attach_key_cookie(response, headers, key);
}

pub async fn status_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&state, &headers)?;
    if state.zero_trust {
        return Ok(Json(json!({
            "has_key": false,
            "unlocked": false,
            "zero_trust": true,
            "message": "Encryption keys live on Atrium clients in zero-trust mode; the server never holds them."
        })));
    }
    let row = stored_key(&state, &_user.username);
    let unlocked = session_key(&state, &headers).is_some();
    Ok(Json(match row {
        Some(row) => json!({
            "has_key": true,
            "unlocked": unlocked,
            "key_id": row_str(&row, "key_id"),
            "kdf": row_str(&row, "kdf"),
            "created_at": row_f64(&row, "created_at"),
        }),
        None => json!({"has_key": false, "unlocked": false}),
    }))
}

/// Hand the unlocked data key to the caller for diagnostics/backup tooling.
/// The UI no longer needs it: keys are delivered to nodes automatically.
pub async fn node_key_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    if state.zero_trust {
        return Err(ApiError::forbidden(
            "Server-side data keys are disabled in zero-trust mode. Keys stay on Atrium clients.",
        ));
    }
    let Some(key) = session_key(&state, &headers) else {
        return Err(ApiError::new(
            423,
            "Sign in again to unlock encryption.",
        ));
    };
    let Some(row) = stored_key(&state, &user.username) else {
        return Err(ApiError::not_found("No encryption key configured."));
    };
    Ok(Json(json!({
        "key_id": row_str(&row, "key_id"),
        "key": b64(&key),
        "warning": "Treat this file like a password. Anyone with it can read your pool data.",
    })))
}

fn verify_local_password(user: &UserRec, password: &str) -> ApiResult<()> {
    if user.provider != "local" {
        return Err(ApiError::forbidden(
            "Password changes are managed by the identity provider.",
        ));
    }
    let salt = hex::decode(&user.salt).map_err(|e| ApiError::internal(e.to_string()))?;
    let expected = crate::auth::hash_password(password, &salt, user.iterations);
    if !crate::auth::constant_time_eq(expected.as_bytes(), user.hash.as_bytes()) {
        return Err(ApiError::unauthorized("Current password is incorrect."));
    }
    Ok(())
}

/// Change the account password (local provider only) and re-wrap the same data
/// key under the new password. Existing backups stay readable because the data
/// key itself does not change; nodes are re-synced automatically.
pub async fn change_password_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let user = require_user(&state, &headers)?;
    let current = body["current_password"].as_str().unwrap_or("");
    let next = body["new_password"].as_str().unwrap_or("");
    if next.chars().count() < 8 {
        return Err(ApiError::new(
            422,
            "New password must be at least 8 characters.",
        ));
    }
    verify_local_password(&user, current)?;

    if state.zero_trust {
        let new_salt = random_bytes(16);
        let new_hash = crate::auth::hash_password(next, &new_salt, crate::db::PBKDF2_ITERATIONS);
        state
            .db
            .execute(
                "UPDATE users SET salt = ?1, hash = ?2, iterations = ?3 WHERE username = ?4",
                &[
                    json!(hex::encode(&new_salt)),
                    json!(new_hash),
                    json!(crate::db::PBKDF2_ITERATIONS),
                    json!(user.username),
                ],
            )
            .map_err(|e| ApiError::internal(e.to_string()))?;
        return Ok(Json(json!({
            "ok": true,
            "message": "Password changed. Your client-held encryption key was not touched or sent to the server."
        }))
        .into_response());
    }

    let (data_key, key_id) = match stored_key(&state, &user.username).as_ref() {
        Some(row) => match unwrap_stored_raw(row, current) {
            Some(key) => (key, row_str(row, "key_id")),
            None => {
                let (key, material) = new_key(next, PASSWORD_KDF)?;
                (key, material["key_id"].as_str().unwrap_or("key").to_string())
            }
        },
        None => {
            let (key, material) = new_key(next, PASSWORD_KDF)?;
            (key, material["key_id"].as_str().unwrap_or("key").to_string())
        }
    };
    let material = material_for_key(&data_key, next, key_id.clone(), PASSWORD_KDF)?;
    let new_salt = random_bytes(16);
    let new_hash = crate::auth::hash_password(next, &new_salt, crate::db::PBKDF2_ITERATIONS);
    let statements = vec![
        (
            "UPDATE users SET salt = ?1, hash = ?2, iterations = ?3 WHERE username = ?4",
            vec![
                json!(hex::encode(&new_salt)),
                json!(new_hash),
                json!(crate::db::PBKDF2_ITERATIONS),
                json!(user.username),
            ],
        ),
        (
            STORE_KEY_SQL,
            key_material_values(&user.username, &material),
        ),
    ];
    state
        .db
        .execute_batch(&statements)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let _ = set_setting_json(&state.db, "encryption_enabled", &json!(true));
    if let Some(token) = session_token_of(&headers) {
        remember_session_key(&state, &token, &user.username, &data_key);
    }
    sync_key_to_owner_nodes(&state, &user.username, &key_id, &data_key);
    Ok(with_key_cookie(
        json!({
            "ok": true,
            "key_id": key_id,
            "message": "Password changed. Your encryption key was re-encrypted and saved to your devices."
        }),
        &headers,
        &data_key,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kdf_allowlist_is_explicit() {
        assert!(ALLOWED_KDF.contains(&PASSWORD_KDF));
        assert!(!ALLOWED_KDF.contains(&"md5"));
    }
}
