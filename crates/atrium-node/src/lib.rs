//! Node agent for headless machines.
//!
//! `atrium register` registers this machine with the central web control
//! plane over Tailscale and writes a local config file.
//! `atrium run` keeps polling the control plane for the desired node config
//! (storage dir, quota, bind address, coordinator URL), launches/restarts the
//! local `atrium` child with that config, registers the node with the
//! coordinator, and reports status/stats/logs back to the web UI.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clap::{Args, Parser, Subcommand};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify};

mod latency;

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Parser, Debug)]
#[command(about = "Atrium node (joins the mesh, runs its storage)")]
struct Cli {
    /// Path to the agent config file.
    #[arg(long, global = true, env = "ATRIUM_NODE_CONFIG")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Debug)]
struct RegisterArgs {
    /// Control plane URL (or read from the local atrium mesh config).
    #[arg(long, default_value = "")]
    control: String,
    /// Account that owns this node (defaults to the current OS user's account
    /// once you claim it; pass it explicitly for a headless install).
    #[arg(long)]
    owner: Option<String>,
    /// Node id (defaults to this machine's hostname).
    #[arg(long)]
    id: Option<String>,
    /// Directory on this machine where atrium stores blobs.
    #[arg(long, default_value = "~/atrium-data")]
    storage_dir: String,
    /// Legacy quota field (ignored; add storage volumes to contribute space).
    #[arg(long, default_value_t = 0.0)]
    quota_gb: f64,
    /// Address atrium binds to (0.0.0.0 on a tailnet-only machine).
    #[arg(long, default_value = "0.0.0.0")]
    bind_host: String,
    /// Port atrium binds to.
    #[arg(long, default_value_t = 7363)]
    bind_port: u16,
    /// Coordinator URL (or read from the local atrium mesh config).
    #[arg(long, default_value = "")]
    coordinator: String,
    /// Node URL peers should use (defaults to http://<hostname>:<bind-port>).
    #[arg(long, default_value = "")]
    advertise_url: String,
    /// Optional active local folder to include in the synced paths.
    #[arg(long, default_value = "")]
    sync_dir: String,
    /// Suggested Atrium root shown in the portal setup flow.
    #[arg(long = "default-root", default_value = "~/Atrium")]
    default_atrium_root: String,
    /// Failure-domain/location tag shared by nodes in the same place.
    #[arg(long, default_value = "default")]
    location: String,
    /// Mesh join token (required once the mesh has an account).
    #[arg(long)]
    token: Option<String>,
    /// Accept all defaults without prompting (also implied when not a TTY).
    #[arg(long, short = 'y')]
    yes: bool,
}

#[derive(Args, Debug)]
struct RunArgs {
    /// Address for the web UI + API (control and mesh routes).
    #[arg(long, env = "ATRIUM_LISTEN", default_value = "127.0.0.1:7361")]
    listen: SocketAddr,
    /// Address for the coordinator API hosted in this process.
    #[arg(long, env = "ATRIUM_COORD_LISTEN", default_value = "127.0.0.1:7362")]
    coord_listen: SocketAddr,
    /// Serve the mesh (control-plane) routes and coordinator API from this
    /// process too (1/true/yes). Enabled on the control node by the installer.
    #[arg(long, env = "ATRIUM_MESH_INPROCESS")]
    mesh_in_process: Option<String>,
    /// Single mesh entrypoint in this same process, e.g. 0.0.0.0:8080. Empty
    /// disables it. It routes control-plane and coordinator traffic, so the
    /// mesh has one URL and one service instead of a separate edge unit.
    #[arg(long, env = "ATRIUM_EDGE_BIND", default_value = "")]
    edge_bind: String,
    /// Control-plane backends for the entrypoint (default: this process).
    #[arg(
        long = "edge-backend",
        env = "ATRIUM_EDGE_BACKENDS",
        value_delimiter = ','
    )]
    edge_backends: Vec<String>,
    /// Coordinator backends for the entrypoint (default: this process).
    #[arg(
        long = "edge-coordinator-backend",
        env = "ATRIUM_EDGE_COORDINATOR_BACKENDS",
        value_delimiter = ','
    )]
    edge_coordinator_backends: Vec<String>,
}

#[derive(Args, Debug)]
struct JoinArgs {
    /// Mesh URL: the control plane of the existing mesh, e.g.
    /// http://laptop.tailnet.ts.net:8080
    url: String,
    /// Account that owns this node on the mesh.
    #[arg(long)]
    owner: Option<String>,
    /// Failure-domain/location tag for this node (default: default).
    #[arg(long)]
    location: Option<String>,
    /// Coordinator URL (defaults to the one the mesh reports).
    #[arg(long)]
    coordinator: Option<String>,
    /// Node id (defaults to this machine's hostname).
    #[arg(long)]
    id: Option<String>,
    /// Mesh join token (from the coordinator's web UI, Mesh & ingress).
    #[arg(long)]
    token: Option<String>,
    /// Control-plane URL to store in the node config. Defaults to the local
    /// in-process control plane (http://127.0.0.1:7361); remote nodes that do
    /// not host the mesh (e.g. Windows) pass the mesh URL.
    #[arg(long)]
    control_url: Option<String>,
    /// Directory on this machine where atrium stores blobs.
    #[arg(long)]
    storage_dir: Option<String>,
    /// Space quota in GiB.
    #[arg(long)]
    quota_gb: Option<f64>,
    /// Node URL peers should use (defaults to http://<hostname>:<bind-port>).
    #[arg(long)]
    advertise_url: Option<String>,
    /// Optional active local folder to include in the synced paths.
    #[arg(long)]
    sync_dir: Option<String>,
    /// Suggested Atrium root shown in the portal setup flow.
    #[arg(long = "default-root")]
    default_root: Option<String>,
    /// Accept all defaults without prompting.
    #[arg(long, short = 'y')]
    yes: bool,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Join/register this node with a mesh and write its config file.
    Register(RegisterArgs),
    /// Join an existing mesh: find its coordinator, register, write the config.
    Join(JoinArgs),
    /// Run this node (control plane, coordinator, storage, entrypoint).
    Run(RunArgs),
}

fn default_kind() -> String {
    "folder".to_string()
}

/// Node-local encryption key file (`{"key_id": "...", "key": "<base64>"}`).
/// Written with 0600 by the user (see docs/encryption.md); never committed.
fn node_key_path() -> PathBuf {
    if let Ok(p) = std::env::var("ATRIUM_NODE_KEY_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    // Windows nodes run as SYSTEM under Task Scheduler; keep the node key in
    // the documented install directory instead of the SYSTEM profile.
    #[cfg(windows)]
    if let Ok(program_data) = std::env::var("ProgramData") {
        if !program_data.trim().is_empty() {
            return PathBuf::from(program_data).join("atrium").join("node-key.json");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("atrium").join("node-key.json");
        }
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("atrium")
        .join("node-key.json")
}

/// Write the node key file from a key pushed by the control plane.
fn write_node_key(key_id: &str, key: &str) -> Result<()> {
    if key.trim().is_empty() {
        bail!("empty node key");
    }
    let path = node_key_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = json!({"key_id": key_id, "key": key});
    std::fs::write(&path, payload.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn load_node_key() -> Option<([u8; atrium_core::crypto::KEY_LEN], String)> {
    let path = node_key_path();
    #[cfg(unix)]
    {
        // A key copied in by hand often keeps 0644; tighten it when we use it.
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let key_b64 = value["key"].as_str()?;
    let key_id = value["key_id"].as_str().unwrap_or("node").to_string();
    let bytes = atrium_core::crypto::unb64(key_b64).ok()?;
    let key = atrium_core::crypto::to_key(&bytes).ok()?;
    Some((key, key_id))
}

fn default_atrium_root() -> String {
    "~/Atrium".to_string()
}

/// Create any Atrium root that is missing, so the logical Atrium has somewhere
/// to put files even before the first backup (and after a fresh install).
fn ensure_atrium_roots(desired: &DesiredConfig) {
    let mut roots = vec![desired.atrium_root.clone()];
    roots.extend(desired.atrium_roots.iter().cloned());
    for root in roots {
        if root.trim().is_empty() {
            continue;
        }
        let path = expand_tilde(&root);
        if path.exists() {
            continue;
        }
        if let Err(e) = std::fs::create_dir_all(&path) {
            eprintln!("warning: create Atrium root {}: {e}", path.display());
        }
    }
}

/// Effective Atrium roots for a node (always includes `atrium_root`).
fn effective_roots(desired: &DesiredConfig) -> Vec<String> {
    let mut roots: Vec<String> = desired
        .atrium_roots
        .iter()
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .collect();
    let root = desired.atrium_root.trim();
    if !root.is_empty() && !roots.iter().any(|r| r == root) {
        roots.insert(0, root.to_string());
    }
    roots
}

/// Build the volume list the sync engine walks from the physical roots.
/// Keeps `personal_volumes` entries that live outside every root.
fn normalize_desired(desired: &mut DesiredConfig) {
    let roots = effective_roots(desired);
    let mut ignore = default_ignores();
    ignore.extend(desired.ignore_extra.iter().cloned());
    let existing = desired.personal_volumes.clone();
    let mut volumes: Vec<PersonalVolume> = roots
        .iter()
        .map(|root| PersonalVolume {
            name: volume_root_name(&expand_tilde(root)),
            path: root.clone(),
            kind: "folder".to_string(),
            owner: desired.owner.clone(),
            ignore: ignore.clone(),
        })
        .collect();
    for vol in existing {
        let path = expand_tilde(&vol.path);
        let inside_root = roots
            .iter()
            .any(|root| path.starts_with(expand_tilde(root)));
        if !inside_root {
            volumes.push(vol);
        }
    }
    desired.personal_volumes = volumes;
    if desired.edge_bind.trim().is_empty() {
        desired.edge_bind = default_edge_bind();
    }
}

fn default_ignores() -> Vec<String> {
    vec![
        ".git",
        ".svn",
        ".hg",
        "node_modules",
        "venv",
        ".venv",
        "__pycache__",
        "*.pyc",
        ".cache",
        "tmp",
        "temp",
        "*.tmp",
        "*.log",
        ".env",
        ".env.*",
        "*.env",
        ".DS_Store",
        "Thumbs.db",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn default_location() -> String {
    "default".to_string()
}

fn default_owner() -> String {
    "default".to_string()
}

fn default_edge_bind() -> String {
    "0.0.0.0:8081".to_string()
}

/// An Atrium root: a local folder/file that the agent snapshots into the
/// owner's repository.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct PersonalVolume {
    /// Logical volume name under the Atrium root (defaults to the path basename).
    #[serde(default)]
    name: String,
    /// Local physical path binding for this volume (defaults to <atrium_root>/<name>).
    #[serde(default)]
    path: String,
    #[serde(default = "default_kind")]
    kind: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    ignore: Vec<String>,
}

/// A storage volume contributes hard-quota blob capacity to the pool.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct StorageVolume {
    path: String,
    quota_bytes: u64,
    #[serde(default)]
    owner: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct DesiredConfig {
    node_id: String,
    #[serde(default = "default_owner")]
    owner: String,
    #[serde(default = "default_location")]
    location: String,
    storage_dir: String,
    quota_bytes: u64,
    bind_host: String,
    bind_port: u16,
    coordinator_url: String,
    advertise_url: String,
    enabled: bool,
    /// Node-level Atrium root (first of `atrium_roots`). Empty until the user
    /// sets up their Atrium from the portal.
    #[serde(default = "default_atrium_root")]
    atrium_root: String,
    /// Suggested Atrium root shown by the portal setup flow.
    #[serde(default = "default_atrium_root")]
    default_atrium_root: String,
    /// Physical Atrium folders on this node. Everything under them is part of
    /// the logical Atrium. Empty means "just use atrium_root".
    #[serde(default)]
    atrium_roots: Vec<String>,
    /// Logical folder prefix -> physical root path, for saving part of the
    /// Atrium on another drive (sparse: only paths that differ from default).
    #[serde(default)]
    root_overrides: std::collections::BTreeMap<String, String>,
    /// Extra exclude patterns applied to every root (in addition to defaults).
    #[serde(default)]
    ignore_extra: Vec<String>,
    /// Paths that stay on this node only (logical path prefixes, residency=local).
    #[serde(default)]
    local_only: Vec<String>,
    /// What the agent does with new remote files: "sync" (download) or "cloud".
    /// Optional desired ingress/egress rate limits in Kbps (0 = unlimited).
    #[serde(default)]
    ingress_kbps: u64,
    #[serde(default)]
    egress_kbps: u64,
    #[serde(default, alias = "paths")]
    personal_volumes: Vec<PersonalVolume>,
    #[serde(default)]
    storage_volumes: Vec<StorageVolume>,
    /// Additional read-only Edge resolver service on its own port. Admin
    /// toggled from the portal; does not replace storage or mesh roles.
    #[serde(default)]
    edge_enabled: bool,
    #[serde(default = "default_edge_bind")]
    edge_bind: String,
    /// Owner-managed map position set in the portal. The node only round-trips
    /// it; it is never derived from the node's LAN/Tailscale or egress IP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    map_position: Option<MapPositionConfig>,
    /// Remote upgrade request written by the control plane.
    #[serde(default)]
    upgrade: Option<UpgradeRequest>,
}

/// Map position as validated by the control plane: a ZIP / ZIP+4 code (plus
/// source and timestamp) that the node only round-trips. Keeping this struct
/// aligned with the control-plane schema is essential: a parse failure here
/// drops the entire desired-config reply, including remote upgrade requests.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct MapPositionConfig {
    #[serde(default)]
    postal_code: String,
    #[serde(default = "default_map_source")]
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<f64>,
}

fn default_map_source() -> String {
    "postal".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct UpgradeRequest {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    requested_at: u64,
    #[serde(default)]
    from: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
struct VolumeSyncState {
    #[serde(default)]
    state: String,
    #[serde(default)]
    last_sync_ms: u64,
    #[serde(default)]
    file_count: u64,
    #[serde(default)]
    pending_count: u64,
    #[serde(default)]
    error_count: u64,
    #[serde(default)]
    last_error: Option<String>,
    /// Files pulled out of the latest snapshot by the last restore pass.
    #[serde(default)]
    restored_count: u64,
    /// When a restore pass last completed for this root.
    #[serde(default)]
    last_restore_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct AgentFile {
    control_url: String,
    id: String,
    desired: DesiredConfig,
    /// Mesh join token used to (re)register with the control plane.
    #[serde(default)]
    join_token: Option<String>,
    /// Per-node token issued by the control plane at registration; sent as
    /// x-node-token on agent API calls.
    #[serde(default)]
    node_token: Option<String>,
    /// Set when the local web UI changes settings offline so the agent pushes
    /// them to the control plane instead of being overwritten by stale state.
    #[serde(default)]
    local_dirty: bool,
    /// Runtime per-volume backup status (not sent as desired config).
    #[serde(default)]
    volume_sync: HashMap<String, VolumeSyncState>,
    /// Last tree fingerprint per root, so quiet roots are not snapshotted.
    #[serde(default)]
    root_fingerprints: BTreeMap<String, String>,
    #[serde(default)]
    reconcile_warnings: Vec<String>,
    #[serde(default)]
    last_reconcile_ms: u64,
    /// When retention (`forget` + `prune`) last ran for the owner's repository.
    #[serde(default)]
    last_prune_ms: u64,
    /// Last remote upgrade request handled (its `requested_at`).
    #[serde(default)]
    last_upgrade_at: u64,
    /// Last failed upgrade attempt, so downloads are retried at most hourly.
    #[serde(default)]
    last_upgrade_failed_at: u64,
}

fn home_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return Some(PathBuf::from(profile));
        }
    }
    if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        if !drive.trim().is_empty() || !path.trim().is_empty() {
            return Some(PathBuf::from(format!("{drive}{path}")));
        }
    }
    None
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("atrium").join("node.json");
        }
    }
    let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("atrium").join("node.json")
}

fn resolve_config_path(opt: Option<PathBuf>) -> PathBuf {
    match opt {
        Some(p) => {
            let raw = p.to_string_lossy();
            if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
                if let Some(home) = home_dir() {
                    return home.join(rest);
                }
            }
            p
        }
        None => default_config_path(),
    }
}

fn hostname() -> String {
    if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
        let name = name.trim();
        if !name.is_empty() {
            return name.split('.').next().unwrap_or(name).to_string();
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn load_file(path: &Path) -> Result<AgentFile> {
    let raw = std::fs::read_to_string(path).with_context(|| {
        format!(
            "read config {} (did you run `atrium register`?)",
            path.display()
        )
    })?;
    serde_json::from_str(&raw).with_context(|| format!("parse config {}", path.display()))
}

fn save_file(path: &Path, file: &AgentFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(file)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn node_launch_command() -> Result<(PathBuf, Vec<String>)> {
    for key in ["ATRIUM_NODE_BIN", "ATRIUM_NODE_BIN"] {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                let candidate = PathBuf::from(value);
                if candidate.is_file() {
                    return Ok((candidate, Vec::new()));
                }
                bail!("{key} is not a file: {}", candidate.display());
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let names: &[&str] = if cfg!(windows) {
                &["atrium-storage.exe", "atrium.exe"]
            } else {
                &["atrium-storage", "atrium"]
            };
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    // `start_node` adds the `node` subcommand when this is the
                    // current executable; a separate storage binary needs none.
                    return Ok((candidate, Vec::new()));
                }
            }
        }
        // Single-binary mode: `start_node` invokes ourselves with `node`.
        return Ok((exe, Vec::new()));
    }
    bail!("could not locate current executable for node role")
}


fn effective_advertise_url(cfg: &DesiredConfig) -> String {
    let explicit = cfg.advertise_url.trim().trim_end_matches('/');
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    let host = match cfg.bind_host.as_str() {
        "0.0.0.0" | "::" | "" => hostname(),
        other => other.to_string(),
    };
    format!("http://{host}:{}", cfg.bind_port)
}

fn node_connect_host(cfg: &DesiredConfig) -> &str {
    match cfg.bind_host.as_str() {
        "0.0.0.0" | "::" | "" => "127.0.0.1",
        other => other,
    }
}

fn log_tail(path: &Path) -> String {
    let Ok(data) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = data.lines().collect();
    let start = lines.len().saturating_sub(40);
    lines[start..].join("\n")
}

fn tailscale_identity() -> (String, String) {
    // The SYSTEM account on Windows does not inherit Tailscale's PATH entry,
    // so fall back to the default install location.
    #[cfg(windows)]
    let candidates: Vec<std::path::PathBuf> = vec![
        "tailscale".into(),
        r"C:\Program Files\Tailscale\tailscale.exe".into(),
    ];
    #[cfg(not(windows))]
    let candidates: Vec<std::path::PathBuf> = vec!["tailscale".into()];
    let output = candidates.iter().find_map(|bin| {
        std::process::Command::new(bin)
            .args(["status", "--json"])
            .output()
            .ok()
    });
    let Some(output) = output else {
        return (String::new(), String::new());
    };
    if !output.status.success() {
        return (String::new(), String::new());
    }
    let Ok(value) = serde_json::from_slice::<Value>(&output.stdout) else {
        return (String::new(), String::new());
    };
    let dns = value
        .pointer("/Self/DNSName")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('.')
        .to_lowercase();
    let ip = value
        .pointer("/Self/TailscaleIPs/0")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    (dns, ip)
}

async fn register_agent(
    client: &Client,
    control: &str,
    file: &AgentFile,
) -> Result<(DesiredConfig, Option<String>)> {
    let url = format!("{}/api/nodes/register", control.trim_end_matches('/'));
    let (tailscale_name, tailnet_ip) = tailscale_identity();
    let resp = client
        .post(&url)
        .json(&json!({
            "id": file.id,
            "name": hostname(),
            "hostname": hostname(),
            "version": atrium_server::version::VERSION,
            "roles": ["storage"],
            "tailscale_name": tailscale_name,
            "tailnet_ip": tailnet_ip,
            "token": file.join_token,
            "defaults": file.desired,
        }))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("register node failed ({status}): {text}");
    }
    let value: Value = serde_json::from_str(&text).context("parse register response")?;
    let desired = value
        .get("desired")
        .cloned()
        .ok_or_else(|| anyhow!("register response missing desired config"))?;
    let node_token = value
        .get("node_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok((serde_json::from_value(desired)?, node_token))
}

async fn start_node(cfg: &DesiredConfig, log_path: &Path) -> Result<Child> {
    let (binary, node_prefix) = node_launch_command()?;
    if cfg.storage_volumes.is_empty() {
        bail!("no storage volumes configured");
    }
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let stdout = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("open log {}", log_path.display()))?;
    let stderr = stdout.try_clone()?;

    // Re-invoking this same binary requires the `node` subcommand; an
    // external atrium-storage binary already is the storage process.
    let is_self = std::env::current_exe()
        .map(|exe| same_file(&exe, &binary))
        .unwrap_or(false);
    let mut cmd = Command::new(&binary);
    for arg in node_prefix {
        cmd.arg(arg);
    }
    if is_self {
        cmd.arg("node");
    }
    cmd.arg("--id")
        .arg(&cfg.node_id)
        .arg("--bind")
        .arg(format!("{}:{}", cfg.bind_host, cfg.bind_port));
    for vol in &cfg.storage_volumes {
        let vol_path = expand_tilde(&vol.path);
        std::fs::create_dir_all(&vol_path).ok();
        cmd.arg("--volume").arg(format!(
            "{}={}",
            vol_path.to_string_lossy(),
            vol.quota_bytes
        ));
    }
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true)
        .spawn()
        .context("spawn atrium")?;
    Ok(child)
}

