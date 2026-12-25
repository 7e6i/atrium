//! Coordinator: node registry, health, and placement metadata for Atrium
//! repositories.
//!
//! Atrium does not store file manifests here any more. A repository is a restic
//! repository; the coordinator only records **which storage nodes hold which
//! repository file**, so clients can read any replica, repair missing ones, and
//! account quota per owner.
//!
//! ```text
//! coord_nodes    id, url, location, last_seen
//! repos          id, owner, created_at
//! repo_objects   repo, kind, id, size, nodes(json), updated_at
//! coord_leases   repo, holder, expires            (prune coordination)
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use atrium_core::{
    hash_bytes, norm_location, now_ms, LeaseRequest, NodeInfo, NodeRecord, NodeRef, Placement,
    RecordObject, RemoveObject, RepairReport, RepoObject, RepoSummary,
};
use atrium_rqlite::{now_secs, row_f64, row_i64, row_str, Db, Row};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS coord_nodes (
    id TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    location TEXT NOT NULL DEFAULT 'default',
    last_seen INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS repos (
    id TEXT PRIMARY KEY,
    owner TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS repo_objects (
    repo TEXT NOT NULL,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    size INTEGER NOT NULL DEFAULT 0,
    nodes TEXT NOT NULL DEFAULT '[]',
    updated_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (repo, kind, id)
);
CREATE TABLE IF NOT EXISTS coord_leases (
    repo TEXT PRIMARY KEY,
    holder TEXT NOT NULL,
    expires REAL NOT NULL
);
"#;

#[derive(Parser, Debug)]
#[command(about = "Repository placement coordinator")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:7362")]
    bind: SocketAddr,
    /// rqlite HTTP endpoint (required; default http://127.0.0.1:4001).
    #[arg(long, env = "ATRIUM_RQLITE_URL")]
    rqlite_url: Option<String>,
    /// How many nodes each repository object should live on.
    #[arg(long, default_value_t = 3)]
    replication: usize,
    /// How often to re-check node health (seconds).
    #[arg(long, default_value_t = 5)]
    health_interval: u64,
}

#[derive(Clone)]
struct AppState {
    nodes: Arc<Mutex<BTreeMap<String, NodeRecord>>>,
    online: Arc<Mutex<HashMap<String, bool>>>,
    replication: usize,
    db: Arc<Db>,
    client: reqwest::Client,
}

#[derive(Debug)]
enum ApiError {
    BadRequest(String),
    Conflict(String),
    Internal(String),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m),
            ApiError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        (status, Json(json!({ "error": msg }))).into_response()
    }
}

fn init_schema(db: &Db) -> Result<()> {
    for stmt in SCHEMA.split(';') {
        let stmt = stmt.trim();
        if !stmt.is_empty() {
            db.execute(stmt, &[])?;
        }
    }
    Ok(())
}

/// Repository ids double as a URL path segment and a directory name on nodes.
fn valid_repo(repo: &str) -> Result<(), ApiError> {
    if repo.is_empty()
        || repo.len() > 128
        || repo.starts_with('.')
        || !repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ApiError::BadRequest("invalid repository id".into()));
    }
    Ok(())
}

fn valid_kind(kind: &str) -> Result<(), ApiError> {
    match kind {
        "config" | "data" | "index" | "keys" | "locks" | "snapshots" => Ok(()),
        _ => Err(ApiError::BadRequest(
            "invalid repository object kind".into(),
        )),
    }
}

fn valid_object_id(kind: &str, id: &str) -> Result<(), ApiError> {
    if kind == "config" {
        return if id == "config" {
            Ok(())
        } else {
            Err(ApiError::BadRequest("config has no id".into()))
        };
    }
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ApiError::BadRequest("invalid object id".into()));
    }
    Ok(())
}

fn node_from_row(row: &Row) -> NodeRecord {
    NodeRecord {
        id: row_str(row, "id"),
        url: row_str(row, "url"),
        location: norm_location(&row_str(row, "location")),
        last_seen: row_i64(row, "last_seen").max(0) as u64,
    }
}

