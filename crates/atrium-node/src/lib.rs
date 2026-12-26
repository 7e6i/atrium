//! Server-node runtime for headless machines.
//!
//! `atrium server` runs the control-plane API, in-process coordinator, optional
//! edge entrypoint and node metadata registration. It never loads data keys,
//! never decrypts files and never serves the web UI: the Vue portal is embedded
//! and served only by `atrium client`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use clap::{Args, Parser, Subcommand};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

mod latency;

#[derive(Parser, Debug)]
#[command(about = "Atrium server node (joins the mesh, runs its services)")]
struct Cli {
    /// Path to the server config file.
    #[arg(long, global = true, env = "ATRIUM_NODE_CONFIG")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Debug)]
struct RunArgs {
    /// Address for the control-plane/coordinator API (no web UI).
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

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run this server node (control plane, coordinator, entrypoint).
    Run(RunArgs),
}

fn default_kind() -> String {
    "folder".to_string()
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

/// An Atrium root record kept in desired config for compatibility with the
/// control-plane schema. Server nodes do not snapshot or decrypt roots; only
/// the client component does file sync.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct PersonalVolume {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default = "default_kind")]
    kind: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    ignore: Vec<String>,
}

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
    #[serde(default)]
    storage_dir: String,
    #[serde(default)]
    quota_bytes: u64,
    #[serde(default)]
    bind_host: String,
    #[serde(default)]
    bind_port: u16,
    #[serde(default)]
    coordinator_url: String,
    #[serde(default)]
    advertise_url: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_atrium_root")]
    atrium_root: String,
    #[serde(default = "default_atrium_root")]
    default_atrium_root: String,
    #[serde(default)]
    atrium_roots: Vec<String>,
    #[serde(default)]
    root_overrides: BTreeMap<String, String>,
    #[serde(default)]
    ignore_extra: Vec<String>,
    #[serde(default)]
    local_only: Vec<String>,
    #[serde(default)]
    ingress_kbps: u64,
    #[serde(default)]
    egress_kbps: u64,
    #[serde(default, alias = "paths")]
    personal_volumes: Vec<PersonalVolume>,
    #[serde(default)]
    storage_volumes: Vec<StorageVolume>,
    #[serde(default)]
    edge_enabled: bool,
    #[serde(default = "default_edge_bind")]
    edge_bind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    map_position: Option<MapPositionConfig>,
    #[serde(default)]
    upgrade: Option<UpgradeRequest>,
}

fn default_enabled() -> bool {
    true
}

fn default_atrium_root() -> String {
    "~/Atrium".to_string()
}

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

#[derive(Serialize, Deserialize, Clone, Debug)]
struct AgentFile {
    control_url: String,
    id: String,
    desired: DesiredConfig,
    /// Enrollment token used to (re)register with the control plane.
    #[serde(default)]
    join_token: Option<String>,
    /// Server-local bootstrap token used for the server node's own registration.
    #[serde(default)]
    bootstrap_token: Option<String>,
    /// Per-node token issued by the control plane at registration; sent as
    /// x-node-token on agent API calls.
    #[serde(default)]
    node_token: Option<String>,
    /// Set when local config was changed offline so the agent pushes it to the
    /// control plane instead of being overwritten by stale state.
    #[serde(default)]
    local_dirty: bool,
    /// Last remote upgrade request handled (its `requested_at`).
    #[serde(default)]
    last_upgrade_at: u64,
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
            "read config {} (did you run `atrium setup`?)",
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

fn tailscale_identity() -> (String, String) {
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
            "bootstrap_token": file.bootstrap_token,
            "defaults": file.desired,
        }))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("register node failed ({status}): {text}");
    }
    let value: Value = serde_json::from_str(&text).context("parse register response")?;
    let desired = value
        .get("desired")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("register response missing desired config"))?;
    let node_token = value
        .get("node_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok((serde_json::from_value(desired)?, node_token))
}

struct Runtime {
    path: PathBuf,
    file: AgentFile,
    last_error: Option<String>,
    /// Registered this node with the control plane (retried until it sticks).
    control_registered: bool,
    last_command_at: u64,
    command_result: Option<Value>,
    edge_running: bool,
    edge_bind: String,
    edge_error: Option<String>,
    /// Latest upgrade progress/result, kept across heartbeats so failures and
    /// restart phases remain visible in the GUI.
    last_upgrade: Option<Value>,
}