async fn stop_child(child: &mut Option<Child>) {
    if let Some(mut c) = child.take() {
        // Never let an upgrade/restart wait indefinitely on a child that does
        // not acknowledge termination; start the kill and bound the wait.
        let _ = c.start_kill();
        if tokio::time::timeout(Duration::from_secs(2), c.wait())
            .await
            .is_err()
        {
            eprintln!("warning: storage child did not exit within 2s");
        }
    }
}

async fn fetch_stats(client: &Client, cfg: &DesiredConfig) -> Option<Value> {
    let url = format!("http://{}:{}/stats", node_connect_host(cfg), cfg.bind_port);
    match client
        .get(&url)
        .timeout(Duration::from_secs(1))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp.json().await.ok(),
        _ => None,
    }
}

async fn register_with_coordinator(client: &Client, cfg: &DesiredConfig) -> Result<()> {
    let coord = cfg.coordinator_url.trim().trim_end_matches('/');
    if coord.is_empty() {
        bail!("coordinator_url is empty");
    }
    let url = format!("{coord}/api/storage/nodes");
    let node_url = effective_advertise_url(cfg);
    let resp = client
        .post(&url)
        .json(&json!({ "id": cfg.node_id, "url": node_url, "location": cfg.location }))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("coordinator returned {status}: {body}");
    }
    Ok(())
}

fn validate_node_id(value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("Node id must only contain letters, numbers, '.', '_' or '-'.".into());
    }
    Ok(())
}

fn validate_http_url(value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() || !(value.starts_with("http://") || value.starts_with("https://")) {
        return Err("URL must start with http:// or https://".into());
    }
    Ok(())
}

fn prompt_field(label: &str, default: &str) -> Result<String> {
    loop {
        print!("{label} [{default}] [Y/n]: ");
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Ok(default.to_string());
        }
        let answer = line.trim();
        if answer.is_empty()
            || answer.eq_ignore_ascii_case("y")
            || answer.eq_ignore_ascii_case("yes")
        {
            return Ok(default.to_string());
        }
        if answer.eq_ignore_ascii_case("n") || answer.eq_ignore_ascii_case("no") {
            print!("  {label}: ");
            io::stdout().flush()?;
            let mut value = String::new();
            if io::stdin().read_line(&mut value)? == 0 {
                return Ok(default.to_string());
            }
            let value = value.trim();
            if value.is_empty() {
                return Ok(default.to_string());
            }
            return Ok(value.to_string());
        }
        // Any other value typed directly is used as the answer.
        return Ok(answer.to_string());
    }
}

fn prompt_validated<F>(label: &str, default: &str, validate: F) -> Result<String>
where
    F: Fn(&str) -> Result<(), String>,
{
    loop {
        let value = prompt_field(label, default)?;
        match validate(&value) {
            Ok(()) => return Ok(value.trim().to_string()),
            Err(message) => println!("  {message}"),
        }
    }
}

fn prompt_number<T>(label: &str, default: T) -> Result<T>
where
    T: std::str::FromStr + std::fmt::Display,
{
    loop {
        let value = prompt_field(label, &default.to_string())?;
        match value.trim().parse::<T>() {
            Ok(parsed) => return Ok(parsed),
            Err(_) => println!("  Please enter a valid number."),
        }
    }
}

fn mesh_defaults() -> (Option<String>, Option<String>) {
    let path = if let Ok(p) = std::env::var("ATRIUM_MESH_CONFIG") {
        PathBuf::from(p)
    } else if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            PathBuf::from(xdg).join("atrium").join("mesh.json")
        } else {
            PathBuf::new()
        }
    } else if let Some(home) = home_dir() {
        home.join(".config").join("atrium").join("mesh.json")
    } else {
        PathBuf::new()
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return (None, None);
    };
    (
        v.get("control_url")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        v.get("coordinator_url")
            .and_then(|x| x.as_str())
            .map(str::to_string),
    )
}

/// Point this machine at an existing mesh and register it.
///
/// This is the CLI equivalent of opening a new node's local UI and connecting
/// it to the mesh: it learns the coordinator from the mesh, then writes the
/// agent config and registers the node under `--owner`.
async fn cmd_join(path: PathBuf, args: JoinArgs) -> Result<()> {
    let control = args.url.trim().trim_end_matches('/').to_string();
    if control.is_empty() {
        anyhow::bail!("a mesh URL is required, e.g. atrium join http://mesh-host:8080");
    }
    // A node that hosts the mesh in-process (Linux installer) points its
    // control plane and coordinator at loopback. A remote node (Windows, where
    // there is no local rqlite) must talk to the mesh directly, so the caller
    // passes --control-url with the mesh URL.
    let remote_control = args
        .control_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.trim_end_matches('/').to_string());
    let remote = remote_control.is_some();
    let local_control = remote_control.unwrap_or_else(|| "http://127.0.0.1:7361".to_string());
    let client = Client::builder().timeout(Duration::from_secs(8)).build()?;

    let mut coordinator = args
        .coordinator
        .clone()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    if coordinator.is_empty() {
        let url = format!("{control}/api/mesh/status");
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(value) = resp.json::<Value>().await {
                    coordinator = value["mesh"]["coordinator_url"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .trim_end_matches('/')
                        .to_string();
                }
            }
            Ok(resp) => eprintln!("warning: {url} returned {}", resp.status()),
            Err(err) => eprintln!("warning: cannot read mesh status from {url}: {err}"),
        }
    }
    // A loopback coordinator only works on the machine hosting the mesh. Remote
    // nodes reach it through the mesh URL: the edge routes coordinator paths,
    // and a control plane on 7361 has its coordinator on 7362.
    let loopback = coordinator.is_empty()
        || coordinator.contains("://127.0.0.1")
        || coordinator.contains("://localhost")
        || coordinator.contains("://[::1]");
    if remote && loopback {
        coordinator = if let Some(host) = control.strip_suffix(":7361") {
            format!("{host}:7362")
        } else {
            control.clone()
        };
        eprintln!("note: using {coordinator} as the coordinator");
    } else if coordinator.is_empty() {
        coordinator = if let Some(host) = control.strip_suffix(":7361") {
            format!("{host}:7362")
        } else {
            control.clone()
        };
        eprintln!("warning: defaulting the coordinator to {coordinator}");
    }

    let owner = match args.owner.clone() {
        Some(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ if io::stdin().is_terminal() && !args.yes => {
            println!("Join the mesh at {control}");
            println!("  coordinator: {coordinator}");
            prompt_value("Mesh account that owns this node", &whoami())
        }
        _ => anyhow::bail!("--owner is required when not running interactively"),
    };

    // A node that hosts the mesh in-process (Linux installer) points its
    // control plane and coordinator at loopback; a remote node uses the mesh.
    let local_coordinator = if remote {
        coordinator.clone()
    } else {
        "http://127.0.0.1:7362".to_string()
    };
    let register = RegisterArgs {
        control: local_control.clone(),
        owner: Some(owner.clone()),
        id: args.id.clone(),
        storage_dir: args
            .storage_dir
            .clone()
            .unwrap_or_else(|| "~/atrium-data".to_string()),
        quota_gb: args.quota_gb.unwrap_or(0.0),
        bind_host: "0.0.0.0".to_string(),
        bind_port: 7363,
        coordinator: local_coordinator.clone(),
        advertise_url: args.advertise_url.clone().unwrap_or_default(),
        sync_dir: args.sync_dir.clone().unwrap_or_default(),
        default_atrium_root: args
            .default_root
            .clone()
            .or_else(|| args.sync_dir.clone())
            .unwrap_or_else(|| "~/Atrium".to_string()),
        location: args.location.unwrap_or_else(|| "default".to_string()),
        token: args.token,
        yes: true,
    };
    cmd_register(path, register, true).await?;
    println!();
    println!("Joined the mesh at {control}");
    println!("  owner:       {owner}");
    println!("  control:     {local_control}");
    println!("  coordinator: {local_coordinator}");
    #[cfg(windows)]
    {
        println!("Start it with: Start-Service -Name AtriumNode");
        println!("(the installer registers the Windows service; or run `atrium --config <path> run`.)");
    }
    #[cfg(not(windows))]
    {
        println!("Start it with: sudo systemctl restart atrium.service");
        println!("(install the service first with ./install.sh, or run `atrium run`.)");
    }
    Ok(())
}

