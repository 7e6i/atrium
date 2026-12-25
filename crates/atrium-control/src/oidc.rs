use crate::auth::{
    auth_mode, create_session, get_user, hash_password, oidc_config, oidc_enabled, redirect_uri,
    session_cookie, validate_username, UserRec,
};
use crate::db::{now_secs, random_bytes, random_token, row_f64, row_str, PBKDF2_ITERATIONS};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{decode, decode_header, DecodingKey, Validation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct CachedDiscovery {
    fetched: Instant,
    value: Value,
}

static DISCOVERY: std::sync::Mutex<Option<(String, CachedDiscovery)>> = std::sync::Mutex::new(None);

async fn discovery(state: &AppState, issuer: &str) -> ApiResult<Value> {
    {
        let guard = DISCOVERY.lock().unwrap();
        if let Some((cached_issuer, cached)) = guard.as_ref() {
            if cached_issuer == issuer && cached.fetched.elapsed() < Duration::from_secs(300) {
                return Ok(cached.value.clone());
            }
        }
    }
    let url = format!("{issuer}/.well-known/openid-configuration");
    let resp = state
        .client
        .get(&url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| ApiError::new(502, format!("OIDC discovery failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(ApiError::new(
            502,
            format!("OIDC discovery returned {}", resp.status()),
        ));
    }
    let value: Value = resp
        .json()
        .await
        .map_err(|e| ApiError::new(502, format!("OIDC discovery document is invalid: {e}")))?;
    if value["authorization_endpoint"]
        .as_str()
        .unwrap_or("")
        .is_empty()
    {
        return Err(ApiError::new(502, "OIDC discovery document is invalid."));
    }
    {
        let mut guard = DISCOVERY.lock().unwrap();
        *guard = Some((
            issuer.to_string(),
            CachedDiscovery {
                fetched: Instant::now(),
                value: value.clone(),
            },
        ));
    }
    Ok(value)
}

pub async fn oidc_login_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    if !oidc_enabled() {
        return Err(ApiError::not_found("OIDC sign-in is not enabled."));
    }
    let cfg = oidc_config();
    let issuer = cfg["issuer"].as_str().unwrap_or("");
    let metadata = discovery(&state, issuer).await?;
    let auth_endpoint = metadata["authorization_endpoint"]
        .as_str()
        .ok_or_else(|| ApiError::new(502, "OIDC discovery missing authorization_endpoint"))?;
    let oidc_state = random_token(24);
    let nonce = random_token(24);
    let verifier = random_token(48);
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hasher.finalize());
    let next = query.get("next").cloned().unwrap_or_else(|| "/".into());
    let redirect_to = if next.starts_with('/') && !next.starts_with("//") {
        next
    } else {
        "/".into()
    };
    let _ = state.db.execute_batch(&[
        (
            "DELETE FROM auth_states WHERE expires < ?1",
            vec![json!(now_secs())],
        ),
        (
            "INSERT INTO auth_states(state, nonce, verifier, redirect_to, expires) VALUES(?1,?2,?3,?4,?5)",
            vec![
                json!(oidc_state),
                json!(nonce),
                json!(verifier),
                json!(redirect_to),
                json!(now_secs() + 600.0),
            ],
        ),
    ]);
    let redirect_uri = redirect_uri(&headers);
    let mut pairs = vec![
        ("response_type", "code"),
        ("client_id", cfg["client_id"].as_str().unwrap_or("")),
        ("redirect_uri", redirect_uri.as_str()),
        (
            "scope",
            cfg["scopes"].as_str().unwrap_or("openid profile email"),
        ),
        ("state", oidc_state.as_str()),
        ("nonce", nonce.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    let encoded = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.drain(..))
        .finish();
    let location = format!("{auth_endpoint}?{encoded}");
    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub async fn oidc_callback_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    if let Some(error) = query.get("error") {
        return Err(ApiError::bad_request(format!(
            "Identity provider returned an error: {error}"
        )));
    }
    if !oidc_enabled() {
        return Err(ApiError::not_found("OIDC sign-in is not enabled."));
    }
    let oidc_state = query.get("state").cloned().unwrap_or_default();
    let code = query.get("code").cloned().unwrap_or_default();
    if oidc_state.is_empty() || code.is_empty() {
        return Err(ApiError::bad_request("Missing OIDC state or code."));
    }
    let row = state
        .db
        .query_one(
            "SELECT nonce, verifier, redirect_to, expires FROM auth_states WHERE state = ?1",
            &[json!(oidc_state)],
        )
        .ok()
        .flatten();
    let _ = state.db.execute(
        "DELETE FROM auth_states WHERE state = ?1",
        &[json!(oidc_state)],
    );
    let Some(row) = row else {
        return Err(ApiError::bad_request(
            "OIDC sign-in state is invalid or expired.",
        ));
    };
    let nonce = row_str(&row, "nonce");
    let verifier = row_str(&row, "verifier");
    let redirect_to = row_str(&row, "redirect_to");
    let expires = row_f64(&row, "expires");
    if expires < now_secs() {
        return Err(ApiError::bad_request(
            "OIDC sign-in state is invalid or expired.",
        ));
    }
    let cfg = oidc_config();
    let issuer = cfg["issuer"].as_str().unwrap_or("");
    let metadata = discovery(&state, issuer).await?;
    let token_endpoint = metadata["token_endpoint"]
        .as_str()
        .ok_or_else(|| ApiError::new(502, "OIDC discovery missing token_endpoint"))?;
    let redirect = redirect_uri(&headers);
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("client_id", cfg["client_id"].as_str().unwrap_or("")),
        ("code_verifier", verifier.as_str()),
    ];
    if let Some(secret) = cfg["client_secret"].as_str() {
        if !secret.is_empty() {
            form.push(("client_secret", secret));
        }
    }
    let resp = state
        .client
        .post(token_endpoint)
        .form(&form)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| ApiError::new(502, format!("OIDC token exchange failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(ApiError::new(
            502,
            format!("OIDC token exchange returned {}", resp.status()),
        ));
    }
    let token_body: Value = resp
        .json()
        .await
        .map_err(|e| ApiError::new(502, format!("OIDC token response invalid: {e}")))?;
    let id_token = token_body["id_token"]
        .as_str()
        .ok_or_else(|| ApiError::new(502, "Identity provider did not return an id_token."))?;
    let claims = verify_id_token(&state, id_token, &metadata, &cfg, &nonce).await?;
    let subject = claims["sub"].as_str().unwrap_or("").trim().to_string();
    let raw_username = claims["preferred_username"]
        .as_str()
        .or_else(|| claims["email"].as_str())
        .or_else(|| claims["sub"].as_str())
        .unwrap_or("user");
    let username = unique_oidc_username(&state, raw_username, &subject);
    let display_name = claims["name"]
        .as_str()
        .or_else(|| claims["email"].as_str())
        .unwrap_or(&username)
        .to_string();
    let existing = state
        .db
        .query_one(
            "SELECT username FROM users WHERE provider = 'oidc' AND subject = ?1",
            &[json!(subject)],
        )
        .ok()
        .flatten()
        .map(|row| row_str(&row, "username"));
    let final_username = if let Some(existing) = existing {
        let _ = state.db.execute(
            "UPDATE users SET display_name = ?1, subject = ?2 WHERE username = ?3",
            &[json!(display_name), json!(subject), json!(existing)],
        );
        existing
    } else {
        let is_first = crate::auth::user_count_checked(&state) == Some(0);
        let salt = random_bytes(16);
        let hash = hash_password(&random_token(32), &salt, PBKDF2_ITERATIONS);
        state
            .db
            .execute(
                "INSERT INTO users(username, salt, hash, iterations, role, provider, subject, display_name) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                &[
                    json!(username),
                    json!(hex::encode(salt)),
                    json!(hash),
                    json!(PBKDF2_ITERATIONS),
                    json!(if is_first { "admin" } else { "member" }),
                    json!("oidc"),
                    json!(subject),
                    json!(display_name),
                ],
            )
            .map_err(|e| ApiError::internal(e.to_string()))?;
        username
    };
    let token = create_session(&state, &final_username);
    let location = if redirect_to.starts_with('/') {
        redirect_to
    } else {
        "/".into()
    };
    let mut response = Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .header(header::SET_COOKIE, session_cookie(&token))
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if !state.zero_trust {
        let (data_key, key_id) = crate::keys::ensure_oidc_key(&state, &final_username)?;
        crate::keys::remember_and_cookie(
            &state,
            &headers,
            &token,
            &final_username,
            &data_key,
            &mut response,
        );
        crate::keys::sync_key_to_owner_nodes(&state, &final_username, &key_id, &data_key);
    }
    Ok(response)
}

