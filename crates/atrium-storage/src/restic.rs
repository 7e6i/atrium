//! Restic REST protocol, so `rustic_core`, the `rustic` CLI and the `restic`
//! CLI can use a storage node as a repository backend.
//!
//! The protocol is deliberately small and file-shaped:
//!
//! ```text
//! POST   <base>?create=true          create repository directories
//! HEAD   <base>/config               exists? Content-Length
//! GET    <base>/config               read config
//! POST   <base>/config               write config (403 if it already exists)
//! DELETE <base>/config               remove config
//! GET    <base>/<type>/              list objects of one type
//! GET    <base>/<type>/<id>          read an object
//! HEAD   <base>/<type>/<id>          exists? Content-Length
//! POST   <base>/<type>/<id>          write an object
//! DELETE <base>/<type>/<id>          remove an object
//! ```
//!
//! `type` is one of `data`, `index`, `keys`, `locks`, `snapshots`. Pack files
//! may appear as `data/<id>` (rustic) or `data/<xx>/<id>` (restic); both are
//! accepted and both map to the sharded on-disk layout.
//!
//! Every non-config object is named by the SHA-256 of its stored bytes, so the
//! node verifies `content == id` on upload. That costs one pass over bytes we
//! already have in hand and means a corrupted or mismatched upload can never
//! enter the repository.
//!
//! Listings omit the shard prefix, exactly like `rest-server`, because clients
//! reconstruct the shard themselves.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;
use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use crate::{AppState, NodeError, Volume};

/// Upper bound for one repository object. restic tunes pack size up to 128 MiB
/// for large repositories; keep headroom so it never has to be raised in a
/// patch release.
const MAX_OBJECT_BYTES: u64 = 256 * 1024 * 1024;

const LIST_V1: &str = "application/vnd.x.restic.rest.v1";
const LIST_V2: &str = "application/vnd.x.restic.rest.v2";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Data,
    Index,
    Keys,
    Locks,
    Snapshots,
}

impl Kind {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "data" => Some(Self::Data),
            "index" => Some(Self::Index),
            "keys" => Some(Self::Keys),
            "locks" => Some(Self::Locks),
            "snapshots" => Some(Self::Snapshots),
            _ => None,
        }
    }

    fn dir(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Index => "index",
            Self::Keys => "keys",
            Self::Locks => "locks",
            Self::Snapshots => "snapshots",
        }
    }
}

/// Repository ids are used as a directory name, so allow only a conservative
/// character set and reject anything that could escape the volume.
fn valid_repo(repo: &str) -> Result<(), NodeError> {
    if repo.is_empty()
        || repo.len() > 128
        || repo.starts_with('.')
        || !repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(NodeError::BadRequest("invalid repository id".into()));
    }
    Ok(())
}

/// restic's REST protocol uses exactly 64 lowercase hex characters.
fn valid_id(id: &str) -> Result<(), NodeError> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(NodeError::BadRequest("invalid object id".into()));
    }
    Ok(())
}

fn object_rel(kind: Kind, id: &str) -> PathBuf {
    match kind {
        Kind::Data => Path::new("data").join(&id[..2]).join(id),
        _ => Path::new(kind.dir()).join(id),
    }
}

fn repo_of(volume: &Volume, repo: &str) -> PathBuf {
    volume.repo_dir(repo)
}

/// First volume that has `rel` for this repository.
fn locate(state: &AppState, repo: &str, rel: &Path) -> Option<PathBuf> {
    let volumes = state.volumes.lock().unwrap();
    volumes
        .iter()
        .map(|v| repo_of(v, repo).join(rel))
        .find(|p| p.is_file())
}

fn volumes_snapshot(state: &AppState) -> Vec<Volume> {
    state.volumes.lock().unwrap().clone()
}

fn accounting_write(state: &AppState, idx: usize, bytes: u64) {
    let mut volumes = state.volumes.lock().unwrap();
    if let Some(volume) = volumes.get_mut(idx) {
        volume.used = volume.used.saturating_add(bytes);
    }
}

