//! Optional binary download endpoints for installers/operators.
//!
//! The server does not serve any HTML portal or embedded frontend bundle; the
//! Vue UI is embedded and served only by `atrium client`.

use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

pub async fn root_status(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "service": "atrium-control",
        "ok": true,
        "ui": "Atrium's web UI is served by the client component, not by the server.",
        "control_url": state.control_url,
        "coordinator_url": state.coordinator_url,
    }))
}

fn binary_path(state: &AppState, name: &str) -> Option<PathBuf> {
    let candidates: Vec<PathBuf> = if name == "atrium" {
        vec![
            PathBuf::from("/opt/control/bin/atrium"),
            state.repo_root.join("target/release/atrium"),
            state.repo_root.join("target/debug/atrium"),
        ]
    } else if name == "atrium.exe" {
        vec![
            PathBuf::from("/opt/control/bin/windows/atrium.exe"),
            PathBuf::from("/opt/control/bin/atrium.exe"),
            state
                .repo_root
                .join("target/x86_64-pc-windows-gnu/release/atrium.exe"),
            state
                .repo_root
                .join("target/x86_64-pc-windows-msvc/release/atrium.exe"),
            state.repo_root.join("target/release/atrium.exe"),
        ]
    } else {
        return None;
    };
    candidates.into_iter().find(|p| p.is_file())
}

fn binary_info(path: &PathBuf) -> Option<Value> {
    let meta = std::fs::metadata(path).ok()?;
    let bytes = std::fs::read(path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hex::encode(hasher.finalize());
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    Some(json!({
        "path": path.to_string_lossy(),
        "size": meta.len(),
        "mtime": mtime,
        "sha256": digest,
    }))
}

pub async fn download_handler(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    if name != "atrium" && name != "atrium.exe" {
        return (StatusCode::NOT_FOUND, Json(json!({"detail": "Not found"}))).into_response();
    }
    let Some(candidate) = binary_path(&state, &name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("{name} binary is not available")})),
        )
            .into_response();
    };
    let Some(info) = binary_info(&candidate) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(bytes) = std::fs::read(&candidate) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")
        .header(header::PRAGMA, "no-cache")
        .header("x-content-type-options", "nosniff")
        .header("x-binary-sha256", info["sha256"].as_str().unwrap_or(""))
        .header("x-binary-mtime", info["mtime"].to_string())
        .header("x-binary-size", info["size"].to_string())
        .body(Body::from(bytes))
        .unwrap();
    response
        .headers_mut()
        .entry(header::CONTENT_TYPE)
        .or_insert(header::HeaderValue::from_static("application/octet-stream"));
    response
}

pub async fn download_versions_handler(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut downloads = serde_json::Map::new();
    for name in ["atrium", "atrium.exe"] {
        let info = binary_path(&state, name).and_then(|p| binary_info(&p));
        downloads.insert(name.to_string(), info.unwrap_or(Value::Null));
    }
    Json(json!({"downloads": downloads}))
}

pub async fn api_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"detail": "Not found. The Atrium web UI is served by the client component."})),
    )
        .into_response()
}