fn load_nodes(db: &Db) -> Result<BTreeMap<String, NodeRecord>> {
    let mut nodes = BTreeMap::new();
    for row in db.query(
        "SELECT id, url, location, last_seen FROM coord_nodes ORDER BY id",
        &[],
    )? {
        let node = node_from_row(&row);
        nodes.insert(node.id.clone(), node);
    }
    Ok(nodes)
}

fn persist_node(db: &Db, node: &NodeRecord) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO coord_nodes(id, url, location, last_seen) VALUES(?1,?2,?3,?4)",
        &[
            json!(node.id),
            json!(node.url),
            json!(node.location),
            json!(node.last_seen),
        ],
    )?;
    Ok(())
}

impl AppState {
    async fn online_nodes(&self) -> Vec<NodeInfo> {
        let nodes = self.nodes.lock().await.clone();
        let online = self.online.lock().await.clone();
        nodes
            .values()
            .map(|n| NodeInfo {
                id: n.id.clone(),
                url: n.url.clone(),
                location: n.location.clone(),
                online: *online.get(&n.id).unwrap_or(&false),
                last_seen: n.last_seen,
            })
            .collect()
    }

    async fn online_only(&self) -> Vec<NodeInfo> {
        self.online_nodes()
            .await
            .into_iter()
            .filter(|n| n.online)
            .collect()
    }
}

async fn reload_nodes(state: &AppState) -> Result<()> {
    let nodes = load_nodes(&state.db)?;
    let known: HashSet<String> = nodes.keys().cloned().collect();
    let mut online = state.online.lock().await;
    online.retain(|id, _| known.contains(id));
    for id in nodes.keys() {
        online.entry(id.clone()).or_insert(false);
    }
    *state.nodes.lock().await = nodes;
    Ok(())
}

fn health_url(node_url: &str) -> String {
    format!("{}/health", node_url.trim_end_matches('/'))
}

async fn refresh_online(state: &AppState) {
    if let Err(e) = reload_nodes(state).await {
        eprintln!("warning: reload coordinator node registry from rqlite: {e:#}");
    }
    let nodes: Vec<NodeRecord> = state.nodes.lock().await.values().cloned().collect();
    let mut set = tokio::task::JoinSet::new();
    for node in nodes {
        let client = state.client.clone();
        set.spawn(async move {
            let ok = client
                .get(health_url(&node.url))
                // A fresh connection each probe: a pooled keep-alive from
                // before a crash would otherwise report a dead node as alive.
                .header(reqwest::header::CONNECTION, "close")
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false);
            (node.id, ok)
        });
    }
    let mut online = HashMap::new();
    while let Some(res) = set.join_next().await {
        if let Ok((id, ok)) = res {
            online.insert(id, ok);
        }
    }
    let now = now_ms();
    {
        let mut nodes = state.nodes.lock().await;
        let mut changed = Vec::new();
        for (id, ok) in &online {
            if let Some(node) = nodes.get_mut(id) {
                if *ok {
                    let prev = node.last_seen;
                    node.last_seen = now;
                    // Persisting every probe made every placement request write
                    // to rqlite (and queue behind the Raft leader); once per
                    // 30s is plenty for "last seen".
                    if prev == 0 || now.saturating_sub(prev) >= 30_000 {
                        changed.push(node.clone());
                    }
                }
            }
        }
        let mut flags = state.online.lock().await;
        for id in nodes.keys() {
            flags.insert(id.clone(), *online.get(id).unwrap_or(&false));
        }
        drop(flags);
        for node in changed {
            if let Err(e) = persist_node(&state.db, &node) {
                eprintln!("warning: persist node last_seen: {e:#}");
            }
        }
    }
}

