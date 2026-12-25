//! Repository catalog and snapshot browsing for the portal.
//!
//! Snapshots are restic repositories, one per owner, spread across storage
//! nodes by `atrium-backend`. Browsing them requires the owner's data key
//! because the repository password is derived from it, so every read needs an
//! unlocked session (423 otherwise). Administrators may look at any owner's
//! snapshots; everybody else only sees their own.
//!
//! Opening a repository decrypts and loads its index, which is the expensive
//! part of every browse request. [`with_repo`] keeps recently used handles in
//! an in-memory cache keyed by coordinator, repository and data key. Handles
//! are dropped after idling, when the key changes (lock/logout), and replaced
//! as soon as the snapshot list changes so a new backup shows up promptly.
//! Cached handles never replace the repository on the storage nodes: they are
//! derived, process-local read state that disappears on restart.

use crate::auth::require_user;
use crate::db::{now_secs, row_f64, row_str};
use crate::error::{ApiError, ApiResult};
use crate::keys::session_key;
use crate::state::AppState;
use atrium_backend::{Entry, FleetConfig, Repo, UploadError};
use atrium_core::{LiveEntry, LiveManifest};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use sha2::{Digest, Sha256};

/// Maximum size of one portal upload, matching the router body limit.
pub const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Query string of the browse endpoints: an optional path inside the snapshot.
#[derive(Debug, Default, Deserialize)]
pub struct PathQuery {
    #[serde(default)]
    pub path: String,
    /// `recursive=1` on the logical tree endpoint switches it to the whole-tree
    /// view used by the Atrium search/filter explorer.
    #[serde(default)]
    pub recursive: Option<String>,
}

impl PathQuery {
    fn wants_recursive(&self) -> bool {
        matches!(
            self.recursive.as_deref(),
            Some("1" | "true" | "TRUE" | "yes" | "on")
        )
    }
}

/// Upper bound for the whole-tree response. Above this the browser falls back
/// to folder-at-a-time browsing instead of downloading a huge JSON document.
const FULL_TREE_LIMIT: usize = 50_000;

/// `GET /api/repos`: the coordinator's catalog, filtered to what the caller may
/// see. The coordinator returns a bare array; the portal gets `{"repos": [...]}`.
pub async fn list_repos_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let catalog = catalog(&state).await?;
    let repos: Vec<Value> = catalog
        .into_iter()
        .filter(|repo| user.role == "admin" || repo["owner"].as_str() == Some(&user.username))
        .map(|repo| {
            json!({
                "id": repo["id"].as_str().unwrap_or(""),
                "owner": repo["owner"].as_str().unwrap_or(""),
                "objects": repo["objects"].as_u64().unwrap_or(0),
                "bytes": repo["bytes"].as_u64().unwrap_or(0),
            })
        })
        .collect();
    Ok(Json(json!({"repos": repos})))
}

/// `GET /api/repos/:owner/snapshots`: history for one owner, newest first.
pub async fn repo_snapshots_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(owner): Path<String>,
) -> ApiResult<Json<Value>> {
    let owner = owner.trim().to_string();
    let key = repository_access(&state, &headers, &owner)?;
    let label = owner.clone();
    let snapshots = with_repo(&state, &owner, key, move |repo| {
        repo.snapshots().map_err(|err| {
            ApiError::new(
                StatusCode::BAD_GATEWAY.as_u16(),
                format!("could not list snapshots for {label}: {err:#}"),
            )
        })
    })
    .await?;
    Ok(Json(json!({"owner": owner, "snapshots": snapshots})))
}

/// `GET /api/repos/:owner/snapshots/:snapshot/ls?path=`: one folder of a
/// snapshot. `path` is relative to the snapshot root; entries are its direct
/// children, with paths relative to that folder.
pub async fn repo_ls_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((owner, snapshot)): Path<(String, String)>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Json<Value>> {
    let owner = owner.trim().to_string();
    let key = repository_access(&state, &headers, &owner)?;
    check_snapshot(&snapshot)?;
    let path = normalize_subpath(&query.path)?;
    let target = snapshot_spec(&snapshot, &path);
    let label = snapshot.trim().to_string();
    let entries = with_repo(&state, &owner, key, move |repo| {
        let entries = repo.ls_direct(&target).map_err(|err| {
            ApiError::not_found(format!("No such folder in snapshot {label}: {err:#}"))
        })?;
        Ok(direct_children(entries))
    })
    .await?;
    Ok(Json(json!({"entries": entries})))
}

/// One node shown as a column in the Atrium explorer.
#[derive(Clone)]
struct NodeColumn {
    id: String,
    name: String,
    hostname: String,
    online: bool,
    last_seen: f64,
}

#[derive(Default)]
struct CommittedTree {
    entries: Vec<Entry>,
    /// node id -> direct children of the requested folder in that node's
    /// newest committed snapshots, keyed by name.
    presence: HashMap<String, HashMap<String, Entry>>,
}

#[derive(Default)]
struct FullCommittedTree {
    entries: Vec<Entry>,
    /// node id -> every entry present in that node's newest committed
    /// snapshots, keyed by full path relative to the Atrium root.
    presence: HashMap<String, HashMap<String, Entry>>,
    truncated: bool,
}