#[derive(Clone)]
struct AppState {
    runtime: Arc<Mutex<Runtime>>,
    client: Client,
    /// Mesh (control-plane) router embedded in this process, once rqlite is
    /// ready. Kept behind a lock so startup can retry until the cluster has a
    /// leader instead of giving up for the life of the process.
    mesh: Arc<std::sync::RwLock<Option<axum::Router>>>,
    /// Whether this process hosts the mesh itself (as opposed to forwarding
    /// /api/* to a remote control plane).
    in_process_mesh: bool,
}

struct Snapshot {
    control_url: String,
    id: String,
    node_token: Option<String>,
    command_result: Option<Value>,
    local_dirty: bool,
    desired: DesiredConfig,
    last_error: Option<String>,
    edge_running: bool,
    edge_bind: String,
    edge_error: Option<String>,
    last_upgrade: Option<Value>,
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
        anyhow::bail!("control plane returned {status}: {body}");
    }
    Ok(())
}

async fn snapshot_reap(state: &AppState) -> Snapshot {
    let rt = state.runtime.lock().await;
    Snapshot {
        control_url: rt.file.control_url.clone(),
        id: rt.file.id.clone(),
        node_token: rt.file.node_token.clone(),
        command_result: rt.command_result.clone(),
        local_dirty: rt.file.local_dirty,
        desired: rt.file.desired.clone(),
        last_error: rt.last_error.clone(),
        edge_running: rt.edge_running,
        edge_bind: rt.edge_bind.clone(),
        edge_error: rt.edge_error.clone(),
        last_upgrade: rt.last_upgrade.clone(),
    }
}

struct StatusReply {
    desired: Option<DesiredConfig>,
    command: Option<Value>,
}

