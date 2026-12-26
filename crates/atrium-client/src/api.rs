use crate::config::cache_dir;
use crate::sync::{ClientCore, VolumeSyncStatus};
use atrium_core::crypto::b64;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct ClientApiState {
    pub core: Arc<ClientCore>,
    pub statuses: Arc<Mutex<HashMap<String, VolumeSyncStatus>>>,
    pub fingerprints: Arc<Mutex<HashMap<String, String>>>,
    pub sync_lock: Arc<tokio::sync::Mutex<()>>,
    pub last_prune_ms: Arc<Mutex<u64>>,
    pub http: reqwest::Client,
    /// Local config path for the onboarding wizard (absent for Android/embedded use).
    pub config_path: Option<PathBuf>,
}

impl ClientApiState {
    pub fn new(core: ClientCore) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            core: Arc::new(core),
            statuses: Arc::new(Mutex::new(HashMap::new())),
            fingerprints: Arc::new(Mutex::new(HashMap::new())),
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_prune_ms: Arc::new(Mutex::new(0)),
            http,
            config_path: None,
        }
    }

    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    detail: String,
}

impl ApiError {
    fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }
    fn internal(err: anyhow::Error) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, format!("{err:#}"))
    }
    fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, detail)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"detail": self.detail}))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug, Default, Deserialize)]
pub struct PathQuery {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub recursive: Option<String>,
}

async fn blocking<T, F>(f: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(ApiError::internal(err)),
        Err(err) => Err(ApiError::internal(anyhow::anyhow!("task failed: {err}"))),
    }
}

fn check_owner(state: &ClientApiState, owner: &str) -> ApiResult<()> {
    let wanted = owner.trim();
    let ours = state.core.config.owner.trim();
    if wanted == ours || wanted == atrium_core::repo_id(ours) {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "This client only holds the key for its configured owner.",
        ))
    }
}

fn entry_json(entry: &atrium_backend::Entry, device_id: &str) -> Value {
    let mut value = serde_json::to_value(entry).unwrap_or_else(|_| json!({}));
    if let Some(obj) = value.as_object_mut() {
        obj.insert("downloadable".into(), json!(entry.kind == "file"));
        obj.insert("nodes".into(), json!({device_id: "synced"}));
    }
    value
}

fn node_views(device_id: &str) -> Value {
    json!([{
        "id": device_id,
        "name": device_id,
        "hostname": device_id,
        "online": true,
        "last_seen": atrium_core::now_ms() as f64 / 1000.0,
        "manifest_updated_at": atrium_core::now_ms() as f64 / 1000.0,
    }])
}

fn download_response(bytes: Vec<u8>, filename: &str) -> Response {
    let len = bytes.len();
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    let safe: String = filename
        .chars()
        .map(|c| if c == '"' || c == '\r' || c == '\n' { '_' } else { c })
        .collect();
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    response
}

fn filename_of(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

async fn health(State(state): State<Arc<ClientApiState>>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "atrium-client",
        "owner": state.core.config.owner,
        "device_id": state.core.config.device_id,
        "key_id": state.core.key_id,
        "zero_trust": true,
    }))
}

async fn client_status(State(state): State<Arc<ClientApiState>>) -> Json<Value> {
    let volumes: Vec<VolumeSyncStatus> = state
        .statuses
        .lock()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    let cached_tree = state.core.read_tree_cache().ok().flatten();
    Json(json!({
        "role": "client",
        "owner": state.core.config.owner,
        "device_id": state.core.config.device_id,
        "server_url": state.core.config.server_url,
        "coordinator_url": state.core.config.coordinator(),
        "key_id": state.core.key_id,
        "zero_trust": true,
        "volumes": volumes,
        "cache": {
            "path": cache_dir().join("tree-cache.enc"),
            "has_tree": cached_tree.is_some(),
            "updated_at_ms": cached_tree.as_ref().map(|c| c.updated_at_ms),
            "entries": cached_tree.as_ref().map(|c| c.entries.len()),
        }
    }))
}