/// Deterministic, location-diverse ordering. The same (repo, object, node)
/// always yields the same rank, so independent writers agree on targets.
fn order_targets(nodes: &[NodeInfo], seed: &str, holders: &HashSet<String>) -> Vec<NodeRef> {
    let mut candidates: Vec<(String, NodeInfo)> = nodes
        .iter()
        .filter(|n| n.online && !holders.contains(&n.id))
        .map(|n| {
            let score = hash_bytes(format!("{seed}:{}", n.id).as_bytes());
            (score, n.clone())
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));

    let holder_locations: HashSet<String> = nodes
        .iter()
        .filter(|n| holders.contains(&n.id))
        .map(|n| norm_location(&n.location))
        .collect();

    let mut ordered = Vec::new();
    let mut used_locations: HashSet<String> = holder_locations.clone();
    // First pass: nodes in locations that hold no copy yet.
    for (_, node) in &candidates {
        let location = norm_location(&node.location);
        if used_locations.insert(location) {
            ordered.push(NodeRef {
                id: node.id.clone(),
                url: node.url.trim_end_matches('/').to_string(),
                location: node.location.clone(),
            });
        }
    }
    // Second pass: extra nodes, for when there are fewer locations than copies.
    for (_, node) in candidates {
        if !ordered.iter().any(|n| n.id == node.id) {
            ordered.push(NodeRef {
                id: node.id.clone(),
                url: node.url.trim_end_matches('/').to_string(),
                location: node.location.clone(),
            });
        }
    }
    ordered
}

fn object_url(node_url: &str, repo: &str, kind: &str, id: &str) -> String {
    let base = format!("{}/repos/{repo}", node_url.trim_end_matches('/'));
    if kind == "config" {
        format!("{base}/config")
    } else {
        format!("{base}/{kind}/{id}")
    }
}