fn accounting_remove(state: &AppState, paths: &[PathBuf]) {
    let mut volumes = state.volumes.lock().unwrap();
    for path in paths {
        let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(path).is_ok() {
            for volume in volumes.iter_mut() {
                if path.starts_with(&volume.path) {
                    volume.used = volume.used.saturating_sub(len);
                    break;
                }
            }
        }
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/repos/:repo",
            post(create_repo).get(list_query).delete(delete_repo),
        )
        .route(
            "/repos/:repo/",
            post(create_repo).get(list_query).delete(delete_repo),
        )
        .route(
            "/repos/:repo/config",
            get(get_config)
                .head(head_config)
                .post(save_config)
                .delete(delete_config),
        )
        .route("/repos/:repo/:kind", get(list_objects))
        .route("/repos/:repo/:kind/", get(list_objects))
        .route("/repos/:repo/:kind/:name", any(object_any))
        .route("/repos/:repo/data/:name", any(data_any))
        .route("/repos/:repo/data/:shard/:name", any(data_any_sharded))
}

async fn create_repo(
    State(state): State<AppState>,
    AxumPath(repo): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<StatusCode, NodeError> {
    valid_repo(&repo)?;
    if query.get("create").map(String::as_str) != Some("true") {
        return Err(NodeError::BadRequest(
            "repository creation requires ?create=true".into(),
        ));
    }
    if volumes_snapshot(&state).is_empty() {
        return Err(NodeError::NoStorage);
    }
    let dirs: Vec<PathBuf> = volumes_snapshot(&state)
        .iter()
        .map(|v| repo_of(v, &repo))
        .collect();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        for dir in dirs {
            for kind in ["index", "keys", "locks", "snapshots"] {
                std::fs::create_dir_all(dir.join(kind))?;
            }
            for shard in 0..256u16 {
                std::fs::create_dir_all(dir.join("data").join(format!("{shard:02x}")))?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| NodeError::Internal(e.to_string()))?
    .map_err(|e| NodeError::Internal(e.to_string()))?;
    Ok(StatusCode::OK)
}

/// Remove one repository directory from every volume. Used when a stale
/// repository encrypted with an old data key must be discarded so a fresh
/// repository can be created under the current key.
async fn delete_repo(
    State(state): State<AppState>,
    AxumPath(repo): AxumPath<String>,
) -> Result<StatusCode, NodeError> {
    valid_repo(&repo)?;
    let dirs: Vec<(usize, PathBuf, u64)> = volumes_snapshot(&state)
        .iter()
        .enumerate()
        .map(|(index, volume)| {
            let dir = repo_of(volume, &repo);
            let (_, bytes) = crate::scan_repo_dir(&dir);
            (index, dir, bytes)
        })
        .collect();
    let to_remove = dirs.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        for (_, dir, _) in &to_remove {
            if dir.exists() {
                std::fs::remove_dir_all(dir)?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| NodeError::Internal(e.to_string()))?
    .map_err(|e| NodeError::Internal(e.to_string()))?;
    let mut volumes = state.volumes.lock().unwrap();
    for (index, _, bytes) in dirs {
        if let Some(volume) = volumes.get_mut(index) {
            volume.used = volume.used.saturating_sub(bytes);
        }
    }
    Ok(StatusCode::OK)
}

/// Older clients list with `GET <base>/?o=list&type=data` instead of
/// `GET <base>/data/`. Support both.
async fn list_query(
    State(state): State<AppState>,
    AxumPath(repo): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, NodeError> {
    if query.get("o").map(String::as_str) != Some("list") {
        return Err(NodeError::BadRequest(
            "GET on a repository requires ?o=list&type=…".into(),
        ));
    }
    let kind = query
        .get("type")
        .and_then(|k| Kind::parse(k))
        .ok_or_else(|| NodeError::BadRequest("invalid or missing object type".into()))?;
    list_response(&state, &repo, kind, &headers).await
}

async fn list_objects(
    State(state): State<AppState>,
    AxumPath((repo, kind)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, NodeError> {
    let kind =
        Kind::parse(&kind).ok_or_else(|| NodeError::BadRequest("invalid object type".into()))?;
    list_response(&state, &repo, kind, &headers).await
}

async fn list_response(
    state: &AppState,
    repo: &str,
    kind: Kind,
    headers: &HeaderMap,
) -> Result<Response, NodeError> {
    valid_repo(repo)?;

    let mut found = false;
    let mut objects: BTreeMap<String, u64> = BTreeMap::new();
    for volume in volumes_snapshot(state) {
        let dir = repo_of(&volume, repo);
        if !dir.is_dir() {
            continue;
        }
        found = true;
        let (has_type_dir, listing) = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || list_dir(&dir, kind)
        })
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?
        .map_err(|e| NodeError::Internal(e.to_string()))?;
        if !has_type_dir {
            continue;
        }
        for (name, size) in listing {
            let entry = objects.entry(name).or_insert(size);
            *entry = (*entry).max(size);
        }
    }
    if !found {
        return Err(NodeError::NotFound);
    }

    let wants_v2 = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == LIST_V2)
        .unwrap_or(false);

    if wants_v2 {
        #[derive(Serialize)]
        struct Blob {
            name: String,
            size: u64,
        }
        let list: Vec<Blob> = objects
            .into_iter()
            .map(|(name, size)| Blob { name, size })
            .collect();
        Ok(([(header::CONTENT_TYPE, LIST_V2)], axum::Json(list)).into_response())
    } else {
        let names: Vec<String> = objects.into_keys().collect();
        Ok(([(header::CONTENT_TYPE, LIST_V1)], axum::Json(names)).into_response())
    }
}

/// Returns `(dir_exists, [(name, size)])`. For `data`, walks the shard dirs and
/// returns flat names.
fn list_dir(dir: &Path, kind: Kind) -> std::io::Result<(bool, Vec<(String, u64)>)> {
    let type_dir = dir.join(kind.dir());
    if !type_dir.is_dir() {
        return Ok((false, Vec::new()));
    }
    let mut out = Vec::new();
    if kind == Kind::Data {
        for shard in std::fs::read_dir(&type_dir)? {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(shard.path())? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let size = entry.metadata()?.len();
                out.push((name, size));
            }
        }
    } else {
        for entry in std::fs::read_dir(&type_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let size = entry.metadata()?.len();
            out.push((name, size));
        }
    }
    Ok((true, out))
}

// ---------------------------------------------------------------------------
// Object handlers. `any` routes dispatch by method so all object types share
// one implementation.
// ---------------------------------------------------------------------------

async fn object_any(
    State(state): State<AppState>,
    AxumPath((repo, kind, name)): AxumPath<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, NodeError> {
    let kind =
        Kind::parse(&kind).ok_or_else(|| NodeError::BadRequest("invalid object type".into()))?;
    dispatch(state, repo, kind, name, method, headers, body).await
}

async fn data_any(
    State(state): State<AppState>,
    AxumPath((repo, name)): AxumPath<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, NodeError> {
    dispatch(state, repo, Kind::Data, name, method, headers, body).await
}

async fn data_any_sharded(
    State(state): State<AppState>,
    AxumPath((repo, shard, name)): AxumPath<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, NodeError> {
    if name.len() < 2 || name[..2] != shard {
        return Err(NodeError::BadRequest(
            "shard does not match object id".into(),
        ));
    }
    dispatch(state, repo, Kind::Data, name, method, headers, body).await
}

async fn dispatch(
    state: AppState,
    repo: String,
    kind: Kind,
    name: String,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, NodeError> {
    valid_repo(&repo)?;
    valid_id(&name)?;
    match method {
        Method::GET => get_object(&state, &repo, kind, &name, &headers).await,
        Method::HEAD => head_object(&state, &repo, kind, &name).await,
        Method::POST => save_object(&state, &repo, kind, &name, &headers, body).await,
        Method::DELETE => delete_object(&state, &repo, kind, &name).await,
        _ => Err(NodeError::BadRequest("unsupported method".into())),
    }
}

async fn head_object(
    state: &AppState,
    repo: &str,
    kind: Kind,
    name: &str,
) -> Result<Response, NodeError> {
    let path = locate(state, repo, &object_rel(kind, name)).ok_or(NodeError::NotFound)?;
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, meta.len())
        .header(header::ACCEPT_RANGES, "bytes")
        .body(Body::empty())
        .map_err(|e| NodeError::Internal(e.to_string()))
}

async fn get_object(
    state: &AppState,
    repo: &str,
    kind: Kind,
    name: &str,
    headers: &HeaderMap,
) -> Result<Response, NodeError> {
    let path = locate(state, repo, &object_rel(kind, name)).ok_or(NodeError::NotFound)?;
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?;
    let len = file
        .metadata()
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?
        .len();

    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_range(v, len));

    match range {
        Some(Some((start, end))) => {
            file.seek(std::io::SeekFrom::Start(start))
                .await
                .map_err(|e| NodeError::Internal(e.to_string()))?;
            let stream = ReaderStream::new(file.take(end - start + 1));
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, end - start + 1)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::from_stream(stream))
                .map_err(|e| NodeError::Internal(e.to_string()))
        }
        Some(None) => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Body::empty())
            .map_err(|e| NodeError::Internal(e.to_string())),
        None => {
            let stream = ReaderStream::new(file);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, len)
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::from_stream(stream))
                .map_err(|e| NodeError::Internal(e.to_string()))
        }
    }
}