fn repo_not_ready(err: &anyhow::Error) -> bool {
    let text = err.to_string().to_lowercase();
    text.contains("no repository config file")
        || text.contains("no snapshots")
        || text.contains("404")
}

async fn client_tree(
    State(state): State<Arc<ClientApiState>>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Json<Value>> {
    let core = state.core.clone();
    let path = query.path.clone();
    let entries = match blocking(move || core.tree(&path)).await {
        Ok(entries) => entries,
        Err(err) if err.detail.to_lowercase().contains("no repository config") || err.detail.to_lowercase().contains("no snapshots") => Vec::new(),
        Err(err) => return Err(err),
    };
    if query.path.trim_matches('/').is_empty() {
        let _ = state.core.write_tree_cache(&entries);
    }
    let device = state.core.config.device_id.clone();
    let items: Vec<Value> = entries.iter().map(|e| entry_json(e, &device)).collect();
    Ok(Json(json!({
        "owner": state.core.config.owner,
        "path": query.path,
        "nodes": node_views(&device),
        "entries": items,
    })))
}

async fn client_tree_all(State(state): State<Arc<ClientApiState>>) -> ApiResult<Json<Value>> {
    let core = state.core.clone();
    let entries = match blocking(move || -> anyhow::Result<Vec<atrium_backend::Entry>> {
        let repo = match core.open_repo() {
            Ok(repo) => repo,
            Err(err) if repo_not_ready(&err) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut merged: std::collections::BTreeMap<String, atrium_backend::Entry> =
            std::collections::BTreeMap::new();
        let snapshots = match repo.snapshots() {
            Ok(s) => s,
            Err(_) => return Ok(Vec::new()),
        };
        for snap in snapshots {
            if let Ok(list) = repo.ls_snapshot_recursive(&snap.id) {
                for entry in list {
                    merged.entry(entry.path.clone()).or_insert(entry);
                }
            }
        }
        Ok(merged.into_values().collect())
    })
    .await
    {
        Ok(entries) => entries,
        Err(err) => return Err(err),
    };
    let device = state.core.config.device_id.clone();
    let items: Vec<Value> = entries.iter().map(|e| entry_json(e, &device)).collect();
    Ok(Json(json!({
        "owner": state.core.config.owner,
        "path": "",
        "nodes": node_views(&device),
        "entries": items,
    })))
}

async fn client_file(
    State(state): State<Arc<ClientApiState>>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Response> {
    let core = state.core.clone();
    let path = query.path.clone();
    if path.trim_matches('/').is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Choose a file to download.",
        ));
    }
    let bytes = blocking(move || core.read_file(&path))
        .await
        .map_err(|err| ApiError::not_found(err.detail))?;
    Ok(download_response(bytes, &filename_of(&query.path)))
}

async fn client_upload(
    State(state): State<Arc<ClientApiState>>,
    Query(query): Query<PathQuery>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    let _sync_guard = state.sync_lock.lock().await;
    let core = state.core.clone();
    let path = query.path.clone();
    let bytes = body.to_vec();
    let outcome = blocking(move || core.upload_file(&path, &bytes)).await?;
    let _ = state.core.read_tree_cache();
    Ok(Json(json!({
        "ok": true,
        "owner": state.core.config.owner,
        "path": query.path,
        "snapshot": outcome.snapshot,
        "replaced": outcome.replaced,
    })))
}

async fn client_snapshots(State(state): State<Arc<ClientApiState>>) -> ApiResult<Json<Value>> {
    let core = state.core.clone();
    let snapshots = blocking(move || core.snapshots()).await?;
    Ok(Json(json!({
        "owner": state.core.config.owner,
        "snapshots": snapshots,
    })))
}