struct LiveState {
    updated_at: f64,
    entries: Arc<HashMap<String, LiveEntry>>,
}

struct CachedLive {
    updated_at: f64,
    owner: String,
    entries: Arc<HashMap<String, LiveEntry>>,
}

/// Decrypted manifest entries keyed by (data-key digest, node id), reused
/// until that node publishes a newer manifest.
fn live_cache() -> &'static Mutex<HashMap<([u8; 32], String), CachedLive>> {
    static CACHE: OnceLock<Mutex<HashMap<([u8; 32], String), CachedLive>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `GET /api/repos/:owner/tree?path=`: logical Atrium folder view, merging the
/// newest snapshot of every node/root plus each node's live filesystem
/// manifest. Every entry carries a per-node status (`local`, `synced`,
/// `cloud`), independent of which node served the request.
pub async fn repo_tree_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(owner): Path<String>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Json<Value>> {
    if query.wants_recursive() {
        return repo_tree_all_inner(&state, &headers, &owner).await;
    }
    let owner = owner.trim().to_string();
    let key = repository_access(&state, &headers, &owner)?;
    let path = normalize_subpath(&query.path)?;
    let nodes = owner_nodes(&state, &owner)?;
    let live = load_live_manifests(&state, &owner, &key, &nodes)?;

    let committed = match committed_tree(&state, &owner, key, &path, &nodes).await {
        Ok(tree) => Some(tree),
        Err(err) if err.status == StatusCode::NOT_FOUND => None,
        Err(err) => return Err(err),
    };

    let mut entries_by_path: HashMap<String, Entry> = HashMap::new();
    if let Some(tree) = &committed {
        for entry in &tree.entries {
            entries_by_path.insert(entry.path.clone(), entry.clone());
        }
    }
    // The committed logical tree decides cloud-only presence on every node,
    // including nodes that have never snapshotted the path themselves.
    let committed_by_path = entries_by_path.clone();

    // Direct children reported by each node's live manifest.
    let mut live_direct: HashMap<String, HashMap<String, LiveEntry>> = HashMap::new();
    for (node_id, state_live) in &live {
        let mut direct: HashMap<String, LiveEntry> = HashMap::new();
        for (full_path, live_entry) in state_live.entries.iter() {
            let Some(name) = direct_child_name(&path, full_path) else {
                continue;
            };
            direct.entry(name.to_string()).or_insert_with(|| live_entry.clone());
            match entries_by_path.get(name) {
                Some(existing) if existing.kind == "dir" || live_entry.kind != "dir" => {}
                _ => {
                    entries_by_path.insert(
                        name.to_string(),
                        Entry {
                            path: name.to_string(),
                            kind: live_entry.kind.clone(),
                            size: live_entry.size,
                            mtime: None,
                            mtime_ms: if live_entry.mtime_ms > 0 {
                                Some(live_entry.mtime_ms)
                            } else {
                                None
                            },
                            copies: 0,
                        },
                    );
                }
            }
        }
        live_direct.insert(node_id.clone(), direct);
    }

    if entries_by_path.is_empty() {
        if committed.is_none() {
            return Err(ApiError::not_found(format!(
                "Nothing to show for {owner}."
            )));
        }
    }

    let mut entries: Vec<Entry> = entries_by_path.into_values().collect();
    entries.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir.cmp(&a_dir).then_with(|| a.path.cmp(&b.path))
    });

    let downloadable_paths: HashSet<&str> = committed
        .as_ref()
        .map(|tree| {
            tree.entries
                .iter()
                .filter(|entry| entry.kind == "file")
                .map(|entry| entry.path.as_str())
                .collect()
        })
        .unwrap_or_default();
    let mut out_entries = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut statuses = serde_json::Map::new();
        for node in &nodes {
            let live_entries = live.get(&node.id);
            let local = live_direct
                .get(&node.id)
                .and_then(|direct| direct.get(&entry.path));
            let node_committed = committed
                .as_ref()
                .and_then(|tree| tree.presence.get(&node.id))
                .and_then(|present| present.get(&entry.path));
            let committed_entry = node_committed.or_else(|| committed_by_path.get(&entry.path));
            let status = match (local, committed_entry) {
                // If a node has not published a live manifest yet, presence on
                // disk is unknown; do not pretend its files are cloud-only.
                (None, _) if live_entries.is_none() => continue,
                (Some(live_entry), Some(committed_entry)) => {
                    let same_kind = live_entry.kind == committed_entry.kind;
                    let same_size =
                        live_entry.kind != "file" || live_entry.size == committed_entry.size;
                    let same_mtime = live_entry.mtime_ms == 0
                        || committed_entry.mtime_ms.is_none()
                        || committed_entry.mtime_ms == Some(live_entry.mtime_ms);
                    if same_kind && same_size && same_mtime {
                        "synced"
                    } else {
                        "local"
                    }
                }
                (Some(_), None) => "local",
                (None, Some(_)) => "cloud",
                (None, None) => continue,
            };
            statuses.insert(node.id.clone(), json!(status));
        }
        let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            let downloadable = downloadable_paths.contains(entry.path.as_str());
            obj.insert("downloadable".into(), json!(downloadable));
            obj.insert("nodes".into(), Value::Object(statuses));
        }
        out_entries.push(value);
    }

    let node_views = node_views(&nodes, &live);

    Ok(Json(json!({
        "owner": owner,
        "path": path,
        "nodes": node_views,
        "entries": out_entries,
    })))
}