/// `Some(Some(range))` for a satisfiable range, `Some(None)` for an
/// unsatisfiable one, `None` when the header is absent or not a single byte
/// range (in which case the whole object is returned).
fn parse_range(value: &str, len: u64) -> Option<Option<(u64, u64)>> {
    let spec = value.strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    if start.is_empty() {
        // Suffix range: last N bytes.
        let n: u64 = end.parse().ok()?;
        if n == 0 || len == 0 {
            return Some(None);
        }
        let start = len.saturating_sub(n);
        return Some(Some((start, len - 1)));
    }
    let start: u64 = start.parse().ok()?;
    if start >= len {
        return Some(None);
    }
    let end = if end.is_empty() {
        len - 1
    } else {
        end.parse::<u64>().ok()?.min(len - 1)
    };
    if end < start {
        return Some(None);
    }
    Some(Some((start, end)))
}

async fn save_object(
    state: &AppState,
    repo: &str,
    kind: Kind,
    name: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, NodeError> {
    let rel = object_rel(kind, name);
    let parent = rel.parent().unwrap_or(Path::new("")).to_path_buf();
    let declared = declared_len(headers)?;
    store(state, repo, &rel, &parent, Some(name), declared, body).await
}

fn declared_len(headers: &HeaderMap) -> Result<Option<u64>, NodeError> {
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > MAX_OBJECT_BYTES) {
        return Err(NodeError::TooLarge(MAX_OBJECT_BYTES));
    }
    Ok(declared)
}

