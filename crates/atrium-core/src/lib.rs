//! Shared vocabulary for Atrium's control plane, coordinator, storage nodes and
//! nodes: node records and the placement metadata for restic repositories.

pub mod crypto;

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub fn hash_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Repository id for an owner.
///
/// The id doubles as a URL path segment and as the repository directory name on
/// storage nodes, so it is restricted to lowercase letters, digits, `-` and `_`.
/// An owner that sanitizes to nothing (`""`, `"--"`) shares the `default`
/// repository. Nodes derive the same value, so a repository is reachable from
/// both sides.
pub fn repo_id(owner: &str) -> String {
    let id: String = owner
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if id.chars().any(|c| c.is_ascii_alphanumeric()) {
        id
    } else {
        "default".to_string()
    }
}

/// Normalize a failure-domain label. Empty means the default location.
pub fn norm_location(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        "default".to_string()
    } else {
        value.to_lowercase()
    }
}

/// One entry in a node's live filesystem manifest.
///
/// Live manifests are ephemeral, per-node observations from the filesystem
/// watcher: they tell the portal what currently exists locally before a
/// snapshot commits. They are encrypted with the owner's data key before being
/// stored in the mesh database.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LiveEntry {
    /// Path relative to the Atrium root, `/`-separated.
    pub path: String,
    /// `file`, `dir`, `symlink` or `other`.
    pub kind: String,
    #[serde(default)]
    pub size: u64,
    /// Modification time as Unix milliseconds (`0` when unknown).
    #[serde(default)]
    pub mtime_ms: i64,
}

/// The payload a node publishes as its live filesystem manifest.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct LiveManifest {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<LiveEntry>,
}

/// A storage node as the coordinator knows it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NodeRecord {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub last_seen: u64,
}

/// A storage node plus its current health.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NodeInfo {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub location: String,
    pub online: bool,
    pub last_seen: u64,
}

/// A node reference handed to clients when they need to fetch or store bytes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct NodeRef {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub location: String,
}

/// One file inside a restic repository. `kind` is `config`, `data`, `index`,
/// `keys`, `locks` or `snapshots`; `id` is the file name (64 hex or `config`).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RepoObject {
    pub repo: String,
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub size: u64,
    /// Node ids believed to hold this object.
    #[serde(default)]
    pub nodes: Vec<String>,
    #[serde(default)]
    pub updated_at: u64,
}

/// Where an object already lives and where new copies should go.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Placement {
    /// Nodes already recorded as holders, including offline ones. Readers try
    /// these first and fall back to any online node.
    #[serde(default)]
    pub holders: Vec<NodeRef>,
    /// Online nodes without a copy, ordered location-diverse first.
    #[serde(default)]
    pub targets: Vec<NodeRef>,
    /// Effective copy target for this placement: desired replication capped
    /// by the online storage nodes currently available.
    #[serde(default)]
    pub replication: usize,
}

/// Report one successfully stored object. `nodes` is the set that accepted it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RecordObject {
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub size: u64,
    pub nodes: Vec<String>,
}

/// Drop node ids from an object's placement (prune, repair, node loss).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RemoveObject {
    pub kind: String,
    pub id: String,
    pub nodes: Vec<String>,
}

/// Repository-level summary used for quota accounting.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RepoSummary {
    pub id: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub objects: u64,
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RepairReport {
    pub checked: usize,
    pub healthy: usize,
    pub replicated: usize,
    pub failed: usize,
    #[serde(default)]
    pub details: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub online_nodes: usize,
    #[serde(default)]
    pub distinct_locations: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LeaseRequest {
    pub holder: String,
    #[serde(default = "default_lease_seconds")]
    pub ttl: f64,
}

fn default_lease_seconds() -> f64 {
    900.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_ids_are_path_safe_and_stable() {
        assert_eq!(repo_id("alice"), "alice");
        assert_eq!(repo_id("  Alice Smith "), "alicesmith");
        assert_eq!(repo_id("ACME_Corp-1"), "acme_corp-1");
        assert_eq!(repo_id(""), "default");
        assert_eq!(repo_id("--"), "default");
        assert_eq!(repo_id("../../etc/passwd"), "etcpasswd");
        assert_eq!(repo_id("a/b"), "ab");
    }
}