fn node_views(nodes: &[NodeColumn], live: &HashMap<String, LiveState>) -> Vec<Value> {
    nodes
        .iter()
        .map(|node| {
            let manifest = live.get(&node.id).map(|state_live| state_live.updated_at);
            json!({
                "id": node.id,
                "name": node.name,
                "hostname": node.hostname,
                "online": node.online,
                "last_seen": node.last_seen,
                "manifest_updated_at": manifest,
            })
        })
        .collect()
}

/// `GET /api/repos/:owner/tree/all` (or `/tree?recursive=1`): the whole logical
/// Atrium as one flat entry list, with the same per-node status metadata as
/// the folder view. The browser caches this for instant folder navigation and
/// whole-tree search. Trees above [`FULL_TREE_LIMIT`] return
/// `{"truncated": true}` with no entries so the UI can fall back to folder
/// browsing.
pub async fn repo_tree_all_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(owner): Path<String>,
) -> ApiResult<Json<Value>> {
    repo_tree_all_inner(&state, &headers, &owner).await
}

async fn repo_tree_all_inner(
    state: &AppState,
    headers: &HeaderMap,
    raw_owner: &str,
) -> ApiResult<Json<Value>> {
    let owner = raw_owner.trim().to_string();
    let key = repository_access(state, headers, &owner)?;
    let nodes = owner_nodes(state, &owner)?;
    let live = load_live_manifests(state, &owner, &key, &nodes)?;

    let committed = match committed_full_tree(state, &owner, key, &nodes).await {
        Ok(tree) => Some(tree),
        Err(err) if err.status == StatusCode::NOT_FOUND => None,
        Err(err) => return Err(err),
    };
    let node_views = node_views(&nodes, &live);
    if committed.as_ref().is_some_and(|tree| tree.truncated) {
        return Ok(Json(json!({
            "owner": owner,
            "path": "",
            "nodes": node_views,
            "entries": [],
            "truncated": true,
            "limit": FULL_TREE_LIMIT,
        })));
    }

    let mut entries_by_path: HashMap<String, Entry> = HashMap::new();
    if let Some(tree) = &committed {
        for entry in &tree.entries {
            entries_by_path.insert(entry.path.clone(), entry.clone());
        }
    }
    // Cloud-only presence is decided from the merged committed tree, before
    // live-only paths are layered on top.
    let committed_by_path = entries_by_path.clone();

    for state_live in live.values() {
        for (full_path, live_entry) in state_live.entries.iter() {
            match entries_by_path.get(full_path) {
                Some(existing) if existing.kind == "dir" || live_entry.kind != "dir" => {}
                _ => {
                    entries_by_path.insert(
                        full_path.clone(),
                        Entry {
                            path: full_path.clone(),
                            kind: live_entry.kind.clone(),
                            size: live_entry.size,
                            mtime: None,
                            mtime_ms: if live_entry.mtime_ms > 0 {
                                Some(live_entry.mtime_ms)
                            } else {
                                None
                            },
                            copies: 0,
                        },
                    );
                }
            }
        }
    }

    if entries_by_path.is_empty() {
        if committed.is_none() {
            return Err(ApiError::not_found(format!(
                "Nothing to show for {owner}."
            )));
        }
    }

    let mut entries: Vec<Entry> = entries_by_path.into_values().collect();
    entries.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir.cmp(&a_dir).then_with(|| a.path.cmp(&b.path))
    });

    let downloadable_paths: HashSet<&str> = committed
        .as_ref()
        .map(|tree| {
            tree.entries
                .iter()
                .filter(|entry| entry.kind == "file")
                .map(|entry| entry.path.as_str())
                .collect()
        })
        .unwrap_or_default();
    let mut out_entries = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut statuses = serde_json::Map::new();
        for node in &nodes {
            let live_entries = live.get(&node.id);
            let local = live_entries.and_then(|state_live| state_live.entries.get(&entry.path));
            let node_committed = committed
                .as_ref()
                .and_then(|tree| tree.presence.get(&node.id))
                .and_then(|present| present.get(&entry.path));
            let committed_entry = node_committed.or_else(|| committed_by_path.get(&entry.path));
            let status = match (local, committed_entry) {
                // If a node has not published a live manifest yet, presence on
                // disk is unknown; do not pretend its files are cloud-only.
                (None, _) if live_entries.is_none() => continue,
                (Some(live_entry), Some(committed_entry)) => {
                    let same_kind = live_entry.kind == committed_entry.kind;
                    let same_size =
                        live_entry.kind != "file" || live_entry.size == committed_entry.size;
                    let same_mtime = live_entry.mtime_ms == 0
                        || committed_entry.mtime_ms.is_none()
                        || committed_entry.mtime_ms == Some(live_entry.mtime_ms);
                    if same_kind && same_size && same_mtime {
                        "synced"
                    } else {
                        "local"
                    }
                }
                (Some(_), None) => "local",
                (None, Some(_)) => "cloud",
                (None, None) => continue,
            };
            statuses.insert(node.id.clone(), json!(status));
        }
        let mut value = serde_json::to_value(&entry).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            let downloadable = downloadable_paths.contains(entry.path.as_str());
            obj.insert("downloadable".into(), json!(downloadable));
            obj.insert("nodes".into(), Value::Object(statuses));
        }
        out_entries.push(value);
    }

    Ok(Json(json!({
        "owner": owner,
        "path": "",
        "nodes": node_views,
        "entries": out_entries,
        "truncated": false,
    })))
}