fn load_object(
    state: &AppState,
    repo: &str,
    kind: &str,
    id: &str,
) -> Result<Option<RepoObject>, ApiError> {
    let row = state
        .db
        .query_one(
            "SELECT repo, kind, id, size, nodes, updated_at FROM repo_objects WHERE repo=?1 AND kind=?2 AND id=?3",
            &[json!(repo), json!(kind), json!(id)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(row.map(|row| RepoObject {
        repo: row_str(&row, "repo"),
        kind: row_str(&row, "kind"),
        id: row_str(&row, "id"),
        size: row_i64(&row, "size").max(0) as u64,
        nodes: serde_json::from_str::<Vec<String>>(&row_str(&row, "nodes")).unwrap_or_default(),
        updated_at: row_i64(&row, "updated_at").max(0) as u64,
    }))
}

fn save_object(state: &AppState, object: &RepoObject) -> Result<(), ApiError> {
    state
        .db
        .execute(
            "INSERT OR REPLACE INTO repo_objects(repo, kind, id, size, nodes, updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
            &[
                json!(object.repo),
                json!(object.kind),
                json!(object.id),
                json!(object.size),
                json!(serde_json::to_string(&object.nodes).unwrap_or_else(|_| "[]".into())),
                json!(now_ms()),
            ],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(())
}

fn delete_object_row(state: &AppState, repo: &str, kind: &str, id: &str) -> Result<(), ApiError> {
    state
        .db
        .execute(
            "DELETE FROM repo_objects WHERE repo=?1 AND kind=?2 AND id=?3",
            &[json!(repo), json!(kind), json!(id)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Node registry
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RegisterNodeRequest {
    id: String,
    url: String,
    #[serde(default)]
    location: String,
}

async fn register_node(
    State(state): State<AppState>,
    Json(req): Json<RegisterNodeRequest>,
) -> Result<Json<NodeInfo>, ApiError> {
    let id = req.id.trim().to_string();
    let url = req.url.trim().trim_end_matches('/').to_string();
    if id.is_empty() || url.is_empty() {
        return Err(ApiError::BadRequest("id and url are required".into()));
    }
    let record = NodeRecord {
        id: id.clone(),
        url,
        location: norm_location(&req.location),
        last_seen: now_ms(),
    };
    persist_node(&state.db, &record).map_err(|e| ApiError::Internal(e.to_string()))?;
    refresh_online(&state).await;

    let nodes = state.online_nodes().await;
    let node = nodes
        .into_iter()
        .find(|n| n.id == id)
        .ok_or_else(|| ApiError::Internal("node disappeared after registration".into()))?;
    Ok(Json(node))
}

async fn list_nodes(State(state): State<AppState>) -> Json<Vec<NodeInfo>> {
    refresh_online(&state).await;
    Json(state.online_nodes().await)
}

// ---------------------------------------------------------------------------
// Repository catalog and placement
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RegisterRepoRequest {
    #[serde(default)]
    owner: String,
}

async fn register_repo(
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Json(req): Json<RegisterRepoRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    valid_repo(&repo)?;
    state
        .db
        .execute(
            "INSERT OR IGNORE INTO repos(id, owner, created_at) VALUES(?1,?2,?3)",
            &[json!(repo), json!(req.owner.trim()), json!(now_ms())],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !req.owner.trim().is_empty() {
        state
            .db
            .execute(
                "UPDATE repos SET owner=?2 WHERE id=?1 AND owner=''",
                &[json!(repo), json!(req.owner.trim())],
            )
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    Ok(Json(json!({ "repo": repo, "owner": req.owner.trim() })))
}

/// Remove all placement/catalog/lease records for a repository. Storage
/// nodes delete their repository directories separately when a stale key is
/// being replaced.
async fn delete_repo(
    State(state): State<AppState>,
    Path(repo): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    valid_repo(&repo)?;
    state
        .db
        .execute_batch(&[
            (
                "DELETE FROM repo_objects WHERE repo=?1",
                vec![json!(repo)],
            ),
            ("DELETE FROM repos WHERE id=?1", vec![json!(repo)]),
            (
                "DELETE FROM coord_leases WHERE repo=?1",
                vec![json!(repo)],
            ),
        ])
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn list_repos(State(state): State<AppState>) -> Result<Json<Vec<RepoSummary>>, ApiError> {
    let mut repos: BTreeMap<String, RepoSummary> = BTreeMap::new();
    if let Ok(rows) = state
        .db
        .query("SELECT id, owner FROM repos ORDER BY id", &[])
    {
        for row in rows {
            let id = row_str(&row, "id");
            repos.insert(
                id.clone(),
                RepoSummary {
                    id,
                    owner: row_str(&row, "owner"),
                    ..RepoSummary::default()
                },
            );
        }
    }
    let rows = state
        .db
        .query("SELECT repo, size FROM repo_objects", &[])
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    for row in rows {
        let repo_id = row_str(&row, "repo");
        let size = row_i64(&row, "size").max(0) as u64;
        let entry = repos.entry(repo_id.clone()).or_insert_with(|| RepoSummary {
            id: repo_id,
            ..RepoSummary::default()
        });
        entry.objects += 1;
        entry.bytes += size;
    }
    Ok(Json(repos.into_values().collect()))
}

async fn repo_nodes(
    State(state): State<AppState>,
    Path(repo): Path<String>,
) -> Result<Json<Vec<NodeInfo>>, ApiError> {
    valid_repo(&repo)?;
    // The background health loop keeps online flags fresh; probing every node
    // here made each placement call cost several HTTP round-trips.
    Ok(Json(state.online_only().await))
}

#[derive(Deserialize)]
struct PlacementRequest {
    kind: String,
    id: String,
}

async fn placement(
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Json(req): Json<PlacementRequest>,
) -> Result<Json<Placement>, ApiError> {
    valid_repo(&repo)?;
    valid_kind(&req.kind)?;
    valid_object_id(&req.kind, &req.id)?;

    let object = load_object(&state, &repo, &req.kind, &req.id)?;
    let recorded: Vec<String> = object.map(|o| o.nodes).unwrap_or_default();
    let recorded_set: HashSet<String> = recorded.iter().cloned().collect();
    let nodes = state.online_nodes().await;
    let known: HashMap<String, NodeInfo> =
        nodes.iter().map(|n| (n.id.clone(), n.clone())).collect();

    let holders: Vec<NodeRef> = recorded
        .iter()
        .filter_map(|id| known.get(id))
        .map(|n| NodeRef {
            id: n.id.clone(),
            url: n.url.trim_end_matches('/').to_string(),
            location: n.location.clone(),
        })
        .collect();
    let seed = format!("{repo}:{}:{}", req.kind, req.id);
    let targets = order_targets(&nodes, &seed, &recorded_set);
    let desired = state.replication.max(1);
    let effective = desired.min(nodes.len().max(1));
    Ok(Json(Placement {
        holders,
        targets,
        replication: effective,
    }))
}

async fn record_object(
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Json(req): Json<RecordObject>,
) -> Result<Json<RepoObject>, ApiError> {
    valid_repo(&repo)?;
    valid_kind(&req.kind)?;
    valid_object_id(&req.kind, &req.id)?;
    let mut object = load_object(&state, &repo, &req.kind, &req.id)?.unwrap_or(RepoObject {
        repo: repo.clone(),
        kind: req.kind.clone(),
        id: req.id.clone(),
        size: 0,
        nodes: Vec::new(),
        updated_at: 0,
    });
    for node in req.nodes {
        if !object.nodes.contains(&node) {
            object.nodes.push(node);
        }
    }
    object.size = object.size.max(req.size);
    save_object(&state, &object)?;
    Ok(Json(object))
}

async fn remove_object_nodes(
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Json(req): Json<RemoveObject>,
) -> Result<Json<serde_json::Value>, ApiError> {
    valid_repo(&repo)?;
    valid_kind(&req.kind)?;
    valid_object_id(&req.kind, &req.id)?;
    let Some(mut object) = load_object(&state, &repo, &req.kind, &req.id)? else {
        return Ok(Json(json!({ "ok": true, "remaining": [] })));
    };
    object.nodes.retain(|node| !req.nodes.contains(node));
    if object.nodes.is_empty() {
        delete_object_row(&state, &repo, &req.kind, &req.id)?;
    } else {
        save_object(&state, &object)?;
    }
    Ok(Json(json!({ "ok": true, "remaining": object.nodes })))
}

async fn delete_object(
    State(state): State<AppState>,
    Path((repo, kind, id)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    valid_repo(&repo)?;
    valid_kind(&kind)?;
    valid_object_id(&kind, &id)?;
    delete_object_row(&state, &repo, &kind, &id)?;
    Ok(Json(json!({ "ok": true })))
}

async fn list_objects(
    State(state): State<AppState>,
    Path(repo): Path<String>,
) -> Result<Json<Vec<RepoObject>>, ApiError> {
    valid_repo(&repo)?;
    let rows = state
        .db
        .query(
            "SELECT repo, kind, id, size, nodes, updated_at FROM repo_objects WHERE repo=?1 ORDER BY kind, id",
            &[json!(repo)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(
        rows.into_iter()
            .map(|row| RepoObject {
                repo: row_str(&row, "repo"),
                kind: row_str(&row, "kind"),
                id: row_str(&row, "id"),
                size: row_i64(&row, "size").max(0) as u64,
                nodes: serde_json::from_str::<Vec<String>>(&row_str(&row, "nodes"))
                    .unwrap_or_default(),
                updated_at: row_i64(&row, "updated_at").max(0) as u64,
            })
            .collect(),
    ))
}

// ---------------------------------------------------------------------------
// Repair
// ---------------------------------------------------------------------------

async fn repair(
    State(state): State<AppState>,
    Path(repo): Path<String>,
) -> Result<Json<RepairReport>, ApiError> {
    valid_repo(&repo)?;
    refresh_online(&state).await;
    let desired = state.replication.max(1);
    let nodes = state.online_nodes().await;
    let online: Vec<&NodeInfo> = nodes.iter().filter(|n| n.online).collect();
    // Never report/fail repair against a copy target higher than the number
    // of storage nodes actually online: a 2-node mesh is healthy at 2 copies
    // even when the desired factor is 3.
    let replication = desired.min(online.len().max(1));
    let online_ids: HashSet<String> = online.iter().map(|n| n.id.clone()).collect();
    let online_map: HashMap<String, &NodeInfo> =
        online.iter().map(|n| (n.id.clone(), *n)).collect();
    let locations: HashSet<String> = online.iter().map(|n| norm_location(&n.location)).collect();

    let mut report = RepairReport {
        online_nodes: online.len(),
        distinct_locations: locations.len(),
        ..RepairReport::default()
    };
    if locations.len() < replication {
        report.warnings.push(format!(
            "Only {} distinct location(s) for {replication} replica(s); copies may share a failure domain.",
            locations.len()
        ));
    }

    let rows = state
        .db
        .query(
            "SELECT repo, kind, id, size, nodes, updated_at FROM repo_objects WHERE repo=?1 ORDER BY kind, id",
            &[json!(repo)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    for row in rows {
        let mut object = RepoObject {
            repo: row_str(&row, "repo"),
            kind: row_str(&row, "kind"),
            id: row_str(&row, "id"),
            size: row_i64(&row, "size").max(0) as u64,
            nodes: serde_json::from_str::<Vec<String>>(&row_str(&row, "nodes")).unwrap_or_default(),
            updated_at: row_i64(&row, "updated_at").max(0) as u64,
        };
        report.checked += 1;

        // Trust nothing: a recorded holder may have lost its copy to a disk
        // failure while the node stayed healthy. Verify each online holder and
        // drop the ones that no longer answer for this object.
        let mut live: Vec<&NodeInfo> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        for id in &object.nodes {
            let Some(node) = online_map.get(id) else {
                continue;
            };
            let url = object_url(&node.url, &repo, &object.kind, &object.id);
            match state
                .client
                .head(&url)
                .timeout(Duration::from_secs(5))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => live.push(*node),
                _ => missing.push(id.clone()),
            }
        }
        if !missing.is_empty() {
            object.nodes.retain(|id| !missing.contains(id));
            report.details.push(format!(
                "{}:{}: dropped {} missing holder(s)",
                object.kind,
                object.id,
                missing.len()
            ));
            // Persist the pruned placement now. If no live copy is left below,
            // this row must not keep claiming holders that lost the object;
            // when the last holder is gone the row goes too.
            if object.nodes.is_empty() {
                delete_object_row(&state, &repo, &object.kind, &object.id)?;
            } else {
                save_object(&state, &object)?;
            }
        }
        if live.len() >= replication {
            if missing.is_empty() {
                report.healthy += 1;
            }
            continue;
        }

        // Fetch one good copy from a verified holder.
        let mut bytes: Option<Vec<u8>> = None;
        for source in &live {
            let url = object_url(&source.url, &repo, &object.kind, &object.id);
            let resp = state
                .client
                .get(&url)
                .timeout(Duration::from_secs(20))
                .send()
                .await;
            match resp {
                Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                    Ok(body) => {
                        bytes = Some(body.to_vec());
                        break;
                    }
                    Err(err) => report.details.push(format!(
                        "{}:{}: read from {}: {err}",
                        object.kind, object.id, source.id
                    )),
                },
                Ok(resp) => report.details.push(format!(
                    "{}:{}: {} answered {}",
                    object.kind,
                    object.id,
                    source.id,
                    resp.status()
                )),
                Err(err) => report.details.push(format!(
                    "{}:{}: {} unreachable: {err}",
                    object.kind, object.id, source.id
                )),
            }
        }
        let Some(bytes) = bytes else {
            report.failed += 1;
            report.details.push(format!(
                "{}:{}: no live replica to copy from",
                object.kind, object.id
            ));
            continue;
        };

        let verified: HashSet<String> = object.nodes.iter().cloned().collect();
        let seed = format!("{repo}:{}:{}", object.kind, object.id);
        let targets = order_targets(&nodes, &seed, &verified);
        let need = replication.saturating_sub(live.len());
        let mut stored = 0usize;
        for target in targets {
            if stored >= need {
                break;
            }
            if !online_ids.contains(&target.id) {
                continue;
            }
            let url = object_url(&target.url, &repo, &object.kind, &object.id);
            let ok = state
                .client
                .post(&url)
                .body(bytes.clone())
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false);
            if ok {
                report.replicated += 1;
                stored += 1;
                report.details.push(format!(
                    "{}:{}: copied to {}",
                    object.kind, object.id, target.id
                ));
                if !object.nodes.contains(&target.id) {
                    object.nodes.push(target.id.clone());
                }
            } else {
                report.failed += 1;
                report.details.push(format!(
                    "{}:{}: failed to copy to {}",
                    object.kind, object.id, target.id
                ));
            }
        }
        if stored > 0 {
            save_object(&state, &object)?;
        } else if need > 0 {
            report.failed += 1;
        }
    }
    Ok(Json(report))
}

// ---------------------------------------------------------------------------
// Prune leases
// ---------------------------------------------------------------------------

async fn acquire_lease(
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Json(req): Json<LeaseRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    valid_repo(&repo)?;
    let holder = req.holder.trim().to_string();
    if holder.is_empty() {
        return Err(ApiError::BadRequest("holder is required".into()));
    }
    let ttl = req.ttl.clamp(1.0, 24.0 * 3600.0);
    let now = now_secs();
    let existing = state
        .db
        .query_one(
            "SELECT holder, expires FROM coord_leases WHERE repo=?1",
            &[json!(repo)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if let Some(row) = existing {
        let current = row_str(&row, "holder");
        let expires = row_f64(&row, "expires");
        if expires > now && current != holder {
            return Err(ApiError::Conflict(format!(
                "repository {repo} is leased by {current} until {expires:.0}"
            )));
        }
    }
    let expires = now + ttl;
    state
        .db
        .execute(
            "INSERT OR REPLACE INTO coord_leases(repo, holder, expires) VALUES(?1,?2,?3)",
            &[json!(repo), json!(holder), json!(expires)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(
        json!({ "repo": repo, "holder": holder, "expires": expires }),
    ))
}

#[derive(Deserialize)]
struct LeaseQuery {
    holder: String,
}

async fn release_lease(
    State(state): State<AppState>,
    Path(repo): Path<String>,
    Query(query): Query<LeaseQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    valid_repo(&repo)?;
    state
        .db
        .execute(
            "DELETE FROM coord_leases WHERE repo=?1 AND holder=?2",
            &[json!(repo), json!(query.holder)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

async fn lease_status(
    State(state): State<AppState>,
    Path(repo): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    valid_repo(&repo)?;
    let row = state
        .db
        .query_one(
            "SELECT holder, expires FROM coord_leases WHERE repo=?1",
            &[json!(repo)],
        )
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let active = row
        .as_ref()
        .map(|row| row_f64(row, "expires") > now_secs())
        .unwrap_or(false);
    Ok(Json(json!({
        "repo": repo,
        "active": active,
        "holder": row.as_ref().map(|r| row_str(r, "holder")).unwrap_or_default(),
        "expires": row.as_ref().map(|r| row_f64(r, "expires")).unwrap_or(0.0),
    })))
}

async fn status(State(state): State<AppState>) -> Json<serde_json::Value> {
    refresh_online(&state).await;
    let nodes = state.online_nodes().await;
    let online: Vec<&NodeInfo> = nodes.iter().filter(|n| n.online).collect();
    let locations: HashSet<String> = online.iter().map(|n| norm_location(&n.location)).collect();
    let objects = state
        .db
        .query_one(
            "SELECT COUNT(*) AS n, COALESCE(SUM(size),0) AS bytes FROM repo_objects",
            &[],
        )
        .ok()
        .flatten();
    let repos = state
        .db
        .query_one("SELECT COUNT(*) AS n FROM repos", &[])
        .ok()
        .flatten();
    let mut warnings = Vec::new();
    let desired = state.replication.max(1);
    let effective = desired.min(online.len().max(1));
    if online.len() < desired {
        warnings.push(format!(
            "{} of {} storage nodes online; new objects will be under-replicated.",
            online.len(),
            desired
        ));
    }
    if locations.len() < desired {
        warnings.push(format!(
            "{} distinct location(s) for {} replica(s).",
            locations.len(),
            desired
        ));
    }
    Json(json!({
        "ok": true,
        "replication_factor": desired,
        "effective_replication": effective,
        "nodes_total": nodes.len(),
        "nodes_online": online.len(),
        "distinct_locations": locations.len(),
        "warnings": warnings,
        "repos": repos.map(|r| row_i64(&r, "n")).unwrap_or(0),
        "objects": objects.as_ref().map(|r| row_i64(r, "n")).unwrap_or(0),
        "bytes": objects.as_ref().map(|r| row_i64(r, "bytes")).unwrap_or(0),
        "metadata": {
            "backend": "rqlite",
            "rqlite": state.db.status(),
        },
    }))
}

fn coord_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({ "ok": true })) }))
        .route("/api/storage/nodes", get(list_nodes).post(register_node))
        .route("/api/repos", get(list_repos))
        .route("/api/repos/:repo", post(register_repo).delete(delete_repo))
        .route("/api/repos/:repo/nodes", get(repo_nodes))
        .route("/api/repos/:repo/placement", post(placement))
        .route(
            "/api/repos/:repo/objects",
            get(list_objects).post(record_object),
        )
        .route("/api/repos/:repo/objects/remove", post(remove_object_nodes))
        .route(
            "/api/repos/:repo/objects/:kind/:id",
            axum::routing::delete(delete_object),
        )
        .route("/api/repos/:repo/repair", post(repair))
        .route(
            "/api/repos/:repo/lease",
            get(lease_status).post(acquire_lease).delete(release_lease),
        )
        .route("/api/status", get(status))
        .with_state(state)
}

fn connect(rqlite_url: &str, rqlite_auth: &str) -> Result<Db> {
    let db = Db::connect(rqlite_url, rqlite_auth)
        .with_context(|| format!("connect coordinator to rqlite at {rqlite_url}"))?;
    init_schema(&db)?;
    Ok(db)
}

async fn build_state(db: Db, replication: usize, health_interval: u64) -> Result<AppState> {
    let nodes = load_nodes(&db)?;
    let mut online = HashMap::new();
    for id in nodes.keys() {
        online.insert(id.clone(), false);
    }
    let state = AppState {
        nodes: Arc::new(Mutex::new(nodes)),
        online: Arc::new(Mutex::new(online)),
        replication: replication.max(1),
        db: Arc::new(db),
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()?,
    };
    {
        let state = state.clone();
        let interval = Duration::from_secs(health_interval.max(1));
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                refresh_online(&state).await;
            }
        });
    }
    Ok(state)
}

/// Run the coordinator as part of another process (single-service mode).
pub async fn serve_in_process(
    bind: SocketAddr,
    rqlite_url: &str,
    rqlite_auth: &str,
    replication: usize,
    health_interval: u64,
) -> Result<()> {
    let db = connect(rqlite_url, rqlite_auth)?;
    let state = build_state(db, replication, health_interval).await?;
    let app = coord_router(state);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind coordinator on {bind}"))?;
    println!("atrium coordinator API on http://{bind}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Build the coordinator router for tests and in-process embedding.
pub async fn app(rqlite_url: &str, rqlite_auth: &str, replication: usize) -> Result<Router> {
    let db = connect(rqlite_url, rqlite_auth)?;
    let state = build_state(db, replication, 5).await?;
    Ok(coord_router(state))
}

async fn run_inner<I, T>(cli_args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args = Args::parse_from(cli_args);
    let rqlite_url = args
        .rqlite_url
        .clone()
        .unwrap_or_else(|| "http://127.0.0.1:4001".to_string());
    let db = connect(&rqlite_url, "")?;
    let state = build_state(db, args.replication, args.health_interval).await?;
    let listener = tokio::net::TcpListener::bind(args.bind)
        .await
        .with_context(|| format!("bind coordinator on {}", args.bind))?;
    println!("atrium coordinator API on http://{}", args.bind);
    axum::serve(listener, coord_router(state)).await?;
    Ok(())
}

pub async fn run_with_args<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    run_inner(args).await
}