/// Write one repository file to the first volume with room, verifying content
/// against `expected_id` when the object is content-addressed.
async fn store(
    state: &AppState,
    repo: &str,
    rel: &Path,
    parent: &Path,
    expected_id: Option<&str>,
    declared: Option<u64>,
    body: Body,
) -> Result<Response, NodeError> {
    if state.volumes.lock().unwrap().is_empty() {
        drain_body(body).await;
        return Err(NodeError::NoStorage);
    }
    enum Choice {
        Store(usize, PathBuf),
        Full(NodeError),
    }
    let choice = {
        let volumes = state.volumes.lock().unwrap();
        match volumes
            .iter()
            .position(|v| v.has_space(declared.unwrap_or(0)))
        {
            Some(idx) => Choice::Store(idx, volumes[idx].repo_dir(repo)),
            None => {
                let total_quota: u64 = volumes.iter().filter_map(|v| v.quota).sum();
                let total_used: u64 = volumes.iter().map(|v| v.used).sum();
                Choice::Full(NodeError::QuotaExceeded {
                    needed: declared.unwrap_or(0),
                    available: total_quota.saturating_sub(total_used),
                    requested: declared.unwrap_or(0),
                })
            }
        }
    };
    let (idx, repo_root) = match choice {
        Choice::Store(idx, dir) => (idx, dir),
        Choice::Full(error) => {
            // Consume what the client is already sending before replying;
            // otherwise the response closes the socket mid-upload and the
            // client sees a broken pipe instead of the 507.
            drain_body(body).await;
            return Err(error);
        }
    };
    let dir = repo_root.join(parent);
    let target = repo_root.join(rel);

    let stem = expected_id.map_or_else(
        || format!("{:016x}", TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)),
        str::to_string,
    );
    let tmp = dir.join(format!(
        ".{stem}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));

    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?;

    let written = match write_streamed(body, &tmp, expected_id).await {
        Ok(written) => written,
        Err(err) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err);
        }
    };

    // The name is the content hash, so an existing file already holds exactly
    // these bytes. Re-uploads (request retries) are therefore idempotent and
    // must not be double-counted against the quota.
    if tokio::fs::metadata(&target).await.is_ok() {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Ok(StatusCode::OK.into_response());
    }

    if let Err(err) = tokio::fs::rename(&tmp, &target).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(NodeError::Internal(err.to_string()));
    }
    accounting_write(state, idx, written);
    Ok(StatusCode::OK.into_response())
}