async fn committed_full_tree(
    state: &AppState,
    owner: &str,
    key: [u8; 32],
    nodes: &[NodeColumn],
) -> ApiResult<FullCommittedTree> {
    let label = owner.to_string();
    let aliases: Vec<(String, HashSet<String>)> = nodes
        .iter()
        .map(|node| {
            let mut set = HashSet::new();
            for alias in [&node.id, &node.name, &node.hostname] {
                let alias = alias.trim().to_lowercase();
                if !alias.is_empty() {
                    set.insert(alias);
                }
            }
            (node.id.clone(), set)
        })
        .collect();
    with_repo(state, owner, key, move |repo| {
        let snapshots = repo.snapshots().map_err(|err| {
            ApiError::new(
                StatusCode::BAD_GATEWAY.as_u16(),
                format!("could not list snapshots for {label}: {err:#}"),
            )
        })?;
        let mut newest = Vec::new();
        let mut seen = HashSet::new();
        for snap in snapshots {
            if seen.insert((snap.host.clone(), snap.label.clone())) {
                newest.push(snap);
            }
        }
        let mut listings: HashMap<String, Vec<Entry>> = HashMap::new();
        let mut merged: HashMap<String, Entry> = HashMap::new();
        let mut any = false;
        for snap in &newest {
            if let Ok(listing) = repo.ls_snapshot_recursive(&snap.id) {
                any = true;
                for entry in &listing {
                    merge_logical_entry(&mut merged, entry.clone());
                }
                if merged.len() > FULL_TREE_LIMIT {
                    return Ok(FullCommittedTree {
                        entries: Vec::new(),
                        presence: HashMap::new(),
                        truncated: true,
                    });
                }
                listings.insert(snap.id.clone(), listing);
            }
        }
        if !any {
            return Err(ApiError::not_found(format!(
                "Nothing to show for {label}: no snapshots yet"
            )));
        }
        let mut presence = HashMap::new();
        for (node_id, node_aliases) in &aliases {
            let mut present = HashMap::new();
            for snap in newest
                .iter()
                .filter(|snap| node_aliases.contains(&snap.host.trim().to_lowercase()))
            {
                if let Some(listing) = listings.get(&snap.id) {
                    for entry in listing {
                        merge_logical_entry(&mut present, entry.clone());
                    }
                }
            }
            presence.insert(node_id.clone(), present);
        }
        let mut entries: Vec<Entry> = merged.into_values().collect();
        entries.sort_by(|a, b| {
            let a_dir = a.kind == "dir";
            let b_dir = b.kind == "dir";
            b_dir.cmp(&a_dir).then_with(|| a.path.cmp(&b.path))
        });
        Ok(FullCommittedTree {
            entries,
            presence,
            truncated: false,
        })
    })
    .await
}

fn merge_logical_entry(map: &mut HashMap<String, Entry>, entry: Entry) {
    match map.get(&entry.path) {
        Some(existing) if existing.kind == "dir" || entry.kind != "dir" => {}
        _ => {
            map.insert(entry.path.clone(), entry);
        }
    }
}

