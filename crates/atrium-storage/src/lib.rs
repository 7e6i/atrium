//! Storage node: name-keyed repository files for restic-compatible snapshots.
//!
//! Every volume holds whole repositories, one directory per repo id:
//!
//! ```text
//! <volume>/repos/<repo>/config
//! <volume>/repos/<repo>/keys/<id>
//! <volume>/repos/<repo>/data/<2 hex>/<id>
//! <volume>/repos/<repo>/index/<id>
//! <volume>/repos/<repo>/snapshots/<id>
//! <volume>/repos/<repo>/locks/<id>
//! ```
//!
//! The REST protocol (see [`restic`]) is the only way in. There is no separate
//! blob store: the snapshot engine is the storage engine.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clap::Parser;
use serde_json::json;

mod restic;

#[derive(Parser, Debug)]
#[command(about = "Storage node")]
struct Args {
    /// Unique node id, e.g. node-a.
    #[arg(long)]
    id: String,
    /// Address to bind, e.g. 127.0.0.1:7363.
    #[arg(long, default_value = "127.0.0.1:7363")]
    bind: SocketAddr,
    /// Default single storage volume directory.
    #[arg(long, default_value = "./data/node")]
    data: PathBuf,
    /// Default single storage volume hard quota (bytes).
    #[arg(long)]
    quota_bytes: Option<u64>,
    /// Storage volume as PATH=BYTES (hard quota). Repeat for multiple volumes.
    /// When provided, --data/--quota-bytes are ignored.
    #[arg(long = "volume")]
    volumes: Vec<String>,
}

/// Everything a node needs to serve requests. Built from CLI flags or directly
/// by tests.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub id: String,
    /// `(path, quota_bytes)` per storage volume.
    pub volumes: Vec<(PathBuf, Option<u64>)>,
}

#[derive(Clone)]
pub(crate) struct Volume {
    pub(crate) path: PathBuf,
    pub(crate) quota: Option<u64>,
    pub(crate) used: u64,
}

impl Volume {
    /// Directory holding one repository on this volume.
    pub(crate) fn repo_dir(&self, repo: &str) -> PathBuf {
        self.path.join("repos").join(repo)
    }

    fn has_space(&self, extra: u64) -> bool {
        match self.quota {
            Some(q) => self.used.saturating_add(extra) <= q,
            None => true,
        }
    }
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) id: String,
    pub(crate) volumes: Arc<Mutex<Vec<Volume>>>,
}

pub(crate) enum NodeError {
    BadRequest(String),
    NotFound,
    Forbidden(String),
    TooLarge(u64),
    NoStorage,
    QuotaExceeded {
        needed: u64,
        available: u64,
        requested: u64,
    },
    Internal(String),
}

impl IntoResponse for NodeError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            NodeError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            NodeError::NotFound => (StatusCode::NOT_FOUND, "not found".to_string()),
            NodeError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            NodeError::TooLarge(limit) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("object exceeds the {limit} byte limit"),
            ),
            NodeError::NoStorage => (
                StatusCode::INSUFFICIENT_STORAGE,
                "no storage volumes configured".to_string(),
            ),
            NodeError::QuotaExceeded {
                needed,
                available,
                requested,
            } => (
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "all storage volumes are full: requested {requested}, available {} bytes, needed {needed}",
                    available
                ),
            ),
            NodeError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        (status, Json(json!({ "error": msg }))).into_response()
    }
}

impl From<anyhow::Error> for NodeError {
    fn from(err: anyhow::Error) -> Self {
        NodeError::Internal(err.to_string())
    }
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "id": state.id, "ok": true }))
}

#[derive(Default)]
struct Usage {
    objects: u64,
    bytes: u64,
}

fn scan_usage(dir: &Path) -> Usage {
    let mut usage = Usage::default();
    if let Ok(repos) = fs::read_dir(dir.join("repos")) {
        for repo in repos.flatten() {
            if repo.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let (count, bytes) = scan_repo_dir(&repo.path());
                usage.objects += count;
                usage.bytes += bytes;
            }
        }
    }
    usage
}

