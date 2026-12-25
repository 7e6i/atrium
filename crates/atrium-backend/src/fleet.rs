//! `rustic_core` backend that spreads repository objects across Atrium storage
//! nodes and records placement with the coordinator.
//!
//! Reads try recorded holders first, then any online node, so losing a node
//! degrades latency rather than availability. Writes go to nodes in
//! location-diverse order and are recorded only after they succeed. Listings
//! union every node, because prune must see the complete repository.
//!
//! Everything here is blocking on purpose: `rustic_core` calls backend methods
//! from its own worker threads, and `ureq` keeps the async runtime out of the
//! storage engine.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use atrium_core::{NodeInfo, Placement, RecordObject, RemoveObject, RepoObject};
use bytes::Bytes;
use rustic_core::{
    BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult, WriteBackend,
};
use serde::de::DeserializeOwned;
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct FleetConfig {
    /// Repository id; also the path segment nodes use.
    pub repo: String,
    /// Coordinator base URL, e.g. `http://127.0.0.1:7362`.
    pub coordinator_url: String,
    /// Owner recorded in the repository catalog (quota attribution).
    pub owner: String,
    /// How many nodes should hold each object.
    pub replication: usize,
    pub timeout: Duration,
}

impl FleetConfig {
    pub fn new(
        repo: impl Into<String>,
        coordinator_url: impl Into<String>,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            repo: repo.into(),
            coordinator_url: coordinator_url.into(),
            owner: owner.into(),
            replication: 3,
            timeout: Duration::from_secs(30),
        }
    }
}

struct CachedNodes {
    at: Option<Instant>,
    nodes: Vec<NodeInfo>,
}

/// Process-wide cache of immutable encrypted repository objects (metadata
/// files and small pack ranges such as tree blobs). Keys include coordinator,
/// repo and object identity; objects are content-addressed and ciphertext, so
/// surviving lock/unlock only avoids network round-trips, not encryption.
struct ObjectCache {
    map: HashMap<String, Bytes>,
    bytes: usize,
}

const OBJECT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

fn object_cache() -> &'static Mutex<ObjectCache> {
    static CACHE: OnceLock<Mutex<ObjectCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ObjectCache {
            map: HashMap::new(),
            bytes: 0,
        })
    })
}

fn cache_get(key: &str) -> Option<Bytes> {
    object_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .get(key)
        .cloned()
}

fn cache_put(key: String, bytes: Bytes) {
    if bytes.len() > OBJECT_CACHE_MAX_BYTES / 4 {
        return;
    }
    let mut cache = object_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.bytes + bytes.len() > OBJECT_CACHE_MAX_BYTES {
        cache.map.clear();
        cache.bytes = 0;
    }
    cache.bytes += bytes.len();
    cache.map.insert(key, bytes);
}

pub struct FleetBackend {
    cfg: FleetConfig,
    agent: ureq::Agent,
    nodes: RwLock<CachedNodes>,
    /// Coordinator-recorded object ids per kind. Storage directories can keep
    /// orphaned files from an old encryption key; listings must not treat
    /// those as part of the current repository.
    recorded: RwLock<Option<CachedRecorded>>,
}

struct CachedRecorded {
    at: Instant,
    by_kind: HashMap<String, HashSet<String>>,
}

impl std::fmt::Debug for FleetBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetBackend")
            .field("repo", &self.cfg.repo)
            .finish()
    }
}

impl FleetBackend {
    pub fn new(cfg: FleetConfig) -> Self {
        let agent = ureq::AgentBuilder::new().timeout(cfg.timeout).build();
        Self {
            cfg,
            agent,
            nodes: RwLock::new(CachedNodes {
                at: None,
                nodes: Vec::new(),
            }),
            recorded: RwLock::new(None),
        }
    }