async fn client_snapshot_ls(
    State(state): State<Arc<ClientApiState>>,
    Path(snapshot): Path<String>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Json<Value>> {
    let core = state.core.clone();
    let path = query.path.clone();
    let entries = blocking(move || core.snapshot_ls(&snapshot, &path)).await?;
    let device = state.core.config.device_id.clone();
    let items: Vec<Value> = entries.iter().map(|e| entry_json(e, &device)).collect();
    Ok(Json(json!({"entries": items})))
}

async fn client_snapshot_file(
    State(state): State<Arc<ClientApiState>>,
    Path(snapshot): Path<String>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Response> {
    let core = state.core.clone();
    let path = query.path.clone();
    let bytes = blocking(move || core.snapshot_file(&snapshot, &path)).await?;
    Ok(download_response(bytes, &filename_of(&query.path)))
}

async fn client_backup(State(state): State<Arc<ClientApiState>>) -> Json<Value> {
    let volumes = crate::sync_all(&state).await;
    Json(json!({"ok": true, "volumes": volumes}))
}

fn valid_owner_name(raw: &str) -> bool {
    let value = raw.trim();
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn normalize_server_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Server URL is required.".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|err| format!("Invalid server URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Server URL must start with http:// or https://.".to_string());
    }
    if parsed
        .host_str()
        .map(|host| host.trim().is_empty())
        .unwrap_or(true)
    {
        return Err("Server URL must include a host.".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Server URL must not include a query or fragment.".to_string());
    }
    Ok(trimmed.to_string())
}

/// Local onboarding/configuration: bind this client instance to an owner
/// and/or a server URL, persist the config, and exit so the service supervisor
/// restarts it with the new settings.
async fn client_configure(
    State(state): State<Arc<ClientApiState>>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let has_owner = body.get("owner").is_some();
    let has_server = body.get("server_url").is_some();
    if !has_owner && !has_server {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Provide owner and/or server_url to configure.",
        ));
    }
    let Some(path) = state.config_path.clone() else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Local client onboarding is not available on this connection.",
        ));
    };
    let mut cfg = state.core.config.clone();
    let mut changed = false;
    if let Some(raw) = body.get("server_url") {
        let raw = raw
            .as_str()
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "server_url must be a string."))?;
        let server_url = normalize_server_url(raw)
            .map_err(|err| ApiError::new(StatusCode::BAD_REQUEST, err))?;
        if cfg.server_url != server_url {
            cfg.server_url = server_url;
            // A new server should not keep a coordinator URL from the old mesh.
            cfg.coordinator_url.clear();
            changed = true;
        }
    }
    if let Some(raw) = body.get("owner") {
        let owner = raw.as_str().unwrap_or("").trim().to_string();
        if !valid_owner_name(&owner) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Username must be 1-64 characters: letters, numbers, '.', '_' or '-'.",
            ));
        }
        if cfg.owner.trim() != owner {
            cfg.owner = owner;
            changed = true;
        }
    }
    if !changed {
        return Ok(Json(json!({
            "ok": true,
            "owner": cfg.owner,
            "server_url": cfg.server_url,
            "restarting": false,
        })));
    }
    cfg.save(&path)
        .map_err(|err| {
            ApiError::internal(anyhow::anyhow!("save client config: {err:#}"))
        })?;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        std::process::exit(0);
    });
    Ok(Json(json!({
        "ok": true,
        "owner": cfg.owner,
        "server_url": cfg.server_url,
        "restarting": true,
    })))
}

async fn client_components(State(state): State<Arc<ClientApiState>>) -> Json<Value> {
    let path = std::env::var("ATRIUM_COMPONENTS_FILE")
        .ok()
        .filter(|p| !p.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            crate::config::home_dir()
                .join(".config")
                .join("atrium")
                .join("components.json")
        });
    let registry = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}));
    Json(json!({
        "scope": "local",
        "version": atrium_server::version::VERSION,
        "commit": atrium_server::version::GIT_COMMIT,
        "channel": atrium_server::version::runtime_channel(),
        "owner": state.core.config.owner,
        "device_id": state.core.config.device_id,
        "registry_path": path,
        "components": registry,
    }))
}

async fn client_keys(State(state): State<Arc<ClientApiState>>) -> Json<Value> {
    Json(json!({
        "has_key": true,
        "unlocked": true,
        "key_id": state.core.key_id,
        "zero_trust_client": true,
    }))
}