/// Read and discard a request body (bounded), so an early error response is
/// delivered cleanly instead of resetting the connection mid-upload.
async fn drain_body(body: Body) {
    const DRAIN_LIMIT: u64 = 16 * 1024 * 1024;
    let mut stream = body.into_data_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => {
                total += chunk.len() as u64;
                if total >= DRAIN_LIMIT {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// Stream a request body to `tmp`, hashing as we go. When `expected_id` is
/// given, the SHA-256 of the stored bytes must equal it.
async fn write_streamed(
    body: Body,
    tmp: &Path,
    expected_id: Option<&str>,
) -> Result<u64, NodeError> {
    let mut file = tokio::fs::File::create(tmp)
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut stream = body.into_data_stream();
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk: Bytes =
            chunk.map_err(|e| NodeError::BadRequest(format!("reading upload: {e}")))?;
        written += chunk.len() as u64;
        if written > MAX_OBJECT_BYTES {
            return Err(NodeError::TooLarge(MAX_OBJECT_BYTES));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| NodeError::Internal(e.to_string()))?;
    }
    file.flush()
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?;
    drop(file);

    if let Some(expected) = expected_id {
        let actual = hex::encode(hasher.finalize());
        if actual != expected {
            return Err(NodeError::BadRequest(format!(
                "content does not hash to {expected}"
            )));
        }
    }
    Ok(written)
}

async fn delete_object(
    state: &AppState,
    repo: &str,
    kind: Kind,
    name: &str,
) -> Result<Response, NodeError> {
    let rel = object_rel(kind, name);
    let paths: Vec<PathBuf> = volumes_snapshot(state)
        .iter()
        .map(|v| repo_of(v, repo).join(&rel))
        .collect();
    accounting_remove(state, &paths);
    // Deletion is idempotent: retries must succeed even if the object is gone.
    Ok(StatusCode::OK.into_response())
}

// ---------------------------------------------------------------------------
// `config` is a single file with no id, so it gets its own handlers.
// ---------------------------------------------------------------------------

async fn head_config(
    State(state): State<AppState>,
    AxumPath(repo): AxumPath<String>,
) -> Result<Response, NodeError> {
    valid_repo(&repo)?;
    let path = locate(&state, &repo, Path::new("config")).ok_or(NodeError::NotFound)?;
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, meta.len())
        .body(Body::empty())
        .map_err(|e| NodeError::Internal(e.to_string()))
}

async fn get_config(
    State(state): State<AppState>,
    AxumPath(repo): AxumPath<String>,
) -> Result<Response, NodeError> {
    valid_repo(&repo)?;
    let path = locate(&state, &repo, Path::new("config")).ok_or(NodeError::NotFound)?;
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?;
    let len = file
        .metadata()
        .await
        .map_err(|e| NodeError::Internal(e.to_string()))?
        .len();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from_stream(ReaderStream::new(file)))
        .map_err(|e| NodeError::Internal(e.to_string()))
}

async fn save_config(
    State(state): State<AppState>,
    AxumPath(repo): AxumPath<String>,
    body: Body,
) -> Result<Response, NodeError> {
    valid_repo(&repo)?;
    if locate(&state, &repo, Path::new("config")).is_some() {
        // A repository's config is written once. Refusing a second write is
        // what makes `init` fail loudly instead of adopting an existing repo.
        return Err(NodeError::Forbidden(
            "repository config already exists".into(),
        ));
    }
    store(
        &state,
        &repo,
        Path::new("config"),
        Path::new(""),
        None,
        None,
        body,
    )
    .await
}

async fn delete_config(
    State(state): State<AppState>,
    AxumPath(repo): AxumPath<String>,
) -> Result<Response, NodeError> {
    valid_repo(&repo)?;
    let paths: Vec<PathBuf> = volumes_snapshot(&state)
        .iter()
        .map(|v| repo_of(v, &repo).join("config"))
        .collect();
    accounting_remove(&state, &paths);
    Ok(StatusCode::OK.into_response())
}