async fn post_status(
    client: &Client,
    control: &str,
    id: &str,
    snap: &Snapshot,
    error: Option<&str>,
    upgrade: Option<&Value>,
) -> Result<StatusReply, String> {
    let upgrade = upgrade.or(snap.last_upgrade.as_ref());
    let body = json!({
        "hostname": hostname(),
        "version": atrium_server::version::VERSION,
        "status": {
            "running": false,
            "error": error,
            "build": {
                "version": atrium_server::version::VERSION,
                "commit": atrium_server::version::GIT_COMMIT,
                "channel": atrium_server::version::BUILD_CHANNEL,
            },
            "upgrade": upgrade,
            "command_result": snap.command_result,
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
    })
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
            cmd.arg("/C").raw_arg(&helper).creation_flags(flags);
            cmd.spawn()
        };
        if spawn(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB).is_err()
            && spawn(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).is_err()
        {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "ping -n 3 127.0.0.1 >NUL & sc.exe start AtriumNode"])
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
        rt.file.last_upgrade_at = request.requested_at;
        let _ = save_file(&rt.path, &rt.file);
        rt.path.clone()
    };
    println!("remote upgrade requested");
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
            Some(&progress),
        )
        .await;
    }
    let channel = atrium_server::version::normalize_channel(&request.channel);
    let info = atrium_server::version::check_update_channel(
        &state.client,
        atrium_server::version::DEFAULT_REPO,
        atrium_server::version::VERSION,
        channel,
    )
    .await;
    let target = info["latest"].as_str().unwrap_or("").to_string();
    let result = if info["checked"].as_bool() == Some(true)
        && info["update_available"].as_bool() == Some(false)
    {
        Err("already on the newest build for this channel; not downgrading".to_string())
    } else {
        atrium_server::version::replace_current_binary_channel(
            atrium_server::version::DEFAULT_REPO,
            channel,
        )
        .await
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
        result.as_ref().err().map(String::as_str),
        Some(&payload),
    )
    .await;
    match result {
        Ok(path) => {
            {
                let rt = state.runtime.lock().await;
                let _ = save_file(&rt.path, &rt.file);
            }
            println!("upgraded {}; restarting", path.display());
            restart_after_upgrade(&config_path);
        }
        Err(err) => {
            eprintln!("upgrade failed: {err}");
            let mut rt = state.runtime.lock().await;
            rt.last_error = Some(format!("upgrade failed: {err}"));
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
            Err(_) => return,
        }
    }
    let mut error = snap.last_error.clone();

    if snap.local_dirty {
        match push_desired(
            &state.client,
            &control,
            &snap.id,
            &snap.desired,
            snap.node_token.as_deref(),
        )
        .await
        {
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

    let (central_desired, reply_command) = match post_status(
        &state.client,
        &control,
        &snap.id,
        &snap,
        error.as_deref(),
        None,
    )
    .await
    {
        Ok(reply) => (reply.desired, reply.command),
        Err(e) => {
            let message = format!("{e:#}");
            if message.contains("not registered")
                || message.to_lowercase().contains("invalid node token")
            {
                state.runtime.lock().await.control_registered = false;
            }
            eprintln!("warning: control plane unreachable: {e}");
            (None, None)
        }
    };

    if reply_command.is_some() {
        let mut rt = state.runtime.lock().await;
        if let Some(command) = reply_command {
            let requested_at = command["requested_at"].as_u64().unwrap_or(0);
            let action = command["action"].as_str().unwrap_or("").to_string();
            if requested_at != 0 && requested_at != rt.last_command_at {
                rt.last_command_at = requested_at;
                let ok = matches!(action.as_str(), "start" | "stop" | "restart");
                rt.command_result = Some(json!({
                    "requested_at": requested_at,
                    "action": action,
                    "ok": ok,
                }));
            }
        }
    }

    let mut rt = state.runtime.lock().await;
    if rt.last_error != error {
        rt.last_error = error;
    }
    if !rt.file.local_dirty {
        if let Some(central) = central_desired {
            if central != rt.file.desired {
                rt.file.desired = central;
                if let Err(e) = save_file(&rt.path, &rt.file) {
                    eprintln!("warning: save node config: {e}");
                }
            }
        }
    }
}

async fn fallback_handler(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
    proxy_to_control(&state, method, uri, headers, body).await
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
        .body(Body::from(body))
    {
        Ok(req) => req,
        Err(err) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("invalid request: {err}"),
            )
        }
    };
    *request.headers_mut() = headers;
    match mesh.oneshot(request).await {
        Ok(resp) => resp,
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

fn local_router(state: AppState) -> Router {
    Router::new()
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

/// Bind the control-plane API listener, falling back to a nearby free port if
/// the requested one is taken (e.g. another service already owns 7361).
async fn bind_control(requested: SocketAddr) -> Result<(tokio::net::TcpListener, SocketAddr)> {
    match tokio::net::TcpListener::bind(requested).await {
        Ok(listener) => Ok((listener, requested)),
        Err(err) => {
            for port in 7370..=7399u16 {
                let candidate = SocketAddr::new(requested.ip(), port);
                if let Ok(listener) = tokio::net::TcpListener::bind(candidate).await {
                    println!(
                        "note: {requested} is in use ({err}); control API on http://{candidate}"
                    );
                    return Ok((listener, candidate));
                }
            }
            Err(err).with_context(|| format!("bind control-plane API on {requested}"))
        }
    }
}

/// Probe active peers every ~30s over Tailscale and report successful RTTs so
/// the Map page can show per-node latency.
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
            last_error: None,
            control_registered: false,
            last_command_at: 0,
            command_result: None,
            edge_running: false,
            edge_bind: initial_edge_bind,
            edge_error: None,
            last_upgrade: None,
        })),
        client: client.clone(),
        mesh: Arc::new(std::sync::RwLock::new(None)),
        in_process_mesh: mesh_in_process,
    };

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
    tokio::spawn(edge_resolver_loop(state.clone()));
    tokio::spawn(latency_loop(state.clone()));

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

    let (listener, listen) = bind_control(listen).await?;
    let web_app = local_router(state.clone());
    tokio::spawn(async move {
        let service = web_app.into_make_service_with_connect_info::<std::net::SocketAddr>();
        if let Err(e) = axum::serve(listener, service).await {
            eprintln!("warning: control-plane API server stopped: {e}");
        }
    });

    if let Some(bind) = edge_bind {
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
        "atrium '{}' running; control-plane API http://{}; control plane {}",
        state.runtime.lock().await.file.id,
        listen,
        control
    );

    {
        let mut last_err = None;
        for _ in 0..20 {
            let file = state.runtime.lock().await.file.clone();
            match register_agent(&client, &control, &file).await {
                Ok((desired, node_token)) => {
                    let mut rt = state.runtime.lock().await;
                    if node_token.is_some() {
                        rt.file.node_token = node_token;
                        let _ = save_file(&rt.path, &rt.file);
                    }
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
            _ = tokio::signal::ctrl_c() => {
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
        Cmd::Run(args) => {
            let file = load_file(&path)?;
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