async fn client_node_key(State(state): State<Arc<ClientApiState>>) -> Json<Value> {
    Json(json!({
        "key_id": state.core.key_id,
        "key": b64(&state.core.key),
        "warning": "Treat this file like a password. It never leaves this client.",
    }))
}

fn compat_owner_ok(state: &ClientApiState, owner: &str) -> ApiResult<()> {
    check_owner(state, owner)
}

async fn compat_repos(State(state): State<Arc<ClientApiState>>) -> Json<Value> {
    Json(json!({
        "repos": [{
            "id": atrium_core::repo_id(&state.core.config.owner),
            "owner": state.core.config.owner,
            "objects": 0,
            "bytes": 0,
        }]
    }))
}

async fn compat_tree(
    State(state): State<Arc<ClientApiState>>,
    Path(owner): Path<String>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Json<Value>> {
    compat_owner_ok(&state, &owner)?;
    if matches!(query.recursive.as_deref(), Some("1" | "true" | "yes")) {
        return client_tree_all(State(state)).await;
    }
    let core = state.core.clone();
    let path = query.path.clone();
    let entries = match blocking(move || core.tree(&path)).await {
        Ok(entries) => entries,
        Err(err) if err.status == StatusCode::BAD_GATEWAY => Vec::new(),
        Err(err) => return Err(err),
    };
    if query.path.trim_matches('/').is_empty() {
        let _ = state.core.write_tree_cache(&entries);
    }
    let device = state.core.config.device_id.clone();
    let items: Vec<Value> = entries.iter().map(|e| entry_json(e, &device)).collect();
    Ok(Json(json!({
        "owner": owner,
        "path": query.path,
        "nodes": node_views(&device),
        "entries": items,
    })))
}

async fn compat_tree_all(
    State(state): State<Arc<ClientApiState>>,
    Path(owner): Path<String>,
) -> ApiResult<Json<Value>> {
    compat_owner_ok(&state, &owner)?;
    client_tree_all(State(state)).await
}

async fn compat_tree_file(
    State(state): State<Arc<ClientApiState>>,
    Path(owner): Path<String>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Response> {
    compat_owner_ok(&state, &owner)?;
    client_file(State(state), Query(query)).await
}

async fn compat_tree_upload(
    State(state): State<Arc<ClientApiState>>,
    Path(owner): Path<String>,
    Query(query): Query<PathQuery>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    compat_owner_ok(&state, &owner)?;
    client_upload(State(state), Query(query), body).await
}

async fn compat_snapshots(
    State(state): State<Arc<ClientApiState>>,
    Path(owner): Path<String>,
) -> ApiResult<Json<Value>> {
    compat_owner_ok(&state, &owner)?;
    client_snapshots(State(state)).await
}

async fn compat_snapshot_ls(
    State(state): State<Arc<ClientApiState>>,
    Path((owner, snapshot)): Path<(String, String)>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Json<Value>> {
    compat_owner_ok(&state, &owner)?;
    let core = state.core.clone();
    let path = query.path.clone();
    let entries = blocking(move || core.snapshot_ls(&snapshot, &path)).await?;
    let device = state.core.config.device_id.clone();
    let items: Vec<Value> = entries.iter().map(|e| entry_json(e, &device)).collect();
    Ok(Json(json!({"entries": items})))
}

async fn compat_snapshot_file(
    State(state): State<Arc<ClientApiState>>,
    Path((owner, snapshot)): Path<(String, String)>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Response> {
    compat_owner_ok(&state, &owner)?;
    let core = state.core.clone();
    let path = query.path.clone();
    let bytes = blocking(move || core.snapshot_file(&snapshot, &path)).await?;
    Ok(download_response(bytes, &filename_of(&query.path)))
}

async fn proxy(State(state): State<Arc<ClientApiState>>, req: axum::extract::Request) -> Response {
    let server = state.core.config.server();
    if server.is_empty() {
        return ApiError::internal(anyhow::anyhow!("server_url is not configured")).into_response();
    }
    let path_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let url = format!("{server}{path_query}");
    let method = match reqwest::Method::from_bytes(req.method().as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return ApiError::internal(anyhow::anyhow!("invalid method")).into_response(),
    };
    let headers = req.headers().clone();
    let body = match axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("request body too large: {err}"),
            )
            .into_response()
        }
    };
    let mut builder = state.http.request(method, url);
    for (name, value) in headers.iter() {
        if name == header::HOST || name == header::CONTENT_LENGTH || name == header::CONNECTION {
            continue;
        }
        if let Ok(v) = reqwest::header::HeaderValue::from_bytes(value.as_bytes()) {
            builder = builder.header(name.as_str(), v);
        }
    }
    if !body.is_empty() {
        builder = builder.body(body.to_vec());
    }
    match builder.send().await {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let resp_headers = resp.headers().clone();
            let bytes = resp.bytes().await.unwrap_or_default();
            let mut out = Response::new(Body::from(bytes));
            *out.status_mut() = status;
            let out_headers = out.headers_mut();
            for (name, value) in resp_headers.iter() {
                if *name == header::TRANSFER_ENCODING
                    || *name == header::CONTENT_LENGTH
                    || *name == header::CONNECTION
                {
                    continue;
                }
                if let Ok(v) = HeaderValue::from_bytes(value.as_bytes()) {
                    out_headers.append(name.clone(), v);
                }
            }
            out
        }
        Err(err) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("Atrium server {server} unreachable: {err}"),
        )
        .into_response(),
    }
}