    pub fn repo(&self) -> &str {
        &self.cfg.repo
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.cfg.coordinator_url.trim_end_matches('/'), path)
    }

    fn node_url(node: &NodeInfo, repo: &str, tpe: FileType, id: Option<&Id>) -> String {
        let base = format!("{}/repos/{repo}", node.url.trim_end_matches('/'));
        match (tpe, id) {
            (FileType::Config, _) => format!("{base}/config"),
            (_, Some(id)) => format!("{base}/{}/{}", tpe.dirname(), Self::id_hex(id)),
            (_, None) => format!("{base}/{}/", tpe.dirname()),
        }
    }

    fn coord_get<T: DeserializeOwned>(&self, path: &str) -> RusticResult<T> {
        match self.agent.get(&self.url(path)).call() {
            Ok(resp) => resp
                .into_json::<T>()
                .map_err(|e| backend_err(format!("GET {path}: {e}"))),
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                Err(backend_err(format!("GET {path}: {code}: {body}")))
            }
            Err(e) => Err(backend_err(format!("GET {path}: {e}"))),
        }
    }

    fn id_hex(id: &Id) -> String {
        id.to_hex().as_str().to_string()
    }

    fn object_id(tpe: FileType, id: &Id) -> String {
        if tpe == FileType::Config {
            "config".to_string()
        } else {
            Self::id_hex(id)
        }
    }

    fn coord_post<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> RusticResult<T> {
        match self.agent.post(&self.url(path)).send_json(body) {
            Ok(resp) => resp
                .into_json::<T>()
                .map_err(|e| backend_err(format!("POST {path}: {e}"))),
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                Err(backend_err(format!("POST {path}: {code}: {body}")))
            }
            Err(e) => Err(backend_err(format!("POST {path}: {e}"))),
        }
    }

    /// Online nodes, cached for a few seconds. Every write and listing needs
    /// this, and node churn is much slower than a backup run.
    pub fn nodes(&self) -> RusticResult<Vec<NodeInfo>> {
        {
            let cache = self.nodes.read().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = cache.at {
                if at.elapsed() < Duration::from_secs(5) {
                    return Ok(cache.nodes.clone());
                }
            }
        }
        let mut nodes: Vec<NodeInfo> =
            self.coord_get(&format!("/api/repos/{}/nodes", self.cfg.repo))?;
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        let mut cache = self.nodes.write().unwrap_or_else(|e| e.into_inner());
        cache.at = Some(Instant::now());
        cache.nodes = nodes.clone();
        Ok(nodes)
    }

    fn placement(&self, tpe: FileType, id: &Id, size: u64) -> RusticResult<Placement> {
        self.coord_post(
            &format!("/api/repos/{}/placement", self.cfg.repo),
            &serde_json::json!({
                "kind": tpe.dirname(),
                "id": Self::object_id(tpe, id),
                "size": size,
            }),
        )
    }

    fn record(&self, tpe: FileType, id: &Id, size: u64, nodes: &[String]) -> RusticResult<()> {
        let _: RepoObject = self.coord_post(
            &format!("/api/repos/{}/objects", self.cfg.repo),
            &RecordObject {
                kind: tpe.dirname().to_string(),
                id: Self::object_id(tpe, id),
                size,
                nodes: nodes.to_vec(),
            },
        )?;
        self.invalidate_recorded();
        Ok(())
    }

    fn unrecord(&self, tpe: FileType, id: &Id, nodes: &[String]) -> RusticResult<()> {
        let _: serde_json::Value = self.coord_post(
            &format!("/api/repos/{}/objects/remove", self.cfg.repo),
            &RemoveObject {
                kind: tpe.dirname().to_string(),
                id: Self::object_id(tpe, id),
                nodes: nodes.to_vec(),
            },
        )?;
        self.invalidate_recorded();
        Ok(())
    }

    fn recorded_ids(&self, tpe: FileType) -> RusticResult<HashSet<String>> {
        let kind = tpe.dirname().to_string();
        {
            let cache = self.recorded.read().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.as_ref() {
                if cached.at.elapsed() < Duration::from_secs(5) {
                    if let Some(ids) = cached.by_kind.get(&kind) {
                        return Ok(ids.clone());
                    }
                }
            }
        }
        let objects: Vec<RepoObject> =
            self.coord_get(&format!("/api/repos/{}/objects", self.cfg.repo))?;
        let mut by_kind: HashMap<String, HashSet<String>> = HashMap::new();
        for object in objects {
            by_kind.entry(object.kind).or_default().insert(object.id);
        }
        let ids = by_kind.get(&kind).cloned().unwrap_or_default();
        let mut cache = self.recorded.write().unwrap_or_else(|e| e.into_inner());
        *cache = Some(CachedRecorded {
            at: Instant::now(),
            by_kind,
        });
        Ok(ids)
    }

    fn invalidate_recorded(&self) {
        *self.recorded.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Recorded copies of every pack (`data` object) in this repository,
    /// keyed by pack id. Used by the explorer's per-entry copy marker.
    pub fn pack_copy_counts(&self) -> RusticResult<HashMap<String, u32>> {
        let objects: Vec<RepoObject> =
            self.coord_get(&format!("/api/repos/{}/objects", self.cfg.repo))?;
        let mut counts = HashMap::new();
        for object in objects {
            if object.kind == "data" {
                counts.insert(object.id, object.nodes.len().min(u32::MAX as usize) as u32);
            }
        }
        Ok(counts)
    }

    /// Delete the whole repository from every online storage node and clear
    /// its coordinator placement/catalog records. Used only when an old
    /// repository is encrypted with a data key that no longer exists.
    pub fn purge_repository(&self) -> RusticResult<()> {
        // Drop any ciphertext cached for the old repository before deleting it;
        // otherwise a fresh repository with the same id could read stale config.
        let prefix = format!(
            "{}|{}|",
            self.cfg.coordinator_url.trim_end_matches('/'),
            self.cfg.repo
        );
        {
            let mut cache = object_cache().lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = 0usize;
            cache.map.retain(|key, value| {
                if key.starts_with(&prefix) {
                    removed += value.len();
                    false
                } else {
                    true
                }
            });
            cache.bytes = cache.bytes.saturating_sub(removed);
        }
        self.invalidate_recorded();
        let nodes = self.nodes().unwrap_or_default();
        for node in &nodes {
            let url = format!(
                "{}/repos/{}",
                node.url.trim_end_matches('/'),
                self.cfg.repo
            );
            let _ = self.agent.delete(&url).call();
        }
        let url = self.url(&format!("/api/repos/{}", self.cfg.repo));
        match self.agent.delete(&url).call() {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(404, _)) => Ok(()),
            Err(err) => Err(backend_err(format!("clear repository catalog: {err}"))),
        }
    }

    fn holder_ids(&self, tpe: FileType, id: &Id) -> Vec<String> {
        self.placement(tpe, id, 0)
            .map(|p| p.holders.into_iter().map(|n| n.id).collect())
            .unwrap_or_default()
    }

    /// Acquire the repository prune lease. Returns `Err` if another holder has
    /// it. Backups do not need this; prune does.
    pub fn acquire_lease(&self, holder: &str, ttl: Duration) -> RusticResult<()> {
        let _: serde_json::Value = self.coord_post(
            &format!("/api/repos/{}/lease", self.cfg.repo),
            &serde_json::json!({ "holder": holder, "ttl": ttl.as_secs_f64() }),
        )?;
        Ok(())
    }

    pub fn release_lease(&self, holder: &str) -> RusticResult<()> {
        let url = self.url(&format!(
            "/api/repos/{}/lease?holder={}",
            self.cfg.repo, holder
        ));
        self.agent
            .delete(&url)
            .call()
            .map_err(|e| backend_err(format!("release lease: {e}")))?;
        Ok(())
    }

    /// Target nodes that should receive a new copy: recorded holders are kept,
    /// and enough location-diverse targets are returned to reach the
    /// replication factor.
    fn write_targets(
        &self,
        tpe: FileType,
        id: &Id,
        size: u64,
    ) -> RusticResult<(Vec<String>, Vec<NodeInfo>, usize)> {
        let placement = self.placement(tpe, id, size)?;
        let target_replication = if placement.replication > 0 {
            placement.replication.min(self.cfg.replication)
        } else {
            self.cfg.replication
        }
        .max(1);
        let holders: Vec<String> = placement.holders.iter().map(|n| n.id.clone()).collect();
        let have: HashSet<String> = holders.iter().cloned().collect();
        let nodes = self.nodes()?;
        let by_id: HashMap<String, NodeInfo> =
            nodes.into_iter().map(|n| (n.id.clone(), n)).collect();

        // Existing holders first (so we don't copy onto a node that already has
        // it), then the coordinator's location-diverse targets.
        let mut ordered: Vec<NodeInfo> = holders
            .iter()
            .filter_map(|id| by_id.get(id).cloned())
            .collect();
        for target in placement.targets {
            if let Some(node) = by_id.get(&target.id) {
                ordered.push(node.clone());
            }
        }
        let mut targets = Vec::new();
        let mut seen = HashSet::new();
        for node in ordered {
            if holders.len() + targets.len() >= target_replication {
                break;
            }
            if have.contains(&node.id) || !seen.insert(node.id.clone()) {
                continue;
            }
            targets.push(node);
        }
        Ok((holders, targets, target_replication))
    }
}