async fn verify_id_token(
    state: &AppState,
    id_token: &str,
    metadata: &Value,
    cfg: &Value,
    nonce: &str,
) -> ApiResult<Value> {
    let jwks_uri = metadata["jwks_uri"]
        .as_str()
        .ok_or_else(|| ApiError::new(502, "OIDC discovery document is missing jwks_uri."))?;
    let jwks: JwkSet = state
        .client
        .get(jwks_uri)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| ApiError::new(502, format!("fetch JWKS failed: {e}")))?
        .json()
        .await
        .map_err(|e| ApiError::new(502, format!("invalid JWKS: {e}")))?;
    let header = decode_header(id_token)
        .map_err(|e| ApiError::unauthorized(format!("OIDC id_token header invalid: {e}")))?;
    let jwk = header
        .kid
        .as_deref()
        .and_then(|kid| jwks.find(kid))
        .or_else(|| jwks.keys.first())
        .ok_or_else(|| ApiError::unauthorized("OIDC JWKS has no matching signing key."))?;
    let key = DecodingKey::from_jwk(jwk)
        .map_err(|e| ApiError::unauthorized(format!("OIDC signing key invalid: {e}")))?;
    let mut validation = Validation::new(header.alg);
    validation.set_audience(&[cfg["client_id"].as_str().unwrap_or("")]);
    validation.set_issuer(&[cfg["issuer"].as_str().unwrap_or("")]);
    validation.required_spec_claims = ["exp", "iss", "sub", "aud"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let data = decode::<Value>(id_token, &key, &validation)
        .map_err(|e| ApiError::unauthorized(format!("OIDC id_token verification failed: {e}")))?;
    let claims = data.claims;
    if !nonce.is_empty() && claims["nonce"].as_str() != Some(nonce) {
        return Err(ApiError::unauthorized("OIDC nonce mismatch."));
    }
    Ok(claims)
}

fn unique_oidc_username(state: &AppState, raw: &str, subject: &str) -> String {
    let base_raw = raw.split('@').next().unwrap_or(raw);
    let mut base: String = base_raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    base = base.trim_matches(['.', '-']).chars().take(48).collect();
    if base.is_empty() {
        base = "user".into();
    }
    let mut candidate = base.clone();
    let mut suffix = 1;
    while let Some(existing) = get_user(state, &candidate) {
        if existing.provider == "oidc" && existing.subject == subject {
            return candidate;
        }
        suffix += 1;
        candidate = format!("{base}-{suffix}");
    }
    candidate
}

#[allow(dead_code)]
fn _unused(_: &UserRec, _: &str) {
    let _ = (auth_mode(), validate_username, json!({}));
}