fn owner_nodes(state: &AppState, owner: &str) -> ApiResult<Vec<NodeColumn>> {
    let nodes = crate::nodes::load_nodes_checked(state)?;
    let now = now_secs();
    let mut out = Vec::new();
    for (id, node) in nodes {
        let node_owner = node["desired"]["owner"]
            .as_str()
            .unwrap_or("")
            .trim();
        let matches_owner = node_owner == owner || (node_owner.is_empty() && owner == "default");
        if !matches_owner {
            continue;
        }
        let hostname = node["hostname"].as_str().unwrap_or("").to_string();
        let name = node["name"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or(&id)
            .to_string();
        let last_seen = node["last_seen"].as_f64().unwrap_or(0.0);
        out.push(NodeColumn {
            id,
            name,
            hostname,
            online: now - last_seen < 30.0,
            last_seen,
        });
    }
    Ok(out)
}

fn load_live_manifests(
    state: &AppState,
    owner: &str,
    key: &[u8; 32],
    nodes: &[NodeColumn],
) -> ApiResult<HashMap<String, LiveState>> {
    let allowed: HashSet<&str> = nodes.iter().map(|node| node.id.as_str()).collect();
    let rows = state
        .db
        .query(
            "SELECT node_id, owner, updated_at, payload FROM node_manifests WHERE owner = ?1",
            &[json!(owner)],
        )
        .map_err(|e| ApiError::new(503, format!("mesh database unavailable: {e}")))?;
    let key_digest: [u8; 32] = Sha256::digest(key).into();
    let mut out = HashMap::new();
    for row in rows {
        let node_id = row_str(&row, "node_id");
        if !allowed.contains(node_id.as_str()) {
            continue;
        }
        let manifest_owner = row_str(&row, "owner");
        let updated_at = row_f64(&row, "updated_at");
        {
            let cache = live_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(&(key_digest, node_id.clone())) {
                if hit.updated_at == updated_at && hit.owner == manifest_owner {
                    out.insert(
                        node_id,
                        LiveState {
                            updated_at,
                            entries: Arc::clone(&hit.entries),
                        },
                    );
                    continue;
                }
            }
        }
        let payload = row_str(&row, "payload");
        let Ok(blob) = atrium_core::crypto::unb64(&payload) else {
            eprintln!("warning: live manifest for {node_id}: invalid base64");
            continue;
        };
        let plain = match atrium_core::crypto::open_live_manifest(
            key,
            &manifest_owner,
            &node_id,
            &blob,
        ) {
            Ok(plain) => plain,
            Err(err) => {
                eprintln!("warning: live manifest for {node_id}: {err:#}");
                continue;
            }
        };
        let manifest = match serde_json::from_slice::<LiveManifest>(&plain) {
            Ok(manifest) => manifest,
            Err(err) => {
                eprintln!("warning: live manifest for {node_id}: invalid JSON: {err}");
                continue;
            }
        };
        let entries: Arc<HashMap<String, LiveEntry>> = Arc::new(
            manifest
                .entries
                .into_iter()
                .map(|entry| (entry.path.clone(), entry))
                .collect(),
        );
        {
            let mut cache = live_cache().lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(
                (key_digest, node_id.clone()),
                CachedLive {
                    updated_at,
                    owner: manifest_owner,
                    entries: Arc::clone(&entries),
                },
            );
        }
        out.insert(
            node_id,
            LiveState {
                updated_at,
                entries,
            },
        );
    }
    Ok(out)
}

async fn committed_tree(
    state: &AppState,
    owner: &str,
    key: [u8; 32],
    path: &str,
    nodes: &[NodeColumn],
) -> ApiResult<CommittedTree> {
    let label = owner.to_string();
    let target = path.to_string();
    let aliases: Vec<(String, HashSet<String>)> = nodes
        .iter()
        .map(|node| {
            let mut set = HashSet::new();
            for alias in [&node.id, &node.name, &node.hostname] {
                let alias = alias.trim().to_lowercase();
                if !alias.is_empty() {
                    set.insert(alias);
                }
            }
            (node.id.clone(), set)
        })
        .collect();
    with_repo(state, owner, key, move |repo| {
        let entries = repo.logical_ls(&target).map_err(|err| {
            ApiError::not_found(format!("Nothing to show for {label}: {err:#}"))
        })?;
        let snapshots = repo.snapshots().map_err(|err| {
            ApiError::new(
                StatusCode::BAD_GATEWAY.as_u16(),
                format!("could not list snapshots for {label}: {err:#}"),
            )
        })?;
        let mut newest = Vec::new();
        let mut seen = HashSet::new();
        for snap in snapshots {
            if seen.insert((snap.host.clone(), snap.label.clone())) {
                newest.push(snap);
            }
        }
        let mut presence = HashMap::new();
        for (node_id, aliases) in &aliases {
            let mut present = HashMap::new();
            for snap in newest
                .iter()
                .filter(|snap| aliases.contains(&snap.host.trim().to_lowercase()))
            {
                if let Ok(listing) = repo.ls_snapshot(&snap.id, &target) {
                    for entry in listing {
                        if entry.path.contains(['/', '\\']) {
                            continue;
                        }
                        present.entry(entry.path.clone()).or_insert(entry);
                    }
                }
            }
            presence.insert(node_id.clone(), present);
        }
        Ok(CommittedTree {
            entries,
            presence,
        })
    })
    .await
}

fn direct_child_name<'a>(parent: &str, full: &'a str) -> Option<&'a str> {
    if parent.is_empty() {
        if full.is_empty() || full.contains('/') {
            None
        } else {
            Some(full)
        }
    } else {
        let prefix = format!("{parent}/");
        let rest = full.strip_prefix(&prefix)?;
        if rest.is_empty() || rest.contains('/') {
            None
        } else {
            Some(rest)
        }
    }
}

/// `POST /api/repos/:owner/tree/upload?path=`: upload one file into the
/// owner's repository as cloud-only snapshot content. The request body is the
/// raw file bytes (bounded by [`MAX_UPLOAD_BYTES`]). The file appears in the
/// logical Atrium immediately and is downloadable without a node.
pub async fn repo_tree_upload_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(owner): Path<String>,
    Query(query): Query<PathQuery>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Value>> {
    let owner = owner.trim().to_string();
    let key = repository_upload_access(&state, &headers, &owner)?;
    let path = atrium_backend::normalize_upload_path(&query.path)
        .map_err(|err| ApiError::bad_request(format!("{err:#}")))?;
    if body.len() > MAX_UPLOAD_BYTES {
        return Err(ApiError::new(
            413,
            format!(
                "Upload is too large (maximum {} MiB).",
                MAX_UPLOAD_BYTES / (1024 * 1024)
            ),
        ));
    }
    let size = body.len();
    let label = owner.clone();
    let upload_path = path.clone();
    let outcome = with_upload_repo(&state, &owner, key, move |repo| {
        repo.upload_portal_file(&upload_path, &body)
            .map_err(|err| match err {
                UploadError::InvalidPath(message) => ApiError::bad_request(message),
                UploadError::Conflict(message) => ApiError::conflict(message),
                UploadError::Other(err) => ApiError::new(
                    StatusCode::BAD_GATEWAY.as_u16(),
                    format!("could not store the upload for {label}: {err:#}"),
                ),
            })
    })
    .await?;
    Ok(Json(json!({
        "owner": owner,
        "path": path,
        "size": size,
        "replaced": outcome.replaced,
        "snapshot": outcome.snapshot,
    })))
}