impl ReadBackend for FleetBackend {
    fn location(&self) -> String {
        format!("fleet:{}", self.cfg.repo)
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.nodes()
            .ok()
            .and_then(|nodes| nodes.into_iter().next())
            .map(|node| Self::node_url(&node, &self.cfg.repo, tpe, Some(id)))
            .unwrap_or_default()
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        let nodes = self.nodes()?;
        if nodes.is_empty() {
            return Err(backend_err("no storage nodes are online"));
        }
        if tpe == FileType::Config {
            for node in &nodes {
                let url = Self::node_url(node, &self.cfg.repo, tpe, None);
                if let Ok(resp) = self.agent.head(&url).call() {
                    if resp.status() == 200 {
                        return Ok(vec![(Id::default(), 0)]);
                    }
                }
            }
            return Ok(Vec::new());
        }

        let mut objects: BTreeMap<Id, u32> = BTreeMap::new();
        let mut answered = 0usize;
        for node in &nodes {
            let url = Self::node_url(node, &self.cfg.repo, tpe, None);
            let resp = self
                .agent
                .get(&url)
                .set("Accept", "application/vnd.x.restic.rest.v2")
                .call();
            let Ok(resp) = resp else { continue };
            if resp.status() != 200 {
                continue;
            }
            let list: Option<Vec<ListEntry>> = resp.into_json().ok();
            answered += 1;
            for entry in list.unwrap_or_default() {
                if let Ok(id) = entry.name.parse::<Id>() {
                    let size = u32::try_from(entry.size).unwrap_or(u32::MAX);
                    let slot = objects.entry(id).or_insert(size);
                    *slot = (*slot).max(size);
                }
            }
        }
        if answered == 0 {
            return Err(backend_err("no storage node answered a listing"));
        }
        // A node that was offline during a repository reset can still have
        // files from the old key. Only expose objects the coordinator records
        // for the current repository; otherwise rustic would try to decrypt
        // stale snapshots/indexes with the new key.
        let recorded = self.recorded_ids(tpe)?;
        objects.retain(|id, _| recorded.contains(id.to_hex().as_str()));
        Ok(objects.into_iter().collect())
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        let key = format!(
            "{}|{}|{}|{}",
            self.cfg.coordinator_url.trim_end_matches('/'),
            self.cfg.repo,
            tpe.dirname(),
            Self::object_id(tpe, id)
        );
        if let Some(hit) = cache_get(&key) {
            return Ok(hit);
        }
        let mut nodes = self.nodes()?;
        let holders = self.holder_ids(tpe, id);
        // Recorded holders first; then everyone else.
        nodes.sort_by_key(|n| {
            let held = holders.iter().position(|h| *h == n.id);
            (held.is_none(), held.unwrap_or(usize::MAX))
        });
        let mut last_error = None;
        for node in &nodes {
            let url = Self::node_url(node, &self.cfg.repo, tpe, Some(id));
            match self.agent.get(&url).call() {
                Ok(resp) if resp.status() == 200 => {
                    let mut buf = Vec::new();
                    resp.into_reader()
                        .read_to_end(&mut buf)
                        .map_err(|e| backend_err(format!("read {}: {e}", node.id)))?;
                    let bytes = Bytes::from(buf);
                    if bytes.len() <= 2 * 1024 * 1024 {
                        cache_put(key.clone(), bytes.clone());
                    }
                    return Ok(bytes);
                }
                Ok(resp) => last_error = Some(format!("{} answered {}", node.id, resp.status())),
                Err(err) => last_error = Some(format!("{} unreachable: {err}", node.id)),
            }
        }
        Err(backend_err(format!(
            "{} {} not found on any node ({})",
            tpe.dirname(),
            id,
            last_error.unwrap_or_else(|| "no nodes".into())
        )))
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let end = offset.saturating_add(length).saturating_sub(1);
        let range = format!("bytes={offset}-{end}");
        let key = format!(
            "{}|{}|{}|{}|{}|{}",
            self.cfg.coordinator_url.trim_end_matches('/'),
            self.cfg.repo,
            tpe.dirname(),
            Self::object_id(tpe, id),
            offset,
            length
        );
        if let Some(hit) = cache_get(&key) {
            return Ok(hit);
        }
        let mut nodes = self.nodes()?;
        let holders = self.holder_ids(tpe, id);
        nodes.sort_by_key(|n| {
            let held = holders.iter().position(|h| *h == n.id);
            (held.is_none(), held.unwrap_or(usize::MAX))
        });
        let mut last_error = None;
        for node in &nodes {
            let url = Self::node_url(node, &self.cfg.repo, tpe, Some(id));
            match self.agent.get(&url).set("Range", &range).call() {
                Ok(resp) if resp.status() == 200 || resp.status() == 206 => {
                    let status = resp.status();
                    let mut buf = Vec::new();
                    resp.into_reader()
                        .read_to_end(&mut buf)
                        .map_err(|e| backend_err(format!("read {}: {e}", node.id)))?;
                    let out = if status == 200 {
                        // Server ignored the range; slice locally.
                        let start = offset as usize;
                        let stop = (start + length as usize).min(buf.len());
                        Bytes::from(buf[start..stop].to_vec())
                    } else {
                        Bytes::from(buf)
                    };
                    if out.len() <= 128 * 1024 {
                        cache_put(key.clone(), out.clone());
                    }
                    return Ok(out);
                }
                Ok(resp) => last_error = Some(format!("{} answered {}", node.id, resp.status())),
                Err(err) => last_error = Some(format!("{} unreachable: {err}", node.id)),
            }
        }
        Err(backend_err(format!(
            "{} {} range {range} not available ({})",
            tpe.dirname(),
            id,
            last_error.unwrap_or_else(|| "no nodes".into())
        )))
    }
}