/// Read one line from the terminal for the interactive join prompt.
fn prompt_value(label: &str, default: &str) -> String {
    use std::io::{BufRead, Write};
    print!("{label} [{default}]: ");
    let _ = std::io::stdout().flush();
    let mut buf = String::new();
    if std::io::stdin().lock().read_line(&mut buf).is_err() {
        return default.to_string();
    }
    let value = buf.trim().to_string();
    if value.is_empty() {
        default.to_string()
    } else {
        value
    }
}

/// Best-effort local user name, used as the default owner prompt answer.
fn whoami() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "default".to_string())
}

async fn cmd_register(path: PathBuf, args: RegisterArgs, replace_existing: bool) -> Result<()> {
    let host = hostname();
    let mut id = args
        .id
        .clone()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| host.clone());
    let (mesh_control, mesh_coordinator) = mesh_defaults();
    let mut control = args.control.trim().trim_end_matches('/').to_string();
    if control.is_empty() {
        control = mesh_control.unwrap_or_default();
    }
    let mut storage_dir = args.storage_dir.clone();
    let mut quota_gb = args.quota_gb;
    let mut bind_host = args.bind_host.clone();
    let mut bind_port = args.bind_port;
    let mut coordinator = args.coordinator.trim().trim_end_matches('/').to_string();
    if coordinator.is_empty() {
        coordinator = mesh_coordinator.unwrap_or_default();
    }
    let mut advertise = args.advertise_url.trim().trim_end_matches('/').to_string();
    let mut sync_dir = args.sync_dir.trim().to_string();
    let mut location = args.location.trim().to_string();

    if io::stdin().is_terminal() && !args.yes {
        println!("Registering this node with the Atrium control plane.");
        println!("Press Enter or 'y' to accept each default, or 'n' to enter a different value.");
        id = prompt_validated("Node ID", &id, validate_node_id)?;
        control = prompt_validated("Control plane URL", &control, validate_http_url)?;
        storage_dir = prompt_field("Storage directory", &storage_dir)?;
        loop {
            quota_gb = prompt_number("Storage capacity (GiB, 0 = no storage volume yet)", quota_gb)?;
            if quota_gb.is_finite() && quota_gb >= 0.0 {
                break;
            }
            println!("  Storage capacity must be zero or a positive number.");
        }
        bind_host = prompt_validated("Bind host", &bind_host, |value| {
            let value = value.trim();
            if value.is_empty() || value.chars().any(char::is_whitespace) {
                Err("Bind host must be a hostname or IP address.".into())
            } else {
                Ok(())
            }
        })?;
        bind_port = prompt_number("Bind port", bind_port)?;
        coordinator = prompt_validated("Coordinator URL", &coordinator, validate_http_url)?;
        let auto_advertise = {
            let advertise_host = if bind_host == "0.0.0.0" || bind_host == "::" {
                host.as_str()
            } else {
                bind_host.as_str()
            };
            format!("http://{advertise_host}:{bind_port}")
        };
        let advertise_default = if advertise.is_empty() {
            auto_advertise
        } else {
            advertise.clone()
        };
        advertise = prompt_validated("Advertised node URL", &advertise_default, validate_http_url)?;
        sync_dir = prompt_field("Sync folder (optional)", &sync_dir)?;
        location = prompt_field("Location tag", &location)?;
    }

    validate_node_id(&id).map_err(|e| anyhow!(e))?;
    validate_http_url(&control).map_err(|e| anyhow!(e))?;
    validate_http_url(&coordinator).map_err(|e| anyhow!(e))?;
    if !(quota_gb.is_finite() && quota_gb >= 0.0) {
        bail!("--quota-gb must be zero or a positive number");
    }

    let desired_root = if sync_dir.trim().is_empty() {
        String::new()
    } else {
        sync_dir.trim().to_string()
    };
    let default_atrium_root = {
        let value = args.default_atrium_root.trim();
        if value.is_empty() {
            "~/Atrium".to_string()
        } else {
            value.to_string()
        }
    };
    let file = AgentFile {
        control_url: control,
        id: id.clone(),
        desired: DesiredConfig {
            node_id: id,
            owner: args
                .owner
                .clone()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(default_owner),
            location: if location.trim().is_empty() {
                "default".to_string()
            } else {
                location.trim().to_string()
            },
            storage_dir,
            quota_bytes: (quota_gb * GIB as f64).round() as u64,
            bind_host,
            bind_port,
            coordinator_url: coordinator,
            advertise_url: advertise,
            enabled: true,
            atrium_root: desired_root,
            default_atrium_root,
            atrium_roots: Vec::new(),
            root_overrides: std::collections::BTreeMap::new(),
            ignore_extra: Vec::new(),
            local_only: Vec::new(),
            ingress_kbps: 0,
            egress_kbps: 0,
            storage_volumes: Vec::new(),
            edge_enabled: false,
            edge_bind: default_edge_bind(),
            map_position: None,
            upgrade: None,
            personal_volumes: if sync_dir.trim().is_empty() {
                Vec::new()
            } else {
                vec![PersonalVolume {
                    name: sync_dir
                        .trim()
                        .trim_end_matches(['/', '\\'])
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or("volume")
                        .to_string(),
                    path: sync_dir.trim().to_string(),
                    kind: "folder".to_string(),
                    owner: String::new(),
                    ignore: default_ignores(),
                }]
            },
        },
        local_dirty: false,
        join_token: args.token.clone(),
        node_token: None,
        volume_sync: HashMap::new(),
        root_fingerprints: BTreeMap::new(),
        reconcile_warnings: Vec::new(),
        last_reconcile_ms: 0,
        last_prune_ms: 0,
        last_upgrade_at: 0,
        last_upgrade_failed_at: 0,
    };

    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
    let local_desired = file.desired.clone();
    let (desired, node_token) = register_agent(&client, &file.control_url, &file).await?;
    let mut file = file;
    file.desired = desired.clone();
    if replace_existing && node_token.is_some() && desired != local_desired {
        // A re-run of the installer/join updates connection fields but must
        // not wipe an existing node's owner, roots or storage volumes.
        let mut merged = local_desired.clone();
        let same_default_root = desired.default_atrium_root.trim() == merged.default_atrium_root.trim();
        if merged.owner == "default" && !desired.owner.is_empty() {
            merged.owner = desired.owner.clone();
        }
        if merged.location == "default" && !desired.location.is_empty() {
            merged.location = desired.location.clone();
        }
        if merged.storage_volumes.is_empty() && !desired.storage_volumes.is_empty() {
            merged.storage_volumes = desired.storage_volumes.clone();
        }
        // Edge is managed by admins in the portal; a reinstall must not switch
        // it off locally.
        merged.edge_enabled = desired.edge_enabled;
        merged.edge_bind = desired.edge_bind.clone();
        // Keep the portal-managed map position when local config has none.
        if merged.map_position.is_none() {
            merged.map_position = desired.map_position.clone();
        }
        if merged.default_atrium_root == "~/Atrium"
            && !desired.default_atrium_root.is_empty()
            && desired.default_atrium_root != "~/Atrium"
        {
            merged.default_atrium_root = desired.default_atrium_root.clone();
        }
        if merged.atrium_root.trim().is_empty() && merged.atrium_roots.is_empty() {
            // Changing to a new platform default root (e.g. from the old
            // ProgramData Windows path to the user-profile path) resets the
            // stale root config so the portal setup flow can configure it.
            if same_default_root || merged.default_atrium_root == "~/Atrium" {
                merged.atrium_root = desired.atrium_root.clone();
                merged.atrium_roots = desired.atrium_roots.clone();
                if merged.personal_volumes.is_empty() {
                    merged.personal_volumes = desired.personal_volumes.clone();
                }
                if merged.root_overrides.is_empty() {
                    merged.root_overrides = desired.root_overrides.clone();
                }
                if merged.local_only.is_empty() {
                    merged.local_only = desired.local_only.clone();
                }
                if merged.ignore_extra.is_empty() {
                    merged.ignore_extra = desired.ignore_extra.clone();
                }
            }
        }
        if merged != desired {
            if let Err(err) = push_desired(
                &client,
                &file.control_url,
                &file.id,
                &merged,
                node_token.as_deref(),
            )
            .await
            {
                eprintln!("warning: update existing node settings: {err:#}");
            } else {
                file.desired = merged;
            }
        }
    }
    if node_token.is_some() {
        file.node_token = node_token;
    }
    save_file(&path, &file)?;

    println!("Registered node '{}' with {}", file.id, file.control_url);
    println!("Config: {}", path.display());
    println!("Start the node with:");
    println!("  atrium --config {} run", path.display());
    Ok(())
}

struct Runtime {
    path: PathBuf,
    file: AgentFile,
    child: Option<Child>,
    active: Option<DesiredConfig>,
    last_error: Option<String>,
    node_registered: bool,
    /// Registered this node with the control plane (retried until it sticks).
    control_registered: bool,
    log_path: PathBuf,
    last_sync: Option<std::time::Instant>,
    /// Paused by a remote "stop node" command until "start"/"restart".
    paused: bool,
    last_command_at: u64,
    command_result: Option<Value>,
    last_key_push_at: u64,
    /// Key id currently installed on disk (reported to the control plane so it
    /// can avoid re-sending and can flag missing keys).
    node_key_id: Option<String>,
    key_result: Option<Value>,
    /// SHA-256 of the last live manifest sent to the control plane.
    last_manifest_hash: String,
    edge_running: bool,
    edge_bind: String,
    edge_error: Option<String>,
    /// Last known auto-upgrade scheduler state, reported in node status.
    auto_upgrade: Value,
    /// Latest upgrade progress/result, kept across heartbeats so failures and
    /// restart phases remain visible in the portal.
    last_upgrade: Option<Value>,
}

#[derive(Clone)]
struct AppState {
    runtime: Arc<Mutex<Runtime>>,
    client: Client,
    notify: Arc<Notify>,
    /// Mesh (control-plane) router embedded in this process, once rqlite is
    /// ready. Kept behind a lock so startup can retry until the cluster has a
    /// leader instead of giving up for the life of the process.
    mesh: Arc<std::sync::RwLock<Option<axum::Router>>>,
    /// Whether this process is supposed to host the mesh itself (as opposed to
    /// forwarding /api/* to a remote control plane).
    in_process_mesh: bool,
    /// Set by the filesystem watcher when a local root changed.
    fs_dirty: Arc<std::sync::atomic::AtomicBool>,
}

struct Snapshot {
    control_url: String,
    id: String,
    node_token: Option<String>,
    command_result: Option<Value>,
    node_key_id: Option<String>,
    key_result: Option<Value>,
    local_dirty: bool,
    desired: DesiredConfig,
    running: bool,
    pid: Option<u32>,
    last_error: Option<String>,
    node_registered: bool,
    log_tail: String,
    volume_sync: HashMap<String, VolumeSyncState>,
    reconcile_warnings: Vec<String>,
    last_reconcile_ms: u64,
    edge_running: bool,
    edge_bind: String,
    edge_error: Option<String>,
    auto_upgrade: Value,
    last_upgrade: Option<Value>,
}







#[cfg(not(unix))]
fn is_writable_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let probe = path.join(format!(".atrium-write-test-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn api_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": message.into() }))).into_response()
}

async fn push_desired(
    client: &Client,
    control: &str,
    id: &str,
    desired: &DesiredConfig,
    node_token: Option<&str>,
) -> Result<()> {
    let url = format!("{}/api/nodes/{id}/desired", control.trim_end_matches('/'));
    let mut req = client.post(&url);
    if let Some(token) = node_token {
        req = req.header("x-node-token", token);
    }
    let resp = req
        .json(desired)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("control plane returned {status}: {body}");
    }
    Ok(())
}

async fn publish_live_manifest(
    client: &Client,
    control: &str,
    node_id: &str,
    token: Option<&str>,
    payload: &str,
) -> Result<()> {
    let url = format!(
        "{}/api/nodes/{node_id}/manifest",
        control.trim_end_matches('/')
    );
    let mut req = client.post(&url).timeout(Duration::from_secs(5));
    if let Some(token) = token {
        req = req.header("x-node-token", token);
    }
    let resp = req
        .json(&json!({"payload": payload}))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("control plane returned {status}: {body}");
    }
    Ok(())
}

async fn snapshot_reap(state: &AppState) -> Snapshot {
    let mut rt = state.runtime.lock().await;
    if let Some(child) = rt.child.as_mut() {
        match child.try_wait() {
            Ok(Some(status)) => {
                rt.last_error = Some(format!("atrium exited: {status}"));
                rt.child = None;
                rt.node_registered = false;
            }
            Ok(None) => {}
            Err(e) => {
                rt.last_error = Some(format!("failed to check atrium: {e}"));
                rt.child = None;
                rt.node_registered = false;
            }
        }
    }
    Snapshot {
        control_url: rt.file.control_url.clone(),
        id: rt.file.id.clone(),
        node_token: rt.file.node_token.clone(),
        command_result: rt.command_result.clone(),
        node_key_id: rt.node_key_id.clone(),
        key_result: rt.key_result.clone(),
        local_dirty: rt.file.local_dirty,
        desired: rt.file.desired.clone(),
        running: rt.child.is_some(),
        pid: rt.child.as_ref().and_then(|c| c.id()),
        last_error: rt.last_error.clone(),
        node_registered: rt.node_registered,
        log_tail: log_tail(&rt.log_path),
        volume_sync: rt.file.volume_sync.clone(),
        reconcile_warnings: rt.file.reconcile_warnings.clone(),
        last_reconcile_ms: rt.file.last_reconcile_ms,
        edge_running: rt.edge_running,
        edge_bind: rt.edge_bind.clone(),
        edge_error: rt.edge_error.clone(),
        auto_upgrade: rt.auto_upgrade.clone(),
        last_upgrade: rt.last_upgrade.clone(),
    }
}

struct StatusReply {
    desired: Option<DesiredConfig>,
    command: Option<Value>,
    key_push: Option<Value>,
}