/// `GET /api/repos/:owner/tree/file?path=`: download a file from the logical
/// Atrium (the newest snapshot that contains it).
pub async fn repo_tree_file_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(owner): Path<String>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Response> {
    let owner = owner.trim().to_string();
    let key = repository_access(&state, &headers, &owner)?;
    let path = normalize_subpath(&query.path)?;
    if path.is_empty() {
        return Err(ApiError::not_found("Choose a file to download."));
    }
    let filename = download_filename(&path);
    let target = path.clone();
    let bytes = with_repo(&state, &owner, key, move |repo| {
        repo.logical_read(&target)
            .map_err(|err| ApiError::not_found(format!("No such file: {err:#}")))
    })
    .await?;
    Ok(attachment_response(bytes, &filename))
}

fn attachment_response(bytes: Vec<u8>, filename: &str) -> Response {
    let length = bytes.len();
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// `GET /api/repos/:owner/snapshots/:snapshot/file?path=`: download one file.
///
/// The response is a plain attachment, so the browser can use an `<a href>`
/// and the session cookie authenticates it.
pub async fn repo_file_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((owner, snapshot)): Path<(String, String)>,
    Query(query): Query<PathQuery>,
) -> ApiResult<Response> {
    let owner = owner.trim().to_string();
    let key = repository_access(&state, &headers, &owner)?;
    check_snapshot(&snapshot)?;
    let path = normalize_subpath(&query.path)?;
    if path.is_empty() {
        return Err(ApiError::not_found(
            "Choose a file inside the snapshot to download.",
        ));
    }
    let filename = download_filename(&path);
    let target = snapshot_spec(&snapshot, &path);
    let bytes = with_repo(&state, &owner, key, move |repo| {
        // Directories and missing paths both fail here; the browser only offers
        // download links for entries it saw as files.
        repo.read(&target)
            .map_err(|err| ApiError::not_found(format!("No such file in snapshot: {err:#}")))
    })
    .await?;

    Ok(attachment_response(bytes, &filename))
}

/// Coordinator's repository catalog (a bare JSON array).
async fn catalog(state: &AppState) -> ApiResult<Vec<Value>> {
    let value = crate::storage::coord_request(state, reqwest::Method::GET, "/api/repos", None)
        .await
        .map_err(|err| {
            ApiError::new(
                StatusCode::BAD_GATEWAY.as_u16(),
                format!(
                    "coordinator at {} is unreachable: {err}",
                    state.coordinator_url
                ),
            )
        })?;
    value.as_array().cloned().ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_GATEWAY.as_u16(),
            "coordinator returned an unexpected repository catalog",
        )
    })
}

/// Confirm `owner` has backups before trying to open them, so "nothing backed up
/// yet" is a 404 rather than a backend error.
async fn repo_exists(state: &AppState, owner: &str) -> ApiResult<()> {
    let repo_id = atrium_core::repo_id(owner);
    if catalog(state)
        .await?
        .iter()
        .any(|repo| repo["id"].as_str() == Some(repo_id.as_str()))
    {
        return Ok(());
    }
    Err(ApiError::not_found(format!(
        "Nothing has been backed up yet for {owner}."
    )))
}

/// Require a logged-in user, check they may read `owner`, and take the unlocked
/// data key from the session.
fn repository_access(state: &AppState, headers: &HeaderMap, owner: &str) -> ApiResult<[u8; 32]> {
    repository_auth(
        state,
        headers,
        owner,
        "You can only browse your own snapshot history.",
        "Unlock encryption in Preferences to browse snapshot history.",
    )
}

/// Same access rules as browsing: owners and administrators only, with an
/// unlocked session key. The key stays server-side; the browser only uploads
/// file bytes and never sees it.
fn repository_upload_access(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
) -> ApiResult<[u8; 32]> {
    repository_auth(
        state,
        headers,
        owner,
        "You can only upload files to your own Atrium.",
        "Unlock encryption in Preferences to upload files.",
    )
}

fn repository_auth(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    forbidden: &str,
    locked: &str,
) -> ApiResult<[u8; 32]> {
    let user = require_user(state, headers)?;
    if user.role != "admin" && user.username != owner {
        return Err(ApiError::forbidden(forbidden));
    }
    if state.zero_trust {
        return Err(ApiError::forbidden(
            "File browsing and uploads are decrypted on Atrium clients only; this server never handles data keys or plaintext.",
        ));
    }
    session_key(state, headers).ok_or_else(|| ApiError::new(StatusCode::LOCKED.as_u16(), locked))
}