/// Only loopback Host headers are accepted. This keeps the decrypted local API
/// from being reached through DNS rebinding while still allowing the Tauri /
/// local browser UI on http://127.0.0.1:<port>.
async fn local_host_guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let host_only = if host.starts_with('[') {
        host.split(']').next().map(|h| format!("{h}]")).unwrap_or_default()
    } else {
        host.split(':').next().unwrap_or("").to_string()
    };
    if matches!(host_only.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        next.run(req).await
    } else {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "The Atrium client only accepts loopback (localhost) requests.",
        )
        .into_response()
    }
}

async fn fallback(State(state): State<Arc<ClientApiState>>, req: axum::extract::Request) -> Response {
    let path = req.uri().path().to_string();
    if path.starts_with("/api/") {
        return proxy(State(state), req).await;
    }
    serve_static(&path)
}

fn serve_static(path: &str) -> Response {
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() || rel == "index.html" {
        "index.html"
    } else {
        rel
    };
    let override_dir = FsPath::new("");
    if let Some(bytes) = atrium_server::assets::read_static(override_dir, rel) {
        return (
            [(header::CONTENT_TYPE, atrium_server::assets::mime_for(rel))],
            Body::from(bytes),
        )
            .into_response();
    }
    if let Some(bytes) = atrium_server::assets::read_static(override_dir, "index.html") {
        return (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
            ],
            Body::from(bytes),
        )
            .into_response();
    }
    ApiError::not_found("frontend assets are not embedded").into_response()
}

pub fn router(state: Arc<ClientApiState>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/client/health", get(health))
        .route("/api/client/status", get(client_status))
        .route("/api/client/tree", get(client_tree))
        .route("/api/client/tree/all", get(client_tree_all))
        .route("/api/client/file", get(client_file))
        .route("/api/client/upload", post(client_upload))
        .route("/api/client/snapshots", get(client_snapshots))
        .route(
            "/api/client/snapshots/:snapshot/ls",
            get(client_snapshot_ls),
        )
        .route(
            "/api/client/snapshots/:snapshot/file",
            get(client_snapshot_file),
        )
        .route("/api/client/backup", post(client_backup))
        .route("/api/client/components", get(client_components))
        .route("/api/client/configure", post(client_configure))
        .route("/api/keys", get(client_keys))
        .route("/api/keys/node-key", get(client_node_key))
        .route("/api/repos", get(compat_repos))
        .route("/api/repos/:owner/tree", get(compat_tree))
        .route("/api/repos/:owner/tree/all", get(compat_tree_all))
        .route("/api/repos/:owner/tree/file", get(compat_tree_file))
        .route("/api/repos/:owner/tree/upload", post(compat_tree_upload))
        .route("/api/repos/:owner/snapshots", get(compat_snapshots))
        .route(
            "/api/repos/:owner/snapshots/:snapshot/ls",
            get(compat_snapshot_ls),
        )
        .route(
            "/api/repos/:owner/snapshots/:snapshot/file",
            get(compat_snapshot_file),
        )
        .fallback(fallback)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(axum::middleware::from_fn(local_host_guard))
        .with_state(state)
}