async fn post_status(
    client: &Client,
    control: &str,
    id: &str,
    snap: &Snapshot,
    stats: Option<&Value>,
    error: Option<&str>,
    sync_summary: Option<&Value>,
    upgrade: Option<&Value>,
) -> Result<StatusReply, String> {
    let upgrade = upgrade.or(snap.last_upgrade.as_ref());
    let body = json!({
        "hostname": hostname(),
        "version": atrium_server::version::VERSION,
        "status": {
            "running": snap.running,
            "pid": snap.pid,
            "stats": stats,
            "error": error,
            "node_registered": snap.node_registered,
            "log_tail": snap.log_tail,
            "sync": sync_summary,
            "build": {
                "version": atrium_server::version::VERSION,
                "commit": atrium_server::version::GIT_COMMIT,
                "channel": atrium_server::version::BUILD_CHANNEL,
            },
            "upgrade": upgrade,
            "auto_upgrade": snap.auto_upgrade,
            "command_result": snap.command_result,
            "node_key_id": snap.node_key_id,
            "key_result": snap.key_result,
            "edge": {
                "running": snap.edge_running,
                "bind": snap.edge_bind,
                "error": snap.edge_error,
            },
        }
    });
    let url = format!("{}/api/nodes/{id}/status", control.trim_end_matches('/'));
    let mut req = client.post(&url);
    if let Some(token) = snap.node_token.as_deref() {
        req = req.header("x-node-token", token);
    }
    let resp = req
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("control plane returned {status}: {text}"));
    }
    let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(StatusReply {
        desired: value
            .get("desired")
            .and_then(|d| serde_json::from_value::<DesiredConfig>(d.clone()).ok()),
        command: value.get("command").cloned().filter(|v| !v.is_null()),
        key_push: value.get("key_push").cloned().filter(|v| !v.is_null()),
    })
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        if p[0] == '*' && p.get(1) == Some(&'*') {
            let rest = &p[2..];
            if rest.first() == Some(&'/') {
                let rest = &rest[1..];
                if go(rest, t) {
                    return true;
                }
                for (i, c) in t.iter().enumerate() {
                    if *c == '/' && go(rest, &t[i + 1..]) {
                        return true;
                    }
                }
                return false;
            }
            for i in 0..=t.len() {
                if go(rest, &t[i..]) {
                    return true;
                }
            }
            return false;
        }
        match p[0] {
            '*' => {
                for i in 0..=t.len() {
                    if i > 0 && t[i - 1] == '/' {
                        break;
                    }
                    if go(&p[1..], &t[i..]) {
                        return true;
                    }
                }
                false
            }
            '?' => !t.is_empty() && t[0] != '/' && go(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0] == c && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

#[allow(dead_code)]
fn is_ignored_component(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|raw| {
        let pat = raw.trim().trim_end_matches('/');
        if pat.is_empty() || pat.contains('/') {
            return false;
        }
        glob_match(pat, name)
    })
}

fn matches_path_pattern(pat: &str, rel: &str) -> bool {
    if glob_match(pat, rel) || glob_match(&format!("**/{pat}"), rel) {
        return true;
    }
    // A pattern naming a directory also excludes everything beneath it.
    let mut prefix = String::new();
    for part in rel.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        if glob_match(pat, &prefix) || glob_match(&format!("**/{pat}"), &prefix) {
            return true;
        }
    }
    false
}

fn is_ignored_rel(rel: &str, patterns: &[String]) -> bool {
    let rel = rel.trim_start_matches('/').replace('\\', "/");
    let parts: Vec<&str> = rel.split('/').collect();
    patterns.iter().any(|raw| {
        let pat = raw.trim().trim_end_matches('/').replace('\\', "/");
        if pat.is_empty() {
            return false;
        }
        if pat.contains('/') {
            matches_path_pattern(&pat, &rel)
        } else {
            parts.iter().any(|part| glob_match(&pat, part))
        }
    })
}

fn is_local_only(rel: &str, local_only: &[String]) -> bool {
    local_only.iter().any(|prefix| {
        let prefix = prefix.trim().trim_matches('/');
        !prefix.is_empty() && (rel == prefix || rel.starts_with(&format!("{prefix}/")))
    })
}

/// How many files one restore pass may pull. A fresh node joining a large
/// Atrium should not block the agent for minutes; the following snapshots pick
/// up the rest.
const RESTORE_MISSING_LIMIT: usize = 500;

/// Retention runs at most once a day, and only after a snapshot succeeded.
const PRUNE_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// Snapshot retention for an owner's repository: a month of recent history.
///
/// Yearly is off on purpose — `monthly: 12` already reaches a year, and a
/// second yearly ladder would only keep a snapshot per year on top of it.
fn retention_policy() -> atrium_backend::KeepPolicy {
    atrium_backend::KeepPolicy {
        last: Some(30),
        daily: Some(7),
        weekly: Some(4),
        monthly: Some(12),
        yearly: None,
    }
}

/// Replace any warning starting with `prefix` with `message` (or just clear it).
/// Keeps one entry per source instead of appending a line every tick.
fn set_warning(warnings: &mut Vec<String>, prefix: &str, message: Option<String>) {
    warnings.retain(|w| !w.starts_with(prefix));
    if let Some(message) = message {
        warnings.push(message);
    }
}

/// Normalise a path from a snapshot into a safe relative path under a root.
///
/// Snapshot trees cannot normally contain `..` or absolute names (rustic stores
/// logical paths), but a restore writes to the filesystem, so verify instead of
/// trusting the repository. Returns `None` for absolute paths, any `..`
/// component, NUL bytes and empty results.
fn safe_restore_path(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let normalized = path.replace('\\', "/");
    if normalized.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            _ => {}
        }
        // A Windows drive prefix ("C:") is absolute even without a slash.
        if parts.is_empty() && part.ends_with(':') {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Snapshot files that are not on this node yet.
///
/// Deliberately pure: no I/O beyond `Path::exists` on the target, so the
/// selection rules are testable without a repository.
fn restore_candidates(
    root: &Path,
    entries: &[atrium_backend::Entry],
    ignores: &[String],
    local_only: &[String],
    limit: usize,
) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for entry in entries {
        if entry.kind != "file" {
            continue;
        }
        let Some(rel) = safe_restore_path(&entry.path) else {
            continue;
        };
        if is_ignored_rel(&rel, ignores) || is_local_only(&rel, local_only) {
            continue;
        }
        let target = root.join(&rel);
        if target.exists() {
            continue;
        }
        out.push((rel, target));
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// Pull files that exist in the latest snapshot but not under `root`.
///
/// Additive only: existing files are never overwritten and nothing is deleted,
/// so a local edit or deletion can never be undone from here. Returns how many
/// files were restored.
fn restore_missing(
    repo: &atrium_backend::Repo,
    root: &Path,
    ignores: &[String],
    local_only: &[String],
    limit: usize,
) -> Result<u64> {
    let entries = repo.ls("latest")?;
    let mut restored = 0u64;
    for (rel, target) in restore_candidates(root, &entries, ignores, local_only, limit) {
        // Selection already checked this; re-check right before writing so a
        // file that appeared in the meantime is not overwritten either.
        if target.exists() {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        repo.restore(&format!("latest:{rel}"), &target)
            .with_context(|| format!("restoring {rel}"))?;
        restored += 1;
    }
    Ok(restored)
}

#[derive(Default)]
struct VolumeScan {
    files: Vec<(PathBuf, String)>,
    live: Vec<atrium_core::LiveEntry>,
}

/// Walk one Atrium root once: collect the file list for the change
/// fingerprint and the complete live manifest entries (files and folders).
fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn collect_volume_scan(root: &Path, ignores: &[String], local_only: &[String]) -> VolumeScan {
    let mut scan = VolumeScan::default();
    if root.is_file() {
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if !is_ignored_rel(&name, ignores) && !is_local_only(&name, local_only) {
            let meta = std::fs::metadata(root).ok();
            scan.files.push((root.to_path_buf(), name.clone()));
            scan.live.push(atrium_core::LiveEntry {
                path: name,
                kind: "file".into(),
                size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                mtime_ms: meta.as_ref().map(mtime_ms).unwrap_or(0),
            });
        }
        return scan;
    }
    if !root.is_dir() {
        return scan;
    }
    let ignore_patterns = ignores.to_vec();
    let local_patterns = local_only.to_vec();
    let walker = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let rel = e.path().strip_prefix(root).unwrap_or(e.path());
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            !is_ignored_rel(&rel_str, &ignore_patterns)
                && !is_local_only(&rel_str, &local_patterns)
        });
    for item in walker.flatten() {
        if item.depth() == 0 {
            continue;
        }
        let Ok(rel) = item.path().strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if is_ignored_rel(&rel_str, ignores) || is_local_only(&rel_str, local_only) {
            continue;
        }
        let ft = item.file_type();
        let meta = item.metadata().ok();
        let (kind, size) = if ft.is_dir() {
            ("dir", 0)
        } else if ft.is_file() {
            ("file", meta.as_ref().map(|m| m.len()).unwrap_or(0))
        } else if ft.is_symlink() {
            ("symlink", 0)
        } else {
            ("other", 0)
        };
        scan.live.push(atrium_core::LiveEntry {
            path: rel_str.clone(),
            kind: kind.into(),
            size,
            mtime_ms: meta.as_ref().map(mtime_ms).unwrap_or(0),
        });
        if ft.is_file() {
            scan.files.push((item.path().to_path_buf(), rel_str));
        }
    }
    scan
}

/// Cheap change detector: path, size and mtime. A snapshot is only taken when
/// this changes, so a quiet node does no work.
fn root_fingerprint(files: &[(PathBuf, String)]) -> String {
    use sha2::{Digest, Sha256};
    // Bump when the snapshot logic changes in a way that must re-snapshot even
    // if no file changed. v2: excludes were treated as an include whitelist,
    // so every earlier snapshot contains directories but no files.
    const FINGERPRINT_VERSION: &[u8] = b"atrium-fingerprint-v2";
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_VERSION);
    for (abs, rel) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        if let Ok(meta) = std::fs::metadata(abs) {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified() {
                if let Ok(age) = modified.duration_since(std::time::UNIX_EPOCH) {
                    hasher.update(age.as_millis().to_le_bytes());
                }
            }
        }
    }
    hex::encode(hasher.finalize())
}