/// Count every non-temporary file below one repository directory.
pub(crate) fn scan_repo_dir(dir: &Path) -> (u64, u64) {
    let mut count = 0;
    let mut bytes = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let (c, b) = scan_repo_dir(&entry.path());
            count += c;
            bytes += b;
        } else if file_type.is_file() && !entry.file_name().to_string_lossy().starts_with('.') {
            if let Ok(meta) = entry.metadata() {
                count += 1;
                bytes += meta.len();
            }
        }
    }
    (count, bytes)
}

fn totals(volumes: &[Volume]) -> (u64, Option<u64>, Vec<serde_json::Value>) {
    let used: u64 = volumes.iter().map(|v| v.used).sum();
    let quota = if volumes.iter().all(|v| v.quota.is_some()) {
        Some(volumes.iter().filter_map(|v| v.quota).sum())
    } else {
        None
    };
    let detail = volumes
        .iter()
        .map(|v| {
            json!({
                "path": v.path.to_string_lossy(),
                "used_bytes": v.used,
                "quota_bytes": v.quota,
            })
        })
        .collect();
    (used, quota, detail)
}

async fn stats(State(state): State<AppState>) -> Result<Json<serde_json::Value>, NodeError> {
    let volumes = {
        let mut volumes = state.volumes.lock().unwrap();
        let paths: Vec<(usize, PathBuf)> = volumes
            .iter()
            .enumerate()
            .map(|(i, v)| (i, v.path.clone()))
            .collect();
        for (idx, path) in paths {
            volumes[idx].used = scan_usage(&path).bytes;
        }
        volumes.clone()
    };
    let (used, quota, detail) = totals(&volumes);
    let mut objects = 0u64;
    for v in &volumes {
        objects += scan_usage(&v.path).objects;
    }
    Ok(Json(json!({
        "id": state.id,
        "repo_objects": objects,
        "used_bytes": used,
        "quota_bytes": quota,
        "volumes": detail,
    })))
}

fn parse_volume(spec: &str) -> Result<(PathBuf, Option<u64>)> {
    if let Some((path, quota)) = spec.rsplit_once('=') {
        let q: u64 = quota
            .trim()
            .parse()
            .with_context(|| format!("invalid bytes in --volume {spec}"))?;
        Ok((PathBuf::from(path.trim()), Some(q)))
    } else {
        bail!("--volume must be PATH=BYTES, got: {spec}");
    }
}

/// Build the full node router. Tests use this directly; `run_with_args` uses it
/// after parsing the CLI.
pub fn app(config: &NodeConfig) -> Result<Router> {
    let mut volumes: Vec<Volume> = Vec::new();
    for (path, quota) in &config.volumes {
        fs::create_dir_all(path).with_context(|| format!("create volume {}", path.display()))?;
        let normalized = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if volumes.iter().any(|v: &Volume| {
            v.path == *path
                || fs::canonicalize(&v.path)
                    .map(|p| p == normalized)
                    .unwrap_or(false)
        }) {
            bail!("duplicate storage volume path: {}", path.display());
        }
        let used = scan_usage(path).bytes;
        volumes.push(Volume {
            path: path.clone(),
            quota: *quota,
            used,
        });
    }
    let state = AppState {
        id: config.id.clone(),
        volumes: Arc::new(Mutex::new(volumes)),
    };

    let router = Router::new()
        .route("/health", get(health))
        .route("/stats", get(stats))
        .merge(restic::routes())
        .with_state(state);
    Ok(router)
}

async fn run_inner<I, T>(cli_args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args = Args::parse_from(cli_args);
    let specs: Vec<(PathBuf, Option<u64>)> = if args.volumes.is_empty() {
        vec![(args.data.clone(), args.quota_bytes)]
    } else {
        args.volumes
            .iter()
            .map(|v| parse_volume(v))
            .collect::<Result<_>>()?
    };

    let config = NodeConfig {
        id: args.id.clone(),
        volumes: specs,
    };
    let app = app(&config)?;

    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    let desc: Vec<String> = config
        .volumes
        .iter()
        .map(|(path, quota)| {
            format!(
                "{} (capacity: {})",
                path.display(),
                quota
                    .map(|q| q.to_string())
                    .unwrap_or_else(|| "unlimited".into())
            )
        })
        .collect();
    println!(
        "atrium '{}' listening on http://{} volumes: [{}]",
        config.id,
        args.bind,
        desc.join(", ")
    );
    axum::serve(listener, app).await?;
    Ok(())
}

pub async fn run_with_args<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    run_inner(args).await
}