impl WriteBackend for FleetBackend {
    fn create(&self) -> RusticResult<()> {
        let _: serde_json::Value = self.coord_post(
            &format!("/api/repos/{}", self.cfg.repo),
            &serde_json::json!({ "owner": self.cfg.owner }),
        )?;
        let nodes = self.nodes()?;
        if nodes.is_empty() {
            return Err(backend_err("no storage nodes are online"));
        }
        let mut created = 0usize;
        for node in &nodes {
            let url = format!(
                "{}/repos/{}/?create=true",
                node.url.trim_end_matches('/'),
                self.cfg.repo
            );
            if self
                .agent
                .post(&url)
                .call()
                .map(|r| r.status() == 200)
                .unwrap_or(false)
            {
                created += 1;
            }
        }
        if created == 0 {
            return Err(backend_err("no storage node accepted the repository"));
        }
        Ok(())
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        let parts = content.into_vec();
        let size: usize = parts.iter().map(Bytes::len).sum();
        let mut body = Vec::with_capacity(size);
        for part in parts {
            body.extend_from_slice(&part);
        }

        let (mut holders, targets, target_replication) =
            self.write_targets(tpe, id, size as u64)?;
        let mut last_error = None;
        for node in targets {
            if holders.len() >= target_replication {
                break;
            }
            let url = Self::node_url(&node, &self.cfg.repo, tpe, Some(id));
            match self.agent.post(&url).send_bytes(&body) {
                Ok(resp)
                    if resp.status() == 200
                        || (tpe == FileType::Config && resp.status() == 403) =>
                {
                    // 403 for config means the config is already there.
                    holders.push(node.id)
                }
                Ok(resp) => {
                    last_error = Some(format!("{} answered {}", node.id, resp.status()));
                }
                Err(err) => {
                    last_error = Some(format!("{} unreachable: {err}", node.id));
                }
            }
        }
        if holders.is_empty() {
            return Err(backend_err(format!(
                "could not store {} {} on any node ({})",
                tpe.dirname(),
                id,
                last_error.unwrap_or_else(|| "no targets".into())
            )));
        }
        self.record(tpe, id, size as u64, &holders)?;
        if holders.len() < target_replication {
            log::warn!(
                "repo {}: {} {} stored on {} of {} copies",
                self.cfg.repo,
                tpe.dirname(),
                id,
                holders.len(),
                target_replication
            );
        }
        Ok(())
    }

    fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
        let mut nodes = self.nodes()?;
        let mut holders = self.holder_ids(tpe, id);
        if holders.is_empty() {
            // No placement record: ask every node to drop it. Deletes are
            // idempotent on nodes.
            holders = nodes.iter().map(|n| n.id.clone()).collect();
        } else {
            nodes.retain(|n| holders.contains(&n.id));
        }
        let mut removed = Vec::new();
        for node in &nodes {
            let url = Self::node_url(node, &self.cfg.repo, tpe, Some(id));
            if self
                .agent
                .delete(&url)
                .call()
                .map(|r| r.status() == 200)
                .unwrap_or(false)
            {
                removed.push(node.id.clone());
            }
        }
        self.unrecord(tpe, id, &holders)?;
        Ok(())
    }
}

#[derive(serde::Deserialize)]
struct ListEntry {
    name: String,
    #[serde(default)]
    size: u64,
}

fn backend_err(msg: impl Into<String>) -> Box<RusticError> {
    RusticError::new(ErrorKind::Backend, msg.into())
}