/// Repository ids double as URL path segments and directory names on nodes.
fn repo_id_for(owner: &str) -> String {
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

/// Repository password derived from the node's data key. Shared with the
/// control plane so a portal unlock can open the same repository.
fn repo_password(data_key: &[u8], owner: &str) -> String {
    atrium_core::crypto::repo_password(data_key, owner)
}

/// Ask the control plane whether this node's owner is over their share.
/// Returns a human-readable reason when backups must stop.
async fn quota_blocked(client: &Client, control: &str, node_id: &str) -> Option<String> {
    let base = control.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let resp = client
        .get(format!("{base}/api/quota/node/{node_id}"))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let value: Value = resp.json().await.ok()?;
    if value["over"].as_bool().unwrap_or(false) {
        Some(format!(
            "Storage limit reached: {} used of {} allotted. Backups paused.",
            value["usage"].as_u64().unwrap_or(0),
            value["baseline"].as_u64().unwrap_or(0)
        ))
    } else {
        None
    }
}

/// Watch the Atrium roots with the platform filesystem-notification API.
/// Events are debounced for 500ms, then the agent loop is woken to publish a
/// live manifest and start a backup. A periodic 15s scan remains the fallback
/// for missed events.
fn start_fs_watcher(
    state: AppState,
    roots: Vec<PathBuf>,
) -> (Option<notify::RecommendedWatcher>, bool) {
    use notify::{RecursiveMode, Watcher};
    if roots.is_empty() {
        return (None, true);
    }
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let mut watcher = match notify::recommended_watcher(
        move |result: notify::Result<notify::Event>| match result {
            Ok(event) => {
                if matches!(event.kind, notify::EventKind::Access(_)) {
                    return;
                }
                let _ = tx.send(());
            }
            Err(err) => eprintln!("warning: filesystem watcher: {err}"),
        },
    ) {
        Ok(watcher) => watcher,
        Err(err) => {
            eprintln!("warning: filesystem watcher unavailable: {err}");
            return (None, false);
        }
    };
    let mut watched = 0usize;
    let mut failed = 0usize;
    for root in &roots {
        let mode = if root.is_dir() {
            RecursiveMode::Recursive
        } else if root.is_file() {
            RecursiveMode::NonRecursive
        } else {
            failed += 1;
            continue;
        };
        match watcher.watch(root, mode) {
            Ok(()) => {
                watched += 1;
                println!("watching {} for live changes", root.display());
            }
            Err(err) => {
                failed += 1;
                eprintln!("warning: watch {}: {err}", root.display());
            }
        }
    }
    if watched == 0 {
        return (None, failed == 0);
    }
    let callback_state = state.clone();
    let _ = std::thread::Builder::new()
        .name("atrium-fs-watch".into())
        .spawn(move || {
            while rx.recv().is_ok() {
                // Debounce 500ms of quiet, capped at 1.5s so continuous writes
                // cannot starve updates.
                let started = std::time::Instant::now();
                while started.elapsed() < std::time::Duration::from_millis(1500) {
                    if rx
                        .recv_timeout(std::time::Duration::from_millis(500))
                        .is_err()
                    {
                        break;
                    }
                }
                callback_state
                    .fs_dirty
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                callback_state.notify.notify_one();
            }
        });
    (Some(watcher), failed == 0)
}

/// Keep the filesystem watcher attached to the node's configured roots,
/// retrying missing roots periodically and rebuilding when the list changes.
async fn watch_roots_loop(state: AppState) {
    let mut current: Vec<PathBuf> = Vec::new();
    let mut _watcher: Option<notify::RecommendedWatcher> = None;
    let mut complete = false;
    loop {
        let roots: Vec<PathBuf> = {
            let rt = state.runtime.lock().await;
            rt.file
                .desired
                .personal_volumes
                .iter()
                .map(|vol| expand_tilde(&vol.path))
                .collect()
        };
        if roots != current || !complete {
            let (watcher, ok) = start_fs_watcher(state.clone(), roots.clone());
            _watcher = watcher;
            complete = ok;
            current = roots;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Keep the read-only Edge resolver running when desired config enables it.
/// The resolver has its own listener/router and never proxies to the local
/// control plane, so enabling/disabling it cannot loop or disrupt the mesh.
async fn edge_resolver_loop(state: AppState) {
    let rqlite_url = std::env::var("ATRIUM_RQLITE_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:4001".to_string());
    let rqlite_auth = std::env::var("ATRIUM_RQLITE_AUTH").unwrap_or_default();
    let mut active: Option<(String, tokio::task::JoinHandle<()>)> = None;

    loop {
        let (enabled, raw_bind) = {
            let rt = state.runtime.lock().await;
            (
                rt.file.desired.edge_enabled,
                rt.file.desired.edge_bind.trim().to_string(),
            )
        };
        let bind_str = if raw_bind.is_empty() {
            default_edge_bind()
        } else {
            raw_bind
        };
        if active
            .as_ref()
            .map(|(_, handle)| handle.is_finished())
            .unwrap_or(false)
        {
            active = None;
        }
        if !enabled {
            if let Some((_, handle)) = active.take() {
                handle.abort();
                let _ = handle.await;
            }
            let mut rt = state.runtime.lock().await;
            if rt.edge_running || rt.edge_bind != bind_str || rt.edge_error.is_some() {
                rt.edge_running = false;
                rt.edge_bind = bind_str;
                rt.edge_error = None;
            }
            drop(rt);
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        if let Some((bind, _)) = active.as_ref() {
            if bind == &bind_str {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            if let Some((_, handle)) = active.take() {
                handle.abort();
                let _ = handle.await;
            }
        }
        let bind = match bind_str.parse::<std::net::SocketAddr>() {
            Ok(bind) => bind,
            Err(err) => {
                let mut rt = state.runtime.lock().await;
                rt.edge_running = false;
                rt.edge_bind = bind_str;
                rt.edge_error = Some(format!("invalid edge bind: {err}"));
                drop(rt);
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let listener = match tokio::net::TcpListener::bind(bind).await {
            Ok(listener) => listener,
            Err(err) => {
                let mut rt = state.runtime.lock().await;
                rt.edge_running = false;
                rt.edge_bind = bind_str;
                rt.edge_error = Some(format!("bind edge resolver on {bind}: {err}"));
                drop(rt);
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let url = rqlite_url.clone();
        let auth = rqlite_auth.clone();
        let db = match tokio::task::spawn_blocking(move || {
            atrium_control::db::Db::connect(&url, &auth)
        })
        .await
        {
            Ok(Ok(db)) => db,
            Ok(Err(err)) => {
                let mut rt = state.runtime.lock().await;
                rt.edge_running = false;
                rt.edge_bind = bind_str;
                rt.edge_error = Some(format!("rqlite unavailable for edge resolver: {err:#}"));
                drop(rt);
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            Err(err) => {
                let mut rt = state.runtime.lock().await;
                rt.edge_running = false;
                rt.edge_bind = bind_str;
                rt.edge_error = Some(format!("edge resolver setup failed: {err}"));
                drop(rt);
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let router = atrium_control::resolver::resolver_router(
            atrium_control::resolver::ResolverState::new(db),
        );
        let task_state = state.clone();
        let log_bind = bind;
        let handle = tokio::spawn(async move {
            println!("atrium edge resolver listening on http://{log_bind}");
            if let Err(err) = axum::serve(listener, router).await {
                eprintln!("warning: edge resolver stopped: {err}");
                let mut rt = task_state.runtime.lock().await;
                rt.edge_running = false;
                rt.edge_error = Some(format!("edge resolver stopped: {err}"));
            }
        });
        {
            let mut rt = state.runtime.lock().await;
            rt.edge_running = true;
            rt.edge_bind = bind_str.clone();
            rt.edge_error = None;
        }
        active = Some((bind_str, handle));
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Snapshot every Atrium root whose contents changed since the last run.
///
/// A root is backed up as a restic snapshot of its physical directory, stored
/// under `/` so logical names never depend on where the node keeps its files.
/// There is no separate sync index: rustic's parent snapshots provide the
/// incremental behaviour and deduplication.
fn server_role() -> bool {
    matches!(
        std::env::var("ATRIUM_SERVER_ROLE")
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

async fn maybe_snapshot_roots(state: &AppState) {
    // In zero-trust server mode this process only serves metadata, routing
    // and storage; personal file sync/encryption belongs to Atrium clients.
    if server_role() {
        return;
    }
    let (
        desired,
        node_id,
        control_url,
        node_token,
        mut fingerprints,
        mut volume_sync,
        mut warnings,
        mut last_manifest_hash,
    ) = {
        let mut rt = state.runtime.lock().await;
        let now = std::time::Instant::now();
        let since_scan = rt.last_sync.map(|t| now.duration_since(t));
        let regular_due = since_scan.map(|d| d.as_secs() >= 15).unwrap_or(true);
        let dirty = state
            .fs_dirty
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        let watcher_due = dirty && since_scan.map(|d| d.as_millis() >= 800).unwrap_or(true);
        if !regular_due && !watcher_due {
            if dirty {
                state
                    .fs_dirty
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            return;
        }
        rt.last_sync = Some(now);
        (
            rt.file.desired.clone(),
            rt.file.id.clone(),
            rt.file.control_url.clone(),
            rt.file.node_token.clone(),
            rt.file.root_fingerprints.clone(),
            rt.file.volume_sync.clone(),
            rt.file.reconcile_warnings.clone(),
            rt.last_manifest_hash.clone(),
        )
    };
    let last_prune_ms = state.runtime.lock().await.file.last_prune_ms;

    // Drop sync state for volumes that no longer exist, so the UI does not
    // keep showing an error from a folder nobody backs up now.
    {
        let paths: Vec<String> = desired
            .personal_volumes
            .iter()
            .map(|vol| vol.path.clone())
            .collect();
        let mut rt = state.runtime.lock().await;
        let before = rt.file.volume_sync.len();
        rt.file
            .volume_sync
            .retain(|path, _| paths.iter().any(|p| p == path));
        if rt.file.volume_sync.len() != before {
            let _ = save_file(&rt.path, &rt.file);
        }
    }

    let coord = desired
        .coordinator_url
        .trim()
        .trim_end_matches('/')
        .to_string();
    let owner = {
        let owner = desired.owner.trim();
        if owner.is_empty() {
            "default"
        } else {
            owner
        }
    };
    let repo_id = repo_id_for(owner);
    let local_only = desired.local_only.clone();
    let quota_reason = quota_blocked(&state.client, &control_url, &node_id).await;
    let key = load_node_key().map(|(key, _id)| key);
    let node = hostname();
    let mut snapshotted = false;
    let mut prune_target: Option<(atrium_backend::FleetConfig, String)> = None;

    // Walk each root once. The live manifest is published before backups start
    // so the portal can show new files as "local" while the upload runs.
    let scans: Vec<VolumeScan> = desired
        .personal_volumes
        .iter()
        .map(|vol| {
            let root = expand_tilde(&vol.path);
            collect_volume_scan(&root, &vol.ignore, &local_only)
        })
        .collect();
    if let Some(key) = key.as_ref() {
        if !control_url.is_empty() {
            let mut by_path: BTreeMap<String, atrium_core::LiveEntry> = BTreeMap::new();
            for entry in scans.iter().flat_map(|scan| scan.live.iter()) {
                match by_path.get(&entry.path) {
                    Some(existing) if existing.kind == "dir" || entry.kind != "dir" => {}
                    _ => {
                        by_path.insert(entry.path.clone(), entry.clone());
                    }
                }
            }
            let manifest = atrium_core::LiveManifest {
                version: 1,
                entries: by_path.into_values().collect(),
            };
            if let Ok(bytes) = serde_json::to_vec(&manifest) {
                let manifest_hash = atrium_core::hash_bytes(&bytes);
                let publish_hash = atrium_core::hash_bytes(
                    format!(
                        "{}:{}:{}:{}",
                        atrium_core::hash_bytes(key),
                        owner.trim(),
                        node_id.trim(),
                        manifest_hash
                    )
                    .as_bytes(),
                );
                if publish_hash != last_manifest_hash {
                    match atrium_core::crypto::seal_live_manifest(key, owner, &node_id, &bytes) {
                        Ok(sealed) => {
                            let payload = atrium_core::crypto::b64(&sealed);
                            match publish_live_manifest(
                                &state.client,
                                &control_url,
                                &node_id,
                                node_token.as_deref(),
                                &payload,
                            )
                            .await
                            {
                                Ok(()) => last_manifest_hash = publish_hash,
                                Err(err) => eprintln!("warning: publish live manifest: {err:#}"),
                            }
                        }
                        Err(err) => eprintln!("warning: encrypt live manifest: {err:#}"),
                    }
                }
            }
        }
    }

    for (index, vol) in desired.personal_volumes.iter().enumerate() {
        let root = expand_tilde(&vol.path);
        let entry = volume_sync.entry(vol.path.clone()).or_default();
        let now = atrium_core::now_ms();

        if let Some(reason) = &quota_reason {
            entry.state = "error".into();
            entry.last_error = Some(reason.clone());
            entry.last_sync_ms = now;
            continue;
        }
        if !root.is_dir() {
            entry.state = "error".into();
            entry.last_error = Some(format!("{} is not a directory", root.display()));
            entry.last_sync_ms = now;
            continue;
        }
        let Some(key) = key.as_ref() else {
            entry.state = "error".into();
            entry.last_error = Some(
                "Encryption is not set up for this user. Create a key in Preferences, then download the node key and save it on this node.".into(),
            );
            entry.last_sync_ms = now;
            continue;
        };
        if coord.is_empty() {
            entry.state = "error".into();
            entry.last_error = Some("coordinator_url is empty".into());
            entry.last_sync_ms = now;
            continue;
        }

        let fingerprint = root_fingerprint(&scans[index].files);
        if fingerprints.get(&vol.path) == Some(&fingerprint) {
            if entry.state.is_empty() {
                entry.state = "ok".into();
            }
            // The root has not changed, so nothing was restored this tick; a
            // restore-missing warning from an earlier failed pass is stale and
            // must not stick around forever.
            let prefix = format!("restore missing {}:", vol.path);
            set_warning(&mut warnings, &prefix, None);
            continue;
        }

        let password = repo_password(key, owner);
        let config = atrium_backend::FleetConfig::new(repo_id.clone(), coord.clone(), owner);
        let source = root.clone();
        let label = format!("root:{}", vol.name);
        let mut excludes = vol.ignore.clone();
        excludes.extend(local_only.iter().cloned());
        let host = node.clone();
        let restore_ignores = vol.ignore.clone();
        let restore_local_only = local_only.clone();
        let prune_config = config.clone();
        let prune_password = password.clone();
        let outcome = tokio::task::spawn_blocking(
            move || -> Result<(atrium_backend::SnapshotInfo, Result<u64>)> {
                let repo =
                    atrium_backend::Repo::open_or_init_fleet(config, &password)?;
                let mut spec = atrium_backend::BackupSpec::root(&source, host);
                spec.label = label;
                spec.tags = vec!["atrium".into(), format!("root:{}", source.display())];
                spec.excludes = excludes;
                let snapshot = repo.backup(&spec)?;
                // Restore missing files into the same root. This is additive:
                // existing files are skipped, nothing is ever deleted.
                let restored = restore_missing(
                    &repo,
                    &source,
                    &restore_ignores,
                    &restore_local_only,
                    RESTORE_MISSING_LIMIT,
                );
                Ok((snapshot, restored))
            },
        )
        .await;

        entry.last_sync_ms = now;
        match outcome {
            Ok(Ok((snapshot, restored))) => {
                entry.state = "ok".into();
                entry.file_count = snapshot.files;
                entry.pending_count = 0;
                entry.error_count = 0;
                entry.last_error = None;
                fingerprints.insert(vol.path.clone(), fingerprint);
                snapshotted = true;
                prune_target = Some((prune_config, prune_password));
                let prefix = format!("restore missing {}:", vol.path);
                match restored {
                    Ok(count) => {
                        entry.restored_count = count;
                        entry.last_restore_ms = now;
                        set_warning(&mut warnings, &prefix, None);
                    }
                    Err(err) => {
                        // The snapshot itself worked, so keep the root "ok" and
                        // report the restore as a warning. The next changed
                        // snapshot retries the pass.
                        let message = format!("restore missing {}: {err:#}", vol.path);
                        eprintln!("warning: {message}");
                        set_warning(&mut warnings, &prefix, Some(message));
                    }
                }
            }
            Ok(Err(err)) => {
                entry.state = "error".into();
                entry.error_count = 1;
                entry.last_error = Some(format!("{err:#}"));
            }
            Err(err) => {
                entry.state = "error".into();
                entry.error_count = 1;
                entry.last_error = Some(format!("backup task failed: {err}"));
            }
        }
    }

    let now = atrium_core::now_ms();
    let retention_failed_before = warnings.iter().any(|w| w.starts_with("retention:"));
    let prune_due = (snapshotted
        && (last_prune_ms == 0 || now.saturating_sub(last_prune_ms) >= PRUNE_INTERVAL_MS))
        || retention_failed_before;
    if prune_target.is_none() && (prune_due || retention_failed_before) {
        if let Some(key) = key.as_ref() {
            if !coord.is_empty() {
                prune_target = Some((
                    atrium_backend::FleetConfig::new(repo_id.clone(), coord.clone(), owner),
                    repo_password(key, owner),
                ));
            }
        }
    }
    {
        let mut rt = state.runtime.lock().await;
        rt.file.volume_sync = volume_sync;
        rt.file.root_fingerprints = fingerprints;
        rt.file.reconcile_warnings = warnings;
        rt.file.last_reconcile_ms = now;
        rt.last_manifest_hash = last_manifest_hash;
        let _ = save_file(&rt.path, &rt.file);
    }

    if prune_due {
        if let Some((config, password)) = prune_target {
            run_retention(state, config, password).await;
        }
    }
}

/// Apply retention to the owner's repository after a successful snapshot.
///
/// Runs at most once a day. Failures never fail the backup and never remove
/// extra snapshots: they become a warning, and `last_prune_ms` is still
/// recorded so a lease conflict is retried tomorrow instead of every tick.
async fn run_retention(state: &AppState, config: atrium_backend::FleetConfig, password: String) {
    let outcome = tokio::task::spawn_blocking(move || -> Result<atrium_backend::ForgetReport> {
        let repo = atrium_backend::Repo::open_fleet(config, &password)?;
        repo.forget_and_prune(&retention_policy())
    })
    .await;
    let warning = match outcome {
        Ok(Ok(report)) => {
            if !report.removed.is_empty() {
                println!("retention: forgot {} old snapshot(s)", report.removed.len());
            }
            None
        }
        Ok(Err(err)) => Some(format!("retention: {err:#}")),
        Err(err) => Some(format!("retention task failed: {err}")),
    };
    if let Some(message) = &warning {
        eprintln!("warning: {message}");
    }
    let mut rt = state.runtime.lock().await;
    set_warning(&mut rt.file.reconcile_warnings, "retention:", warning);
    rt.file.last_prune_ms = atrium_core::now_ms();
    let _ = save_file(&rt.path, &rt.file);
}

async fn compute_sync_summary(state: &AppState, snap: &Snapshot) -> Value {
    let coord = snap
        .desired
        .coordinator_url
        .trim()
        .trim_end_matches('/')
        .to_string();
    let mut warnings: Vec<String> = snap.reconcile_warnings.clone();
    let mut online_nodes = 0usize;
    let mut distinct_locations = 0usize;
    let mut repository_bytes = 0u64;
    if !coord.is_empty() {
        if let Ok(resp) = state
            .client
            .get(format!("{coord}/api/status"))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            if let Ok(v) = resp.json::<Value>().await {
                online_nodes = v.get("online_nodes").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                distinct_locations = v
                    .get("distinct_locations")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0) as usize;
                repository_bytes = v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                if let Some(list) = v.get("warnings").and_then(|x| x.as_array()) {
                    for w in list {
                        if let Some(s) = w.as_str() {
                            if !warnings.contains(&s.to_string()) {
                                warnings.push(s.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    let volumes: Vec<Value> = snap
        .desired
        .personal_volumes
        .iter()
        .map(|vol| {
            let st = snap.volume_sync.get(&vol.path).cloned().unwrap_or_default();
            json!({
                "path": vol.path,
                "kind": vol.kind,
                "owner": vol.owner,
                "state": if st.state.is_empty() { "pending" } else { &st.state },
                "last_sync_ms": st.last_sync_ms,
                "file_count": st.file_count,
                "error_count": st.error_count,
                "last_error": st.last_error,
                "restored_count": st.restored_count,
                "last_restore_ms": st.last_restore_ms,
            })
        })
        .collect();
    let errors: u64 = snap.volume_sync.values().map(|s| s.error_count).sum();
    let overall = if errors > 0 {
        "error"
    } else if snap.desired.personal_volumes.is_empty() {
        "disabled"
    } else if snap.last_reconcile_ms == 0 {
        "pending"
    } else {
        "synced"
    };
    json!({
        "state": overall,
        "last_sync_ms": snap.last_reconcile_ms,
        "last_reconcile_ms": snap.last_reconcile_ms,
        "volumes": volumes,
        "volume_sync": snap.volume_sync,
        "warnings": warnings,
        "replicas": {
            "online_nodes": online_nodes,
            "distinct_locations": distinct_locations,
            "repository_bytes": repository_bytes,
        },
        "error_count": errors,
    })
}

fn pending_upgrade(desired: &Option<UpgradeRequest>, last: u64) -> Option<UpgradeRequest> {
    desired
        .clone()
        .filter(|request| request.requested_at > last)
}

/// Restart so the replaced binary is the one running.
///
/// Linux relies on systemd (`Restart=always`). On Windows the AtriumNode
/// service supervisor restarts this child automatically after it exits.
/// Older scheduled-task installs are repaired/migrated by the installer.
#[cfg_attr(not(windows), allow(dead_code))]
fn ensure_windows_run_loop(config_path: &Path) {
    let Some(dir) = config_path.parent() else {
        return;
    };
    let script = dir.join("run-node.cmd");
    let Ok(text) = std::fs::read_to_string(&script) else {
        return;
    };
    if text.contains(":loop") && text.contains("goto loop") {
        return;
    }
    let run_line = text
        .lines()
        .find(|line| line.contains("--config") && line.contains(" run"))
        .map(str::trim)
        .map(str::to_string)
        .unwrap_or_else(|| {
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| "atrium.exe".to_string());
            let log = dir.join("service.log");
            format!(
                "\"{exe}\" --config \"{}\" run >> \"{}\" 2>&1",
                config_path.display(),
                log.display()
            )
        });
    let updated = format!(
        "@echo off\r\ncd /d \"{}\"\r\n:loop\r\n{}\r\nping -n 3 127.0.0.1 >NUL\r\ngoto loop\r\n",
        dir.display(),
        run_line
    );
    if std::fs::write(&script, updated).is_ok() {
        println!("updated {} with restart loop", script.display());
    }
}

fn restart_after_upgrade(config_path: &Path) -> ! {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

        // Give the scheduled-task run-node.cmd loop time to restart a
        // supervised node; if no atrium.exe is running after 5s (older installs
        // with a single-shot task), launch the new binary directly from a
        // detached helper that survives the parent task/process exit.
        let exe = std::env::current_exe()
            .map(|p| {
                let text = p.to_string_lossy().to_string();
                text.strip_suffix(" (deleted)").unwrap_or(&text).to_string()
            })
            .unwrap_or_else(|_| "atrium.exe".to_string());
        let dir = config_path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let helper = format!(
            "ping -n 6 127.0.0.1 >NUL & tasklist /FI \"IMAGENAME eq atrium.exe\" 2>NUL | find /I \"atrium.exe\" >NUL || start \"\" /D \"{}\" \"{}\" --config \"{}\" run",
            dir,
            exe,
            config_path.display()
        );
        let spawn = |flags: u32| {
            let mut cmd = std::process::Command::new("cmd");
            // raw_arg avoids MSVC-style argument quoting, which cmd.exe does
            // not interpret; the helper string above already has cmd quoting.
            cmd.arg("/C").raw_arg(&helper).creation_flags(flags);
            cmd.spawn()
        };
        if spawn(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB).is_err()
            && spawn(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).is_err()
        {
            let _ = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "ping -n 3 127.0.0.1 >NUL & sc.exe start AtriumNode",
                ])
                .spawn();
        }
    }
    let _ = config_path;
    println!("restarting to use the new binary");
    std::process::exit(0)
}

static UPGRADE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Download and install the requested release, report the result, then restart.
async fn perform_upgrade(state: &AppState, request: UpgradeRequest) {
    if UPGRADE_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        return;
    }
    let config_path = {
        let mut rt = state.runtime.lock().await;
        // Persist before attempting so a failure cannot retry every 2 seconds.
        rt.file.last_upgrade_at = request.requested_at;
        let _ = save_file(&rt.path, &rt.file);
        rt.path.clone()
    };
    println!("remote upgrade requested");
    // Publish progress so the portal can explain a slow download/restart.
    {
        let snap = snapshot_reap(state).await;
        let progress = json!({
            "requested_at": request.requested_at,
            "channel": request.channel,
            "from": atrium_server::version::VERSION,
            "phase": "downloading",
            "finished": false,
        });
        state.runtime.lock().await.last_upgrade = Some(progress.clone());
        let _ = post_status(
            &state.client,
            snap.control_url.trim_end_matches('/'),
            &snap.id,
            &snap,
            None,
            None,
            None,
            Some(&progress),
        )
        .await;
    }
    let info = atrium_server::version::check_update(
        &state.client,
        atrium_server::version::DEFAULT_REPO,
        atrium_server::version::VERSION,
    )
    .await;
    let target = info["latest"].as_str().unwrap_or("").to_string();
    let result = if info["checked"].as_bool() == Some(true)
        && info["update_available"].as_bool() == Some(false)
    {
        Err("already on the newest build for this channel; not downgrading".to_string())
    } else {
        atrium_server::version::replace_current_binary(atrium_server::version::DEFAULT_REPO).await
    };
    let snap = snapshot_reap(state).await;
    let payload = match &result {
        Ok(path) => json!({
            "requested_at": request.requested_at,
            "channel": request.channel,
            "from": atrium_server::version::VERSION,
            "to": if target.is_empty() { Value::Null } else { json!(target) },
            "phase": "restarting",
            "finished": true,
            "ok": true,
            "version": atrium_server::version::VERSION,
            "path": path.display().to_string(),
        }),
        Err(err) => json!({
            "requested_at": request.requested_at,
            "channel": request.channel,
            "from": atrium_server::version::VERSION,
            "to": if target.is_empty() { Value::Null } else { json!(target) },
            "phase": "failed",
            "finished": true,
            "ok": false,
            "error": err,
        }),
    };
    state.runtime.lock().await.last_upgrade = Some(payload.clone());
    let _ = post_status(
        &state.client,
        snap.control_url.trim_end_matches('/'),
        &snap.id,
        &snap,
        None,
        result.as_ref().err().map(String::as_str),
        None,
        Some(&payload),
    )
    .await;
    match result {
        Ok(path) => {
            // Stop the storage child before exiting. std::process::exit skips
            // destructors, and on Windows the orphaned child would keep port
            // 7363 bound across the restart so the new node could not start.
            {
                let mut rt = state.runtime.lock().await;
                stop_child(&mut rt.child).await;
                rt.active = None;
                rt.node_registered = false;
                rt.file.last_upgrade_failed_at = 0;
                let _ = save_file(&rt.path, &rt.file);
            }
            println!("upgraded {}; restarting", path.display());
            restart_after_upgrade(&config_path);
        }
        Err(err) => {
            eprintln!("upgrade failed: {err}");
            let mut rt = state.runtime.lock().await;
            rt.last_error = Some(format!("upgrade failed: {err}"));
            rt.file.last_upgrade_failed_at = atrium_core::now_ms();
            let _ = save_file(&rt.path, &rt.file);
            UPGRADE_IN_PROGRESS.store(false, Ordering::SeqCst);
        }
    }
}

async fn agent_iteration(state: &AppState) {
    let snap = snapshot_reap(state).await;

    let upgrade = {
        let rt = state.runtime.lock().await;
        pending_upgrade(&rt.file.desired.upgrade, rt.file.last_upgrade_at)
    };
    if let Some(request) = upgrade {
        perform_upgrade(state, request).await;
        return;
    }

    let control = snap.control_url.trim().trim_end_matches('/').to_string();
    if !state.runtime.lock().await.control_registered {
        let file = state.runtime.lock().await.file.clone();
        match register_agent(&state.client, &control, &file).await {
            Ok((desired, node_token)) => {
                let mut rt = state.runtime.lock().await;
                let mut desired = desired;
                normalize_desired(&mut desired);
                if node_token.is_some() {
                    rt.file.node_token = node_token;
                    let _ = save_file(&rt.path, &rt.file);
                }
                if !rt.file.local_dirty && desired != rt.file.desired {
                    rt.file.desired = desired;
                    let _ = save_file(&rt.path, &rt.file);
                }
                rt.control_registered = true;
            }
            // Try again next tick; posting status would just 404.
            Err(_) => return,
        }
    }
    let mut error = snap.last_error.clone();

    if snap.local_dirty {
        match push_desired(&state.client, &control, &snap.id, &snap.desired, snap.node_token.as_deref()).await {
            Ok(()) => {
                let mut rt = state.runtime.lock().await;
                if rt.file.desired == snap.desired {
                    rt.file.local_dirty = false;
                    if let Err(e) = save_file(&rt.path, &rt.file) {
                        eprintln!("warning: save node config: {e}");
                    }
                }
            }
            Err(e) => error = Some(format!("control plane update failed: {e:#}")),
        }
    }

    let stats = if snap.running {
        fetch_stats(&state.client, &snap.desired).await
    } else {
        None
    };
    let sync_summary = compute_sync_summary(state, &snap).await;

    let (central_desired, reply_command, reply_key) = match post_status(
        &state.client,
        &control,
        &snap.id,
        &snap,
        stats.as_ref(),
        error.as_deref(),
        Some(&sync_summary),
        None,
    )
    .await
    {
        Ok(reply) => (reply.desired, reply.command, reply.key_push),
        Err(e) => {
            let message = format!("{e:#}");
            // The account setup / mesh bootstrap can clear the node row (for
            // example the coordinator's own registration from first boot).
            // Register again instead of reporting 404 forever.
            if message.contains("not registered")
                || message.to_lowercase().contains("invalid node token")
            {
                // The node row/token may have been replaced (for example after
                // a reinstall or fresh mesh). Re-register with the stored join
                // token to refresh the node token instead of staying offline.
                state.runtime.lock().await.control_registered = false;
            }
            eprintln!("warning: control plane unreachable: {e}");
            (None, None, None)
        }
    };

    // One-shot commands delivered by the control plane with the status reply.
    if reply_command.is_some() || reply_key.is_some() {
        let mut rt = state.runtime.lock().await;
        if let Some(command) = reply_command {
            let requested_at = command["requested_at"].as_u64().unwrap_or(0);
            let action = command["action"].as_str().unwrap_or("").to_string();
            if requested_at != 0 && requested_at != rt.last_command_at {
                rt.last_command_at = requested_at;
                let ok = match action.as_str() {
                    "start" => {
                        rt.paused = false;
                        true
                    }
                    "stop" => {
                        rt.paused = true;
                        stop_child(&mut rt.child).await;
                        rt.active = None;
                        rt.node_registered = false;
                        true
                    }
                    "restart" => {
                        rt.paused = false;
                        stop_child(&mut rt.child).await;
                        rt.active = None;
                        rt.node_registered = false;
                        true
                    }
                    _ => false,
                };
                rt.command_result = Some(json!({
                    "requested_at": requested_at,
                    "action": action,
                    "ok": ok,
                }));
            }
        }
        if let Some(push) = reply_key {
            let requested_at = push["requested_at"].as_u64().unwrap_or(0);
            if requested_at != 0 && requested_at != rt.last_key_push_at {
                rt.last_key_push_at = requested_at;
                let key_id = push["key_id"].as_str().unwrap_or("node").to_string();
                let key = push["key"].as_str().unwrap_or("").to_string();
                let ok = write_node_key(&key_id, &key).is_ok();
                if ok {
                    rt.node_key_id = Some(key_id.clone());
                    state
                        .fs_dirty
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    state.notify.notify_one();
                }
                rt.key_result = Some(json!({
                    "requested_at": requested_at,
                    "ok": ok,
                    "key_id": key_id,
                }));
            }
        }
    }

    let need_register;
    {
        let mut rt = state.runtime.lock().await;
        if rt.last_error != error {
            rt.last_error = error;
        }
        if !rt.file.local_dirty {
            if let Some(central) = central_desired {
                if central != rt.file.desired {
                    let mut central = central;
                    normalize_desired(&mut central);
                    rt.file.desired = central;
                    if let Err(e) = save_file(&rt.path, &rt.file) {
                        eprintln!("warning: save node config: {e}");
                    }
                    state
                        .fs_dirty
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    state.notify.notify_one();
                }
            }
        }
        let desired = rt.file.desired.clone();
        ensure_atrium_roots(&desired);
        // Server component does not run the storage child; storage is its own
        // component/service (even when colocated on the same machine).
        let want_node = !server_role()
            && desired.enabled
            && !rt.paused
            && !desired.storage_volumes.is_empty();
        let child_running = rt.child.is_some();
        if want_node {
            if rt.active.as_ref() != Some(&desired) {
                stop_child(&mut rt.child).await;
                rt.active = Some(desired.clone());
                rt.node_registered = false;
                rt.last_error = None;
                match start_node(&desired, &rt.log_path).await {
                    Ok(child) => rt.child = Some(child),
                    Err(e) => rt.last_error = Some(format!("failed to start atrium: {e:#}")),
                }
            } else if !child_running {
                match start_node(&desired, &rt.log_path).await {
                    Ok(child) => {
                        rt.child = Some(child);
                        rt.node_registered = false;
                        rt.last_error = None;
                    }
                    Err(e) => rt.last_error = Some(format!("failed to start atrium: {e:#}")),
                }
            }
        } else if child_running {
            stop_child(&mut rt.child).await;
            rt.active = None;
            rt.node_registered = false;
        } else if rt.active.is_some() {
            rt.active = None;
        }
        need_register = want_node && rt.child.is_some() && !rt.node_registered;
    }

    if need_register {
        let desired = state.runtime.lock().await.file.desired.clone();
        match register_with_coordinator(&state.client, &desired).await {
            Ok(()) => {
                let mut rt = state.runtime.lock().await;
                if rt.file.desired == desired {
                    rt.node_registered = true;
                    rt.last_error = None;
                }
            }
            Err(e) => {
                let mut rt = state.runtime.lock().await;
                rt.last_error = Some(format!("coordinator registration failed: {e:#}"));
            }
        }
    }
    maybe_snapshot_roots(state).await;
}





























async fn serve_static(_state: &AppState, uri_path: &str) -> Response {
    let trimmed = uri_path.trim_start_matches('/');
    if trimmed.contains("..") || trimmed.contains('\\') {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(rest) = trimmed.strip_prefix("assets/") {
        if rest.contains('/') {
            return StatusCode::NOT_FOUND.into_response();
        }
        let bytes = atrium_server::assets::read_static(std::path::Path::new(""), trimmed);
        return match bytes {
            Some(bytes) => (
                [(header::CONTENT_TYPE, atrium_server::assets::mime_for(rest))],
                Body::from(bytes),
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    // Root-level files (favicon.svg/png/ico, apple-touch-icon.png, …) are
    // served with their real MIME types; every other path falls back to the SPA.
    if !trimmed.is_empty() {
        if let Some(bytes) = atrium_server::assets::read_static(std::path::Path::new(""), trimmed) {
            return (
                [(header::CONTENT_TYPE, atrium_server::assets::mime_for(trimmed))],
                Body::from(bytes),
            )
                .into_response();
        }
    }
    let bytes = atrium_server::assets::read_static(std::path::Path::new(""), "index.html");
    match bytes {
        Some(bytes) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
                (header::PRAGMA, "no-cache"),
            ],
            Body::from(bytes),
        )
            .into_response(),
        None => api_error(StatusCode::INTERNAL_SERVER_ERROR, "embedded web UI missing"),
    }
}

async fn fallback_handler(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // API, installers and release downloads belong to the mesh control plane;
    // the UI bundle is served from the node's cache.
    let mesh_path = uri.path().starts_with("/api/") || uri.path().starts_with("/downloads/");
    if mesh_path {
        let mesh = state
            .mesh
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(mesh) = mesh {
            return dispatch_in_process(mesh, method, uri, headers, body).await;
        }
        if state.in_process_mesh {
            // Never proxy to ourselves while the mesh is still starting: that
            // recursion would exhaust file descriptors.
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The control plane is starting; try again in a moment.",
            );
        }
        return proxy_to_control(&state, method, uri, headers, body).await;
    }
    serve_static(&state, uri.path()).await
}

/// Forward a request to the in-process mesh router (no HTTP hop).
async fn dispatch_in_process(
    mesh: axum::Router,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    use tower::ServiceExt;
    let mut request = match axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body.to_vec()))
    {
        Ok(req) => req,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, format!("bad request: {e}")),
    };
    *request.headers_mut() = headers;
    match mesh.oneshot(request).await {
        Ok(response) => response,
        Err(err) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("in-process mesh dispatch failed: {err}"),
        ),
    }
}

async fn proxy_to_control(
    state: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let control = state
        .runtime
        .lock()
        .await
        .file
        .control_url
        .trim_end_matches('/')
        .to_string();
    let path_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());
    let url = format!("{control}{path_query}");
    let req_method = match reqwest::Method::from_bytes(method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "Unsupported method"),
    };
    let mut builder = state
        .client
        .request(req_method, url)
        .timeout(Duration::from_secs(15));
    for (name, value) in headers.iter() {
        let name_str = name.as_str();
        if matches!(
            name_str,
            "host" | "content-length" | "connection" | "transfer-encoding" | "accept-encoding"
        ) {
            continue;
        }
        if let Ok(v) = value.to_str() {
            builder = builder.header(name_str, v);
        }
    }
    let response = match builder.body(body.to_vec()).send().await {
        Ok(resp) => resp,
        Err(e) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                format!("control plane unreachable: {e}"),
            )
        }
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut out_headers = HeaderMap::new();
    for (name, value) in response.headers() {
        let name_str = name.as_str();
        if matches!(
            name_str,
            "content-length" | "content-encoding" | "transfer-encoding" | "connection"
        ) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            header::HeaderName::from_bytes(name_str.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            out_headers.append(hn, hv);
        }
    }
    let bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                format!("control plane response failed: {e}"),
            )
        }
    };
    (status, out_headers, Body::from(bytes)).into_response()
}










fn volume_root_name(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("volume")
        .to_string()
}





/// Bind a node that no account owns yet to the first user who signs in on it.
///
/// The installer leaves the owner empty (or `default`); the local UI is
/// loopback-only, so this is the machine's own user claiming its node. A
/// node that already belongs to someone else is never reassigned.

/// Install the downloaded node key on this machine (loopback-only UI).


async fn local_version_handler() -> Json<Value> {
    // For a remote node's local UI this endpoint identifies the binary that
    // served its embedded UI bundle. Auto-refresh compares it with the page's
    // baked build version so a node upgrade reloads the browser once.
    Json(atrium_server::version::version_payload())
}

fn local_router(state: AppState) -> Router {
    // Every API route is the in-process control plane (or the remote control
    // plane via fallback_handler); the node has no special local-only API
    // except the local UI build version used for automatic refresh.
    Router::new()
        .route("/api/version", get(local_version_handler))
        .fallback(fallback_handler)
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(state)
}

fn build_inprocess_mesh(coordinator_url: &str) -> Result<axum::Router> {
    let data_dir = if let Ok(dir) = std::env::var("ATRIUM_APP_DIR") {
        PathBuf::from(dir)
    } else {
        home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".atrium")
            .join("control")
    };
    let state = atrium_control::state_from_env(data_dir, coordinator_url.to_string())?;
    Ok(atrium_control::router(state))
}

/// Bind the node UI, falling back to the next free port when the requested
/// one is taken (e.g. the same machine also runs `atrium control` on 7361).
async fn bind_ui(requested: SocketAddr) -> Result<(tokio::net::TcpListener, SocketAddr)> {
    match tokio::net::TcpListener::bind(requested).await {
        Ok(listener) => Ok((listener, requested)),
        Err(err) => {
            // Keep clear of the coordinator (7362) and node blob ports (7363+).
            for port in 7370..=7399u16 {
                let candidate = SocketAddr::new(requested.ip(), port);
                if let Ok(listener) = tokio::net::TcpListener::bind(candidate).await {
                    println!(
                        "note: {requested} is in use ({err}); node UI on http://{candidate}"
                    );
                    return Ok((listener, candidate));
                }
            }
            Err(err).with_context(|| format!("bind local web UI on {requested}"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Probe active peers every ~30s over Tailscale and report successful RTTs so
/// the Map page can show per-node latency. Failures are omitted, not retried
/// aggressively, and each cycle replaces this node's previous samples.
async fn latency_loop(state: AppState) {
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut warned = false;
    loop {
        let (enabled, node_id, control, token) = {
            let rt = state.runtime.lock().await;
            (
                rt.file.desired.enabled,
                rt.file.id.clone(),
                rt.file.control_url.trim().trim_end_matches('/').to_string(),
                rt.file.node_token.clone(),
            )
        };
        if enabled && !control.is_empty() && !node_id.is_empty() {
            match latency::fetch_peers(&state.client, &control, &node_id, token.as_deref()).await {
                Ok(peers) => {
                    let samples = latency::probe_peers(&state.client, &peers).await;
                    match latency::report_samples(
                        &state.client,
                        &control,
                        &node_id,
                        token.as_deref(),
                        &samples,
                    )
                    .await
                    {
                        Ok(()) => warned = false,
                        Err(err) => {
                            if !warned {
                                eprintln!("warning: latency report failed: {err:#}");
                                warned = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    if !warned {
                        eprintln!("warning: latency peer discovery failed: {err:#}");
                        warned = true;
                    }
                }
            }
        }
        tokio::time::sleep(latency::LATENCY_INTERVAL).await;
    }
}

/// Check for a newer stable release and apply it without waiting for an
/// administrator to click Upgrade. Nodes stagger their checks so a release
/// does not restart the whole mesh at exactly the same moment.
async fn auto_upgrade_loop(state: AppState) {
    if !auto_upgrade_enabled() {
        state.runtime.lock().await.auto_upgrade = json!({
            "enabled": false,
            "state": "disabled",
            "reason": "ATRIUM_AUTO_UPGRADE=0",
        });
        return;
    }
    // Local/dev builds must never chase a release they are not part of.
    if !atrium_server::version::VERSION
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
    {
        state.runtime.lock().await.auto_upgrade = json!({
            "enabled": true,
            "state": "skipped",
            "reason": "local/dev build",
        });
        return;
    }
    let node_id = state.runtime.lock().await.file.id.clone();
    let interval = 10 * 60 + (stable_hash(&node_id) % 120) as u64;
    let initial = 60 + (stable_hash(&node_id) % 240) as u64;
    let now_secs = || atrium_core::now_ms() as f64 / 1000.0;
    {
        let mut rt = state.runtime.lock().await;
        rt.auto_upgrade = json!({
            "enabled": true,
            "state": "waiting",
            "interval_secs": interval,
            "last_check_at": 0.0,
            "next_check_at": now_secs() + initial as f64,
        });
    }
    tokio::time::sleep(Duration::from_secs(initial)).await;
    loop {
        {
            let rt = state.runtime.lock().await;
            let last = rt.file.last_upgrade_failed_at;
            let now = atrium_core::now_ms();
            // Do not retry a failed download every few minutes. Successful
            // upgrades restart with a newer version and should pick up the
            // next release on the normal cadence.
            if last != 0 && now.saturating_sub(last) < 60 * 60 * 1000 {
                drop(rt);
                let mut rt = state.runtime.lock().await;
                let mut status = rt.auto_upgrade.clone();
                if let Some(obj) = status.as_object_mut() {
                    obj.insert("state".into(), json!("cooldown"));
                    obj.insert("next_check_at".into(), json!(now_secs() + interval as f64));
                    obj.insert("reason".into(), json!("previous upgrade failed; retrying later"));
                }
                rt.auto_upgrade = status;
                drop(rt);
                tokio::time::sleep(Duration::from_secs(interval)).await;
                continue;
            }
        }
        let check_started = now_secs();
        {
            let mut rt = state.runtime.lock().await;
            let mut status = rt.auto_upgrade.clone();
            if let Some(obj) = status.as_object_mut() {
                obj.insert("state".into(), json!("checking"));
                obj.insert("last_check_at".into(), json!(check_started));
            }
            rt.auto_upgrade = status;
        }
        let info = atrium_server::version::check_update(
            &state.client,
            atrium_server::version::DEFAULT_REPO,
            atrium_server::version::VERSION,
        )
        .await;
        let checked = info["checked"].as_bool() == Some(true);
        let latest = info["latest"].as_str().unwrap_or("").to_string();
        let update_available = checked && info["update_available"].as_bool() == Some(true);
        let error = info["error"].as_str().unwrap_or("").to_string();
        let next_check_at = now_secs() + interval as f64;
        {
            let mut rt = state.runtime.lock().await;
            rt.auto_upgrade = json!({
                "enabled": true,
                "state": if !checked { "check_error" } else if update_available { "updating" } else { "idle" },
                "interval_secs": interval,
                "last_check_at": check_started,
                "next_check_at": next_check_at,
                "latest": if latest.is_empty() { Value::Null } else { json!(latest) },
                "update_available": update_available,
                "error": if error.is_empty() { Value::Null } else { json!(error) },
            });
        }
        if update_available {
            println!("auto-upgrade: {latest} is available; updating");
            perform_upgrade(
                &state,
                UpgradeRequest {
                    channel: "stable".into(),
                    requested_at: atrium_core::now_ms(),
                    from: atrium_server::version::VERSION.to_string(),
                },
            )
            .await;
            // If perform_upgrade returned, it failed or was skipped.
            let mut rt = state.runtime.lock().await;
            let failure = rt.last_error.clone();
            rt.auto_upgrade = json!({
                "enabled": true,
                "state": if failure.is_some() { "update_failed" } else { "idle" },
                "interval_secs": interval,
                "last_check_at": check_started,
                "next_check_at": now_secs() + interval as f64,
                "latest": if latest.is_empty() { Value::Null } else { json!(latest) },
                "update_available": true,
                "error": failure,
            });
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}

fn auto_upgrade_enabled() -> bool {
    match std::env::var("ATRIUM_AUTO_UPGRADE") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

fn stable_hash(value: &str) -> u32 {
    let mut hash = 2_166_136_261u32;
    for byte in value.as_bytes() {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

async fn run_agent(
    path: PathBuf,
    file: AgentFile,
    listen: SocketAddr,
    coord_listen: SocketAddr,
    mesh_in_process: bool,
    edge_bind: Option<SocketAddr>,
    edge_backends: Vec<String>,
    edge_coordinator_backends: Vec<String>,
) -> Result<()> {
    #[cfg(windows)]
    ensure_windows_run_loop(&path);
    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
    let control = file.control_url.trim().trim_end_matches('/').to_string();
    let heartbeat_id = file.id.clone();
    let heartbeat_owner = file.desired.owner.clone();
    let heartbeat_token = file.node_token.clone();
    let heartbeat_coordinator = file.desired.coordinator_url.clone();
    let log_path = path.with_file_name(format!("{}-node.log", file.id));


    // Everything runs in this one process: mesh (control-plane) routes, the
    // coordinator API, and the node agent. Subsystems retry until their
    // dependencies are ready (rqlite needs a leader after a restart).
    let coordinator_url = if mesh_in_process {
        let coord_ip = if coord_listen.ip().is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            coord_listen.ip().to_string()
        };
        Some(format!("http://{coord_ip}:{}", coord_listen.port()))
    } else {
        None
    };

    let initial_node_key_id = load_node_key().map(|(_, id)| id);
    let initial_edge_bind = {
        let raw = file.desired.edge_bind.trim();
        if raw.is_empty() {
            default_edge_bind()
        } else {
            raw.to_string()
        }
    };
    let state = AppState {
        runtime: Arc::new(Mutex::new(Runtime {
            path: path.clone(),
            file,
            child: None,
            active: None,
            last_error: None,
            node_registered: false,
            control_registered: false,
            log_path,
            last_sync: None,
            paused: false,
            last_command_at: 0,
            command_result: None,
            last_key_push_at: 0,
            node_key_id: initial_node_key_id,
            key_result: None,
            last_manifest_hash: String::new(),
            edge_running: false,
            edge_bind: initial_edge_bind,
            edge_error: None,
            auto_upgrade: json!({"enabled": auto_upgrade_enabled()}),
            last_upgrade: None,
        })),
        client: client.clone(),
        notify: Arc::new(Notify::new()),
        mesh: Arc::new(std::sync::RwLock::new(None)),
        in_process_mesh: mesh_in_process,
        fs_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    if server_role() {
        let hb_control = control.clone();
        let hb_listen = listen.to_string();
        atrium_server::component_heartbeat::spawn_component_heartbeat(
            control.clone(),
            heartbeat_id,
            "server",
            heartbeat_owner,
            heartbeat_token,
            move || {
                json!({
                    "role": "server",
                    "control_url": hb_control,
                    "coordinator_url": heartbeat_coordinator,
                    "listen": hb_listen,
                    "zero_trust": true,
                })
            },
        );
    }
    if !server_role() {
        tokio::spawn(watch_roots_loop(state.clone()));
    }
    tokio::spawn(edge_resolver_loop(state.clone()));
    tokio::spawn(latency_loop(state.clone()));
    tokio::spawn(auto_upgrade_loop(state.clone()));

    if let Some(coordinator) = coordinator_url {
        let rqlite_url = std::env::var("ATRIUM_RQLITE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:4001".to_string());
        let rqlite_auth = std::env::var("ATRIUM_RQLITE_AUTH").unwrap_or_default();
        let replication = std::env::var("ATRIUM_REPLICATION")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(3);
        tokio::spawn(async move {
            loop {
                if let Err(e) = atrium_coord::serve_in_process(
                    coord_listen,
                    &rqlite_url,
                    &rqlite_auth,
                    replication,
                    5,
                )
                .await
                {
                    eprintln!("warning: coordinator routes not ready yet ({e:#}); retrying");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                } else {
                    break;
                }
            }
        });
        let mesh_slot = state.mesh.clone();
        tokio::spawn(async move {
            let mut warned = false;
            loop {
                match build_inprocess_mesh(&coordinator) {
                    Ok(router) => {
                        *mesh_slot.write().unwrap_or_else(|p| p.into_inner()) = Some(router);
                        println!("mesh control-plane routes mounted in-process");
                        break;
                    }
                    Err(e) => {
                        if !warned {
                            eprintln!("warning: mesh routes not ready yet ({e:#}); retrying");
                            warned = true;
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });
    }

    let (listener, listen) = bind_ui(listen).await?;
    let web_app = local_router(state.clone());
    tokio::spawn(async move {
        let service = web_app.into_make_service_with_connect_info::<std::net::SocketAddr>();
        if let Err(e) = axum::serve(listener, service).await {
            eprintln!("warning: local web server stopped: {e}");
        }
    });

    if let Some(bind) = edge_bind {
        // One entrypoint, same process: the mesh URL is this port and the
        // node service, rqlite, control plane and coordinator are all it
        // needs. Static backends default to the listeners in this process.
        let control_ip = if listen.ip().is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            listen.ip().to_string()
        };
        let coord_ip = if coord_listen.ip().is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            coord_listen.ip().to_string()
        };
        let control_backends = if edge_backends.is_empty() {
            vec![format!("http://{control_ip}:{}", listen.port())]
        } else {
            edge_backends
        };
        let coordinator_backends = if edge_coordinator_backends.is_empty() {
            vec![format!("http://{coord_ip}:{}", coord_listen.port())]
        } else {
            edge_coordinator_backends
        };
        let edge_state =
            atrium_control::edge::EdgeState::with_coordinators(control_backends, coordinator_backends);
        {
            let edge_state = edge_state.clone();
            tokio::spawn(async move {
                loop {
                    edge_state.check_backends_public().await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
        }
        tokio::spawn(async move {
            loop {
                if let Err(e) = atrium_control::edge::serve_edge(edge_state.clone(), bind).await {
                    eprintln!("warning: mesh entrypoint not ready ({e:#}); retrying");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                } else {
                    break;
                }
            }
        });
    }

    println!(
        "atrium '{}' running; local UI http://{}; control plane {}",
        state.runtime.lock().await.file.id,
        listen,
        control
    );

    // Register now that the local UI (and the in-process control plane) are
    // listening. Doing this before binding made first boot fail with
    // "connection refused" and the node stayed unregistered.
    {
        let mut last_err = None;
        for _ in 0..20 {
            let file = state.runtime.lock().await.file.clone();
            match register_agent(&client, &control, &file).await {
                Ok((desired, node_token)) => {
                    let mut rt = state.runtime.lock().await;
                    let mut desired = desired;
                    normalize_desired(&mut desired);
                    if node_token.is_some() {
                        rt.file.node_token = node_token;
                        let _ = save_file(&rt.path, &rt.file);
                    }
                    // Local edits win until they are pushed; but the node row
                    // must exist in the control plane either way.
                    if !rt.file.local_dirty && desired != rt.file.desired {
                        rt.file.desired = desired;
                        if let Err(e) = save_file(&rt.path, &rt.file) {
                            eprintln!("warning: save node config: {e}");
                        }
                    }
                    rt.control_registered = true;
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
        if let Some(e) = last_err {
            eprintln!("warning: initial registration failed: {e:#}");
        }
    }

    loop {
        agent_iteration(&state).await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = state.notify.notified() => {}
            _ = tokio::signal::ctrl_c() => {
                let mut rt = state.runtime.lock().await;
                stop_child(&mut rt.child).await;
                break;
            }
        }
    }
    Ok(())
}

async fn run_inner<I, T>(cli_args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = Cli::parse_from(cli_args);
    let path = resolve_config_path(cli.config);
    match cli.cmd {
        Cmd::Register(args) => cmd_register(path, args, false).await,
        Cmd::Join(args) => cmd_join(path, args).await,
        Cmd::Run(args) => {
            let file = load_file(&path)?;
            ensure_atrium_roots(&file.desired);
            let mesh = match args.mesh_in_process.as_deref() {
                Some(value) => matches!(
                    value.trim().to_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ),
                None => false,
            };
            let edge_bind = args.edge_bind.trim();
            let edge_bind = if edge_bind.is_empty() {
                None
            } else {
                Some(edge_bind.parse::<SocketAddr>().with_context(|| {
                    format!("--edge-bind must be an address like 0.0.0.0:8080, got {edge_bind}")
                })?)
            };
            run_agent(
                path,
                file,
                args.listen,
                args.coord_listen,
                mesh,
                edge_bind,
                args.edge_backends,
                args.edge_coordinator_backends,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn basename_patterns_match_any_component() {
        let p = pats(&[".env", "*.log", "node_modules"]);
        assert!(is_ignored_rel(".env", &p));
        assert!(is_ignored_rel("a/.env", &p));
        assert!(is_ignored_rel("a/b/c.log", &p));
        assert!(is_ignored_rel("node_modules/pkg/index.js", &p));
        assert!(is_ignored_rel("a/node_modules/pkg/index.js", &p));
        assert!(!is_ignored_rel("a/.env.local", &p));
        assert!(!is_ignored_rel("logs/readme.txt", &p));
        // Basename patterns don't match path patterns in component helper.
        assert!(!is_ignored_component("a/b", &p));
        assert!(is_ignored_component(".env", &p));
    }

    #[test]
    fn path_patterns_match_paths_and_below_directories() {
        let p = pats(&["docs/secret.txt", "private/keys", "node_modules/*.js"]);
        assert!(is_ignored_rel("docs/secret.txt", &p));
        assert!(is_ignored_rel("prefix/docs/secret.txt", &p));
        assert!(!is_ignored_rel("docs/other/secret.txt", &p));
        assert!(is_ignored_rel("private/keys", &p));
        assert!(is_ignored_rel("private/keys/id_rsa", &p));
        // A path pattern also matches at deeper levels via `**/pat`.
        assert!(is_ignored_rel("other/private/keys", &p));
        assert!(!is_ignored_rel("private/other", &p));
        assert!(is_ignored_rel("node_modules/a.js", &p));
        assert!(!is_ignored_rel("node_modules/sub/a.js", &p));
    }

    #[test]
    fn glob_star_and_question_semantics() {
        assert!(glob_match("*.tmp", "a.tmp"));
        assert!(glob_match("file?.txt", "file1.txt"));
        assert!(!glob_match("file?.txt", "file10.txt"));
        assert!(glob_match("a/*/c", "a/b/c"));
    }

    #[test]
    fn repo_id_and_password_are_stable_and_scoped() {
        assert_eq!(repo_id_for("Alice Smith"), "alicesmith");
        assert_eq!(repo_id_for(""), "default");
        assert_eq!(repo_id_for("--"), "default");
        let key = [7u8; 32];
        let a = repo_password(&key, "alice");
        assert_eq!(a, repo_password(&key, "alice"));
        assert_ne!(a, repo_password(&key, "bob"));
        assert_ne!(a, repo_password(&[8u8; 32], "alice"));
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn local_only_prefixes_match_below_directories() {
        let local = pats(&["private", "photos/raw"]);
        assert!(is_local_only("private", &local));
        assert!(is_local_only("private/keys.txt", &local));
        assert!(is_local_only("photos/raw/a.dng", &local));
        assert!(!is_local_only("photos/raw2/a.dng", &local));
        assert!(!is_local_only("public/private.txt", &local));
    }

    #[test]
    fn volume_scan_lists_dirs_and_files_for_the_live_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("docs")).unwrap();
        std::fs::create_dir_all(tmp.path().join("local_only")).unwrap();
        std::fs::write(tmp.path().join("docs/note.txt"), b"hi").unwrap();
        std::fs::write(tmp.path().join("local_only/secret.txt"), b"x").unwrap();
        std::fs::write(tmp.path().join("debug.log"), b"x").unwrap();
        let scan = collect_volume_scan(
            tmp.path(),
            &pats(&["*.log"]),
            &pats(&["local_only"]),
        );
        let live: Vec<(String, String)> = scan
            .live
            .iter()
            .map(|entry| (entry.path.clone(), entry.kind.clone()))
            .collect();
        assert!(live.contains(&("docs".to_string(), "dir".to_string())), "{live:?}");
        assert!(
            live.contains(&("docs/note.txt".to_string(), "file".to_string())),
            "{live:?}"
        );
        assert!(
            !live.iter().any(|(path, _)| path.contains("local_only") || path.ends_with(".log")),
            "{live:?}"
        );
        assert_eq!(scan.files.len(), 1);
    }

    #[test]
    fn fingerprint_changes_with_size_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let first = root_fingerprint(&[(file.clone(), "a.txt".into())]);
        std::fs::write(&file, "two!").unwrap();
        let second = root_fingerprint(&[(file.clone(), "a.txt".into())]);
        assert_ne!(first, second);
        assert_eq!(
            root_fingerprint(&[(file, "a.txt".into())]),
            second,
            "same tree, same fingerprint"
        );
    }

    #[test]
    fn restore_paths_must_stay_under_the_root() {
        assert_eq!(
            safe_restore_path("docs/notes.txt").as_deref(),
            Some("docs/notes.txt")
        );
        assert_eq!(
            safe_restore_path("./docs//notes.txt").as_deref(),
            Some("docs/notes.txt")
        );
        // Dotfiles are ordinary files, not components to skip.
        assert_eq!(safe_restore_path(".env").as_deref(), Some(".env"));
        for unsafe_path in [
            "../x",
            "/abs",
            "a/../../b",
            "a/..",
            "..",
            "",
            "bad\0name",
            "C:/windows/x",
        ] {
            assert_eq!(
                safe_restore_path(unsafe_path),
                None,
                "{unsafe_path:?} must be rejected"
            );
        }
    }

    fn entry(path: &str, kind: &str) -> atrium_backend::Entry {
        atrium_backend::Entry {
            path: path.to_string(),
            kind: kind.to_string(),
            size: 1,
            mtime: None,
            mtime_ms: None,
            copies: 0,
        }
    }

    #[test]
    fn restore_selection_skips_existing_ignored_and_unsafe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/existing.txt"), "here").unwrap();

        let entries = vec![
            entry("docs/existing.txt", "file"),
            entry("docs/notes.txt", "file"),
            entry("logs/trace.log", "file"),
            entry("private/keys.txt", "file"),
            entry("../escape.txt", "file"),
            entry("/etc/passwd", "file"),
            entry("docs", "dir"),
            entry("docs/link", "symlink"),
        ];
        let ignores = pats(&["*.log"]);
        let local_only = pats(&["private"]);
        let picked = restore_candidates(root, &entries, &ignores, &local_only, 10);
        let rels: Vec<&str> = picked.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(rels, vec!["docs/notes.txt"]);
        assert_eq!(picked[0].1, root.join("docs/notes.txt"));

        // The cap bounds a first sync; the next snapshot restores the rest.
        let many = vec![
            entry("a.txt", "file"),
            entry("b.txt", "file"),
            entry("c.txt", "file"),
        ];
        assert_eq!(restore_candidates(root, &many, &[], &[], 2).len(), 2);
    }

    #[test]
    fn restore_missing_pulls_snapshot_files_without_overwriting() {
        use atrium_backend::{BackupSpec, Repo};

        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        std::fs::create_dir_all(source.join("docs")).unwrap();
        std::fs::write(source.join("docs/notes.txt"), "from the pool").unwrap();
        std::fs::write(source.join("readme.txt"), "root").unwrap();
        let repo = Repo::init(tmp.path().join("repo"), "pw").unwrap();
        repo.backup(&BackupSpec::root(&source, "test-node"))
            .unwrap();

        // A node with one divergent local file and one missing file.
        let target = tmp.path().join("target");
        std::fs::create_dir_all(target.join("docs")).unwrap();
        std::fs::write(target.join("docs/notes.txt"), "local edit").unwrap();

        let restored = restore_missing(&repo, &target, &[], &[], 10).unwrap();
        assert_eq!(restored, 1);
        assert_eq!(
            std::fs::read_to_string(target.join("readme.txt")).unwrap(),
            "root"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("docs/notes.txt")).unwrap(),
            "local edit",
            "an existing file is never overwritten"
        );
        // A second pass finds nothing left to do.
        assert_eq!(restore_missing(&repo, &target, &[], &[], 10).unwrap(), 0);
    }

    #[test]
    fn retention_policy_matches_documented_defaults() {
        let policy = retention_policy();
        assert_eq!(policy.last, Some(30));
        assert_eq!(policy.daily, Some(7));
        assert_eq!(policy.weekly, Some(4));
        assert_eq!(policy.monthly, Some(12));
        assert_eq!(policy.yearly, None);
        assert_eq!(PRUNE_INTERVAL_MS, 24 * 60 * 60 * 1000);
        assert_eq!(RESTORE_MISSING_LIMIT, 500);
    }

    #[test]
    fn volume_sync_state_defaults_new_fields() {
        // Agents written before P4 have no restore fields; they must load.
        let state: VolumeSyncState = serde_json::from_str(r#"{"state":"ok"}"#).unwrap();
        assert_eq!(state.restored_count, 0);
        assert_eq!(state.last_restore_ms, 0);
    }

    #[test]
    fn desired_config_parses_postal_map_position_and_upgrade() {
        let desired: DesiredConfig = serde_json::from_value(json!({
            "node_id": "node-a",
            "owner": "alice",
            "location": "01876",
            "storage_dir": "/tmp/a",
            "quota_bytes": 0,
            "bind_host": "0.0.0.0",
            "bind_port": 7363,
            "coordinator_url": "http://mesh",
            "advertise_url": "",
            "enabled": true,
            "map_position": {
                "postal_code": "01876-1234",
                "source": "postal",
                "updated_at": 123.0
            },
            "upgrade": {
                "channel": "stable",
                "requested_at": 456,
                "from": "2026.12.24.113"
            }
        }))
        .expect("desired with postal map position must parse");
        let map = desired.map_position.expect("map position");
        assert_eq!(map.postal_code, "01876-1234");
        assert_eq!(map.source, "postal");
        assert_eq!(map.updated_at, Some(123.0));
        assert_eq!(desired.upgrade.expect("upgrade").requested_at, 456);
    }

    #[test]
    fn pending_upgrade_only_fires_once_per_request() {
        let request = UpgradeRequest {
            channel: "dev".into(),
            requested_at: 10,
            from: "0.1.0".into(),
        };
        assert!(pending_upgrade(&None, 0).is_none());
        assert!(pending_upgrade(&Some(request.clone()), 10).is_none());
        assert_eq!(
            pending_upgrade(&Some(request.clone()), 9)
                .expect("new request")
                .requested_at,
            10
        );
    }
}

pub async fn run_with_args<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    run_inner(args).await
}