/// Identity of an open repository handle. Including a digest of the data key
/// means a rotated/locked key can never read a handle unlocked with the old
/// one, and the coordinator URL keeps separate meshes/tests apart.
type RepoKey = (String, String, [u8; 32]);

struct CachedRepo {
    repo: Arc<Repo>,
    /// Snapshot ids at the time the handle was opened; a mismatch means a
    /// backup or prune happened and the in-memory index must be reloaded.
    signature: String,
    last_used: Instant,
}

const REPO_IDLE: Duration = Duration::from_secs(30 * 60);
const REPO_CACHE_MAX: usize = 8;

fn repo_cache() -> &'static Mutex<HashMap<RepoKey, CachedRepo>> {
    static CACHE: OnceLock<Mutex<HashMap<RepoKey, CachedRepo>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn repo_key(coordinator_url: &str, owner: &str, key: &[u8; 32]) -> RepoKey {
    let digest: [u8; 32] = Sha256::digest(key).into();
    (
        coordinator_url.trim_end_matches('/').to_string(),
        atrium_core::repo_id(owner),
        digest,
    )
}

fn snapshot_signature(snapshots: &[atrium_backend::SnapshotInfo]) -> String {
    snapshots
        .iter()
        .map(|snap| format!("{}:{}", snap.id, snap.time))
        .collect::<Vec<_>>()
        .join("|")
}

fn cached_handle(key: &RepoKey) -> Option<(Arc<Repo>, String)> {
    let mut map = repo_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, entry| entry.last_used.elapsed() < REPO_IDLE);
    map.get_mut(key).map(|entry| {
        entry.last_used = Instant::now();
        (Arc::clone(&entry.repo), entry.signature.clone())
    })
}

fn store_handle(key: RepoKey, repo: Arc<Repo>, signature: String) {
    let mut map = repo_cache().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= REPO_CACHE_MAX {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(
        key,
        CachedRepo {
            repo,
            signature,
            last_used: Instant::now(),
        },
    );
}

/// Drop cached handles for `owner` on this node, e.g. when the user locks the
/// key or signs out. Other owners/nodes are unaffected.
pub fn forget_owner(coordinator_url: &str, owner: &str) {
    let coord = coordinator_url.trim_end_matches('/');
    let repo_id = atrium_core::repo_id(owner);
    let mut map = repo_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|(c, id, _), _| !(c == coord && id == &repo_id));
}

/// Return an open handle, reusing the cached one when its snapshot list has
/// not changed and reopening (reloading the index) once it has.
fn acquire_repo(
    key: RepoKey,
    cached: Option<(Arc<Repo>, String)>,
    config: FleetConfig,
    password: &str,
) -> anyhow::Result<Arc<Repo>> {
    if let Some((repo, signature)) = cached {
        if let Ok(snapshots) = repo.snapshots() {
            if snapshot_signature(&snapshots) == signature {
                return Ok(repo);
            }
        }
    }
    let repo = Arc::new(Repo::open_fleet(config, password)?);
    let snapshots = repo.snapshots()?;
    let signature = snapshot_signature(&snapshots);
    store_handle(key, Arc::clone(&repo), signature);
    Ok(repo)
}

/// Run `f` against `owner`'s repository, reusing a cached open handle.
///
/// Opening reads the repository index and the fleet backend is blocking
/// (`ureq`), so the whole thing runs on the blocking pool.
async fn with_repo<T, F>(state: &AppState, owner: &str, key: [u8; 32], f: F) -> ApiResult<T>
where
    F: FnOnce(&Repo) -> ApiResult<T> + Send + 'static,
    T: Send + 'static,
{
    let cache_key = repo_key(&state.coordinator_url, owner, &key);
    let cached = cached_handle(&cache_key);
    if cached.is_none() {
        repo_exists(state, owner).await?;
    }
    let config = FleetConfig::new(
        atrium_core::repo_id(owner),
        state.coordinator_url.clone(),
        owner.to_string(),
    );
    let password = atrium_core::crypto::repo_password(&key, owner);
    let label = owner.to_string();
    tokio::task::spawn_blocking(move || {
        let repo = match acquire_repo(cache_key.clone(), cached, config.clone(), &password) {
            Ok(repo) => repo,
            Err(err) if atrium_backend::is_wrong_password_error(&err) => {
                eprintln!(
                    "warning: repository for {label} is encrypted with an old data key; resetting it"
                );
                let fresh = Arc::new(Repo::reset_fleet(config, &password).map_err(|err| {
                    ApiError::new(
                        StatusCode::BAD_GATEWAY.as_u16(),
                        format!("could not reset the repository for {label}: {err:#}"),
                    )
                })?);
                store_handle(cache_key, Arc::clone(&fresh), String::new());
                fresh
            }
            Err(err) => {
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY.as_u16(),
                    format!("could not open the repository for {label}: {err:#}"),
                ));
            }
        };
        f(&repo)
    })
    .await
    .map_err(|err| ApiError::internal(format!("repository task failed: {err}")))?
}