/// Run one sync pass over all configured volumes. Used by the background loop
/// and `POST /api/client/backup`.
pub async fn sync_all(state: &Arc<ClientApiState>) -> Vec<VolumeSyncStatus> {
    if state.core.config.owner.trim().is_empty() {
        return Vec::new();
    }
    let _guard = state.sync_lock.lock().await;
    let core = state.core.clone();
    let previous = state
        .fingerprints
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let volumes = core.config.volumes.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut updates: Vec<(Option<(String, String)>, VolumeSyncStatus)> = Vec::new();
        for volume in volumes {
            let prev = previous.get(&volume.path).map(|s| s.as_str());
            let update = match core.sync_volume_if_changed(&volume, prev) {
                Ok((fingerprint, snapshot, file_count, restored_count)) => {
                    let mut status = VolumeSyncStatus {
                        name: volume.name.clone(),
                        path: volume.path.clone(),
                        state: "ok".into(),
                        last_sync_ms: atrium_core::now_ms(),
                        last_error: None,
                        file_count,
                        snapshot_id: snapshot.as_ref().map(|s| s.id.clone()),
                        restored_count,
                    };
                    if snapshot.is_none() && restored_count == 0 {
                        status.state = "idle".into();
                    }
                    (Some((volume.path.clone(), fingerprint)), status)
                }
                Err(err) => (
                    None,
                    VolumeSyncStatus {
                        name: volume.name.clone(),
                        path: volume.path.clone(),
                        state: "error".into(),
                        last_sync_ms: atrium_core::now_ms(),
                        last_error: Some(format!("{err:#}")),
                        file_count: 0,
                        snapshot_id: None,
                        restored_count: 0,
                    },
                ),
            };
            updates.push(update);
        }
        updates
    })
    .await
    .unwrap_or_default();
    if let Ok(mut fps) = state.fingerprints.lock() {
        for (fingerprint, _) in &result {
            if let Some((path, fp)) = fingerprint {
                fps.insert(path.clone(), fp.clone());
            }
        }
    }
    if let Ok(mut map) = state.statuses.lock() {
        for (_, status) in &result {
            map.insert(status.path.clone(), status.clone());
        }
    }
    let did_backup = result.iter().any(|(_, status)| status.snapshot_id.is_some());
    if did_backup {
        let now = atrium_core::now_ms();
        let prune_due = if let Ok(mut last) = state.last_prune_ms.lock() {
            if *last == 0 || now.saturating_sub(*last) >= 24 * 60 * 60 * 1000 {
                *last = now;
                true
            } else {
                false
            }
        } else {
            false
        };
        if prune_due {
            let core = state.core.clone();
            let outcome = tokio::task::spawn_blocking(move || core.run_retention()).await;
            match outcome {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => eprintln!("warning: client retention/prune failed: {err:#}"),
                Err(err) => eprintln!("warning: client retention task failed: {err}"),
            }
        }
    }
    result.into_iter().map(|(_, status)| status).collect()
}


#[cfg(test)]
mod tests {
    use super::normalize_server_url;

    #[test]
    fn server_url_validation_normalizes_and_rejects_bad_values() {
        assert_eq!(
            normalize_server_url("http://andersn.net/").unwrap(),
            "http://andersn.net"
        );
        assert_eq!(
            normalize_server_url(" https://mesh.example.com:7361/ ").unwrap(),
            "https://mesh.example.com:7361"
        );
        assert!(normalize_server_url("").is_err());
        assert!(normalize_server_url("andersn.net").is_err());
        assert!(normalize_server_url("ftp://andersn.net").is_err());
        assert!(normalize_server_url("http://andersn.net/?x=1").is_err());
    }
}