/// Like [`with_repo`], but creates the owner's repository when it does not
/// exist yet so a portal upload can be the first thing in an empty backup.
async fn with_upload_repo<T, F>(state: &AppState, owner: &str, key: [u8; 32], f: F) -> ApiResult<T>
where
    F: FnOnce(&Repo) -> ApiResult<T> + Send + 'static,
    T: Send + 'static,
{
    let cache_key = repo_key(&state.coordinator_url, owner, &key);
    let cached = cached_handle(&cache_key);
    let create = if cached.is_none() {
        match repo_exists(state, owner).await {
            Ok(()) => false,
            Err(err) if err.status == StatusCode::NOT_FOUND => true,
            Err(err) => return Err(err),
        }
    } else {
        false
    };
    let config = FleetConfig::new(
        atrium_core::repo_id(owner),
        state.coordinator_url.clone(),
        owner.to_string(),
    );
    let password = atrium_core::crypto::repo_password(&key, owner);
    let label = owner.to_string();
    tokio::task::spawn_blocking(move || {
        let repo = acquire_repo_or_init(cache_key, cached, config, &password, create).map_err(
            |err| {
                ApiError::new(
                    StatusCode::BAD_GATEWAY.as_u16(),
                    format!("could not open the repository for {label}: {err:#}"),
                )
            },
        )?;
        f(&repo)
    })
    .await
    .map_err(|err| ApiError::internal(format!("repository task failed: {err}")))?
}

fn acquire_repo_or_init(
    key: RepoKey,
    cached: Option<(Arc<Repo>, String)>,
    config: FleetConfig,
    password: &str,
    create: bool,
) -> anyhow::Result<Arc<Repo>> {
    if let Some((repo, signature)) = cached {
        if let Ok(snapshots) = repo.snapshots() {
            if snapshot_signature(&snapshots) == signature {
                return Ok(repo);
            }
        }
    }
    let repo = if create {
        match Repo::init_fleet(config.clone(), password) {
            Ok(repo) => repo,
            // Another process may have created the repository in the meantime.
            Err(_) => match Repo::open_fleet(config.clone(), password) {
                Ok(repo) => repo,
                Err(err) if atrium_backend::is_wrong_password_error(&err) => {
                    Repo::reset_fleet(config, password)?
                }
                Err(err) => return Err(err),
            },
        }
    } else {
        match Repo::open_fleet(config.clone(), password) {
            Ok(repo) => repo,
            Err(err) if atrium_backend::is_wrong_password_error(&err) => {
                Repo::reset_fleet(config, password)?
            }
            Err(err) => return Err(err),
        }
    };
    let repo = Arc::new(repo);
    let snapshots = repo.snapshots()?;
    let signature = snapshot_signature(&snapshots);
    store_handle(key, Arc::clone(&repo), signature);
    Ok(repo)
}

/// A snapshot reference is `latest` or an id. Reject separators and colons so it
/// cannot smuggle extra path components into the `snapshot:path` spec.
fn check_snapshot(snapshot: &str) -> ApiResult<()> {
    let value = snapshot.trim();
    let valid = !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains(':')
        && !value.contains('/')
        && !value.contains('\\')
        && !value.chars().any(char::is_control);
    if valid {
        Ok(())
    } else {
        Err(ApiError::bad_request("Invalid snapshot reference."))
    }
}

/// `snapshot`, or `snapshot:path` when a path is given.
fn snapshot_spec(snapshot: &str, path: &str) -> String {
    if path.is_empty() {
        snapshot.trim().to_string()
    } else {
        format!("{}:{}", snapshot.trim(), path)
    }
}

/// Validate a path inside a snapshot.
///
/// The path never touches the local filesystem, but absolute paths, `..`
/// segments, drive letters and NUL bytes are rejected anyway: they are never
/// legitimate in a snapshot and would be the shape of an escape attempt.
pub fn valid_snapshot_path(raw: &str) -> bool {
    if raw.contains('\0') {
        return false;
    }
    let path = raw.trim();
    if path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() > 1 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    path.split(['/', '\\']).all(|segment| segment != "..")
}

/// Validate and normalize a query path (trim, drop trailing separators).
fn normalize_subpath(raw: &str) -> ApiResult<String> {
    if !valid_snapshot_path(raw) {
        return Err(ApiError::bad_request(
            "Path must be relative to the snapshot and must not contain '..'.",
        ));
    }
    Ok(raw.trim().trim_end_matches(['/', '\\']).to_string())
}

/// Direct children of a listing: `rustic_core` streams the whole subtree, so
/// anything with a separator is deeper than the folder we are showing.
fn direct_children(entries: Vec<Entry>) -> Vec<Entry> {
    let mut children: Vec<Entry> = entries
        .into_iter()
        .filter(|entry| !entry.path.contains(['/', '\\']))
        .collect();
    children.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir.cmp(&a_dir).then_with(|| a.path.cmp(&b.path))
    });
    children
}

/// Name for `Content-Disposition: attachment`: the last path segment, reduced to
/// characters that are always safe in a header value.
fn download_filename(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path).trim();
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.trim_matches(['.', '_', ' ']).is_empty() {
        "download".to_string()
    } else {
        clean
    }
}
