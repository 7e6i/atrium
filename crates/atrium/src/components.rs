//! Component registry and per-component installer for the zero-trust roles.
//!
//! Atrium ships one binary; the installer and `atrium components` enable,
//! configure and supervise independent components:
//! - `client`  local key/crypto/sync/UI (`atrium client run`)
//! - `storage` encrypted blob server (`atrium storage run`)
//! - `server`  control plane + coordinator + rqlite (advanced/admin-gated)

use anyhow::{bail, Context, Result};
use atrium_client::config::{
    default_device_id, default_ignores, expand_tilde, ClientConfig, VolumeConfig,
};
use atrium_client::key;
use atrium_storage::NodeConfig as StorageNodeConfig;
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Components {
    #[serde(default)]
    pub client: bool,
    #[serde(default)]
    pub storage: bool,
    #[serde(default)]
    pub server: bool,
    #[serde(default)]
    pub gui: bool,
}

pub const COMPONENT_NAMES: [&str; 4] = ["client", "storage", "server", "gui"];

pub fn component_enabled(c: &Components, name: &str) -> bool {
    match name {
        "client" => c.client,
        "storage" => c.storage,
        "server" => c.server,
        "gui" => c.gui,
        _ => false,
    }
}

pub fn set_component_enabled(c: &mut Components, name: &str, value: bool) -> Result<()> {
    match name {
        "client" => c.client = value,
        "storage" => c.storage = value,
        "server" => c.server = value,
        "gui" => c.gui = value,
        other => bail!("unknown component '{other}' (expected one of: {})", COMPONENT_NAMES.join(", ")),
    }
    Ok(())
}

pub fn registry_path() -> PathBuf {
    if let Ok(path) = std::env::var("ATRIUM_COMPONENTS_FILE") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    #[cfg(windows)]
    if let Ok(pd) = std::env::var("ProgramData") {
        if !pd.trim().is_empty() {
            return PathBuf::from(pd).join("atrium").join("components.json");
        }
    }
    home_dir().join(".config").join("atrium").join("components.json")
}

#[cfg(unix)]
fn sudo_target_user() -> Option<String> {
    std::env::var("SUDO_USER")
        .ok()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty() && u != "root")
}

fn target_user_name() -> String {
    #[cfg(unix)]
    if let Some(user) = sudo_target_user() {
        return user;
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "atrium".to_string())
}

pub(crate) fn home_dir() -> PathBuf {
    atrium_server::preferences::home_dir()
}

pub(crate) fn system_bin_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("ATRIUM_BIN_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    #[cfg(windows)]
    {
        let base = std::env::var("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));
        base.join("atrium").join("bin")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/usr/local/bin")
    }
}

pub(crate) fn fix_target_ownership(paths: &[PathBuf]) {
    #[cfg(unix)]
    {
        if !is_root() {
            return;
        }
        let Some(user) = sudo_target_user() else {
            return;
        };
        let group = Command::new("id")
            .args(["-gn", &user])
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| user.clone());
        let spec = format!("{user}:{group}");
        for path in paths {
            if path.exists() {
                let _ = Command::new("chown")
                    .args(["-R", &spec])
                    .arg(path)
                    .status();
            }
        }
    }
    #[cfg(not(unix))]
    let _ = paths;
}

fn is_admin_user() -> bool {
    #[cfg(windows)]
    {
        return Command::new("net")
            .arg("session")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
    }
    #[cfg(not(windows))]
    {
        is_root()
    }
}

fn require_service_admin(action: &str) -> Result<()> {
    if systemd_no_service() || is_admin_user() {
        return Ok(());
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "atrium".to_string());
    let mut parts = vec![exe];
    parts.extend(std::env::args().skip(1));
    if cfg!(windows) {
        bail!(
            "`atrium components {action}` manages system services and requires Administrator privileges.\nRe-run from an elevated PowerShell: {}",
            shell_quote_args(&parts)
        );
    }
    bail!(
        "`atrium components {action}` manages system services and must be run with sudo.\nRe-run with: sudo {}",
        shell_quote_args(&parts)
    );
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "atrium".to_string())
}

fn load_components() -> Components {
    std::fs::read_to_string(registry_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<Components>(&raw).ok())
        .unwrap_or_default()
}

fn save_components(c: &Components) -> Result<()> {
    let path = registry_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(c)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var(var)
        .ok()
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
}

pub fn client_config_path() -> PathBuf {
    env_path("ATRIUM_CLIENT_CONFIG")
        .unwrap_or_else(|| home_dir().join(".config").join("atrium").join("client.json"))
}

pub fn client_key_path() -> PathBuf {
    env_path("ATRIUM_CLIENT_KEY_FILE")
        .unwrap_or_else(|| home_dir().join(".config").join("atrium").join("client-key.json"))
}

fn storage_config_path() -> PathBuf {
    env_path("ATRIUM_STORAGE_CONFIG")
        .unwrap_or_else(|| home_dir().join(".config").join("atrium").join("storage.json"))
}

fn server_config_path() -> PathBuf {
    env_path("ATRIUM_NODE_CONFIG")
        .unwrap_or_else(|| home_dir().join(".config").join("atrium").join("node.json"))
}

#[derive(Parser, Debug)]
struct ComponentsCli {
    #[command(subcommand)]
    cmd: ComponentsCmd,
}

#[derive(Subcommand, Debug)]
enum ComponentsCmd {
    /// Show enabled/disabled components and their config paths.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print enabled component names, comma-separated.
    Current,
    /// Enable and configure a component.
    Enable {
        component: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Stop and disable a component (keeps its config/data).
    Disable { component: String },
    /// Restart one or all enabled component services.
    Restart { component: Option<String> },
}

#[derive(Parser, Debug)]
struct ClientOpts {
    #[arg(long)]
    server: Option<String>,
    #[arg(long)]
    coordinator: Option<String>,
    #[arg(long = "volume")]
    volumes: Vec<String>,
    #[arg(long)]
    device_id: Option<String>,
    #[arg(long)]
    listen: Option<String>,
    #[arg(long)]
    import_key: Option<PathBuf>,
    #[arg(long)]
    force: bool,
}

#[derive(Parser, Debug)]
struct StorageOpts {
    #[arg(long)]
    id: Option<String>,
    #[arg(long)]
    bind: Option<String>,
    /// Storage volume as PATH=BYTES (suffix K/M/G/T accepted), repeatable.
    #[arg(long = "volume")]
    volumes: Vec<String>,
    #[arg(long)]
    coordinator: Option<String>,
    /// Control-plane URL for component heartbeats (defaults to the coordinator
    /// host's control port, or the coordinator URL itself when it is an edge).
    #[arg(long)]
    control: Option<String>,
    #[arg(long)]
    advertise_url: Option<String>,
    #[arg(long)]
    location: Option<String>,
    #[arg(long)]
    force: bool,
}

#[derive(Parser, Debug)]
struct ServerOpts {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    bootstrap: bool,
    /// Existing mesh control-plane URL. With no existing config, join that
    /// mesh instead of bootstrapping a new one.
    #[arg(long = "server", alias = "mesh-url")]
    server: Option<String>,
    /// Per-admin enrollment token used when joining an existing mesh with --server.
    #[arg(long = "join-token", alias = "token")]
    join_token: Option<String>,
    #[arg(long)]
    location: Option<String>,
    #[arg(long)]
    id: Option<String>,
    #[arg(long)]
    listen: Option<String>,
    #[arg(long)]
    coord_listen: Option<String>,
    #[arg(long)]
    edge_bind: Option<String>,
    /// Join an existing rqlite cluster as a non-voting member (HOST:4002).
    #[arg(long)]
    rqlite_join: Option<String>,
    /// Advertised address for rqlite (defaults to the Tailscale IPv4 or hostname).
    #[arg(long)]
    rqlite_adv: Option<String>,
    #[arg(long)]
    force: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VolumeEntry {
    path: String,
    #[serde(default)]
    quota_bytes: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StorageConfig {
    id: String,
    bind: String,
    #[serde(default)]
    volumes: Vec<VolumeEntry>,
    coordinator_url: String,
    /// Control plane used for component heartbeats. Older configs may omit it;
    /// the storage daemon then derives it from `coordinator_url`.
    #[serde(default)]
    control_url: String,
    /// Mesh owner this storage belongs to (used to scope the Components tab).
    #[serde(default)]
    owner: String,
    #[serde(default)]
    advertise_url: String,
    #[serde(default = "default_location")]
    location: String,
}

fn derive_control_url(coordinator_url: &str) -> String {
    let trimmed = coordinator_url.trim().trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix(":7362") {
        return format!("{base}:7361");
    }
    if let Some(base) = trimmed.strip_suffix(":7462") {
        return format!("{base}:7461");
    }
    // Edge / reverse-proxy meshes expose control and coordinator routes on
    // the same URL.
    trimmed.to_string()
}

fn default_location() -> String {
    "default".to_string()
}

fn parse_component<T: Parser>(name: &str, args: Vec<OsString>) -> Result<T> {
    let mut argv = vec![OsString::from(format!("atrium-components-{name}"))];
    argv.extend(args);
    T::try_parse_from(argv).map_err(|e| anyhow::anyhow!("{e}"))
}

fn systemd_no_service() -> bool {
    matches!(
        std::env::var("ATRIUM_COMPONENTS_NO_SERVICE")
            .unwrap_or_default()
            .as_str(),
        "1" | "true" | "yes"
    )
}

fn systemd_available() -> bool {
    cfg!(target_os = "linux")
        && !systemd_no_service()
        && Path::new("/run/systemd/system").is_dir()
        && Command::new("systemctl")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false)
}

fn run_root(program: &str, args: &[&str]) -> Result<()> {
    let status = if is_root() {
        Command::new(program).args(args).status()
    } else {
        Command::new("sudo").arg(program).args(args).status()
    }
    .with_context(|| format!("run {program} (sudo is required for system services)"))?;
    if !status.success() {
        bail!("{program} {} failed with {status}", args.join(" "));
    }
    Ok(())
}

fn system_unit_path(name: &str) -> PathBuf {
    PathBuf::from(format!("/etc/systemd/system/{name}.service"))
}

/// Install/update a component as a system-wide systemd unit in
/// `/etc/systemd/system`, running as the invoking user via `User=`/`Group=`.
fn install_system_unit(name: &str, content: &str) -> Result<bool> {
    if !cfg!(target_os = "linux") || systemd_no_service() {
        return Ok(false);
    }
    let unit = format!("{name}.service");
    let sys_path = system_unit_path(name);
    if !systemd_available() {
        return Ok(false);
    }
    let tmp = std::env::temp_dir().join(format!("atrium-{name}.service.{}", std::process::id()));
    std::fs::write(&tmp, content)?;
    let target = sys_path.to_string_lossy().to_string();
    let tmp_s = tmp.to_string_lossy().to_string();
    let res = run_root("install", &["-m", "0644", &tmp_s, &target]);
    let _ = std::fs::remove_file(&tmp);
    res?;
    run_root("systemctl", &["daemon-reload"])?;
    run_root("systemctl", &["enable", &unit])?;
    run_root("systemctl", &["restart", &unit])?;
    Ok(true)
}

fn disable_system_unit(name: &str, remove: bool) -> Result<bool> {
    if !cfg!(target_os = "linux") || systemd_no_service() {
        return Ok(false);
    }
    let unit = format!("{name}.service");
    let sys_path = system_unit_path(name);
    if !systemd_available() {
        return Ok(false);
    }
    let _ = run_root("systemctl", &["disable", "--now", &unit]);
    if remove && sys_path.is_file() {
        let _ = run_root("rm", &["-f", &sys_path.to_string_lossy()]);
        let _ = run_root("systemctl", &["daemon-reload"]);
    }
    Ok(true)
}

fn restart_system_unit(name: &str) -> Result<bool> {
    if !cfg!(target_os = "linux") || systemd_no_service() {
        return Ok(false);
    }
    let unit = format!("{name}.service");
    if !systemd_available() {
        return Ok(false);
    }
    run_root("systemctl", &["restart", &unit])?;
    Ok(true)
}

fn unit_header(description: &str) -> String {
    format!(
        "[Unit]\nDescription={description}\nAfter=network-online.target\nWants=network-online.target\n\n"
    )
}

fn unit_service(user: &str, home: &str, bin_dir: &str, exec_start: &str, env: &[String], restart_sec: u32) -> String {
    let mut out = String::new();
    out.push_str("[Service]\nType=simple\n");
    out.push_str(&format!("User={user}\n"));
    out.push_str(&format!("WorkingDirectory={home}\n"));
    out.push_str(&format!("Environment=\"HOME={home}\"\n"));
    out.push_str(&format!(
        "Environment=\"PATH={bin_dir}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"\n"
    ));
    for line in env {
        out.push_str(&format!("Environment={line}\n"));
    }
    out.push_str(&format!("ExecStart={exec_start}\n"));
    out.push_str(&format!("Restart=always\nRestartSec={restart_sec}\n\n[Install]\nWantedBy=multi-user.target\n"));
    out
}

fn current_user_home() -> (String, String) {
    (target_user_name(), home_dir().to_string_lossy().to_string())
}

fn component_binary_name() -> &'static str {
    if cfg!(windows) {
        "atrium.exe"
    } else {
        "atrium"
    }
}

/// Resolve the executable a component service should run.
fn component_exe() -> Result<String> {
    if let Ok(path) = std::env::var("ATRIUM_PROD_BIN") {
        if !path.trim().is_empty() && Path::new(path.trim()).is_file() {
            return Ok(path.trim().to_string());
        }
    }
    let candidate = system_bin_dir().join(component_binary_name());
    if candidate.is_file() {
        return Ok(candidate.to_string_lossy().to_string());
    }
    exe_path()
}

fn exe_path() -> Result<String> {
    let exe = std::env::current_exe().context("resolve atrium executable")?;
    Ok(exe.to_string_lossy().to_string())
}

fn parse_size(raw: &str) -> Result<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("empty size");
    }
    let (num, mult) = match raw.chars().last().unwrap().to_ascii_lowercase() {
        'k' => (&raw[..raw.len() - 1], 1024u64),
        'm' => (&raw[..raw.len() - 1], 1024 * 1024),
        'g' => (&raw[..raw.len() - 1], 1024 * 1024 * 1024),
        't' => (&raw[..raw.len() - 1], 1024u64.pow(4)),
        _ => (raw, 1u64),
    };
    let value: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("invalid size '{raw}'"))?;
    if value < 0.0 {
        bail!("size must be positive");
    }
    Ok((value * mult as f64) as u64)
}

fn parse_volume_entry(spec: &str) -> Result<VolumeEntry> {
    let Some((path, quota)) = spec.rsplit_once('=') else {
        bail!("storage volume must be PATH=BYTES (for example /srv/atrium=500G), got '{spec}'");
    };
    let path = expand_tilde(path.trim()).to_string_lossy().to_string();
    if path.is_empty() {
        bail!("storage volume path is empty");
    }
    let quota_bytes = Some(parse_size(quota)?);
    Ok(VolumeEntry { path, quota_bytes })
}

fn tailscale_ipv4() -> Option<String> {
    let out = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()?
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(target_os = "linux")]
fn install_gui_launcher() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let bin_dir = home_dir().join(".local").join("bin");
    let apps_dir = home_dir().join(".local").join("share").join("applications");
    let icon_dir = home_dir().join(".local").join("share").join("icons").join("hicolor").join("180x180").join("apps");
    std::fs::create_dir_all(&bin_dir)?;
    std::fs::create_dir_all(&apps_dir)?;
    std::fs::create_dir_all(&icon_dir)?;
    let launcher = bin_dir.join("atrium-ui");
    let gui_exec = "if [ -x \"$HOME/.local/bin/atrium-gui\" ]; then\n  exec \"$HOME/.local/bin/atrium-gui\"\nfi\n";
    let script = format!(
        "#!/bin/sh\nfor i in $(seq 1 40); do\n  curl -sf --max-time 1 http://127.0.0.1:7360/api/client/health >/dev/null 2>&1 && break\n  sleep 0.25\ndone\n{gui_exec}exec xdg-open http://127.0.0.1:7360/\n"
    );
    std::fs::write(&launcher, script)?;
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))?;
    let icon = icon_dir.join("atrium.png");
    if let Some(bytes) = atrium_client::assets::read_static(Path::new(""), "apple-touch-icon.png") {
        std::fs::write(&icon, bytes)?;
    }
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=Atrium\nComment=Atrium private cloud storage\nExec={}\nIcon={}\nTerminal=false\nCategories=Network;FileTransfer;Utility;\nStartupNotify=true\n",
        launcher.display(),
        icon.display()
    );
    std::fs::write(apps_dir.join("atrium.desktop"), desktop)?;
    let _ = Command::new("update-desktop-database").arg(&apps_dir).output();
    let _ = Command::new("gtk-update-icon-cache")
        .args(["-f", "-t"])
        .arg(home_dir().join(".local").join("share").join("icons").join("hicolor"))
        .output();
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_gui_launcher() -> Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn remove_gui_launcher() {
    let _ = std::fs::remove_file(home_dir().join(".local/share/applications").join("atrium.desktop"));
    let _ = std::fs::remove_file(home_dir().join(".local/bin").join("atrium-ui"));
}

#[cfg(not(target_os = "linux"))]
fn remove_gui_launcher() {}

pub(crate) fn enable_client(args: Vec<OsString>) -> Result<()> {
    let opts: ClientOpts = parse_component("client", args)?;
    require_service_admin("enable client")?;
    let config_path = client_config_path();
    let key_path = client_key_path();
    let existing = if config_path.is_file() {
        ClientConfig::load(&config_path).ok()
    } else {
        None
    };
    let rewrite = opts.force
        || existing.is_none()
        || opts.server.is_some()
        || opts.coordinator.is_some()
        || !opts.volumes.is_empty();
    let config = if rewrite {
        let server = opts
            .server
            .or_else(|| existing.as_ref().map(|c| c.server_url.clone()))
            .unwrap_or_default();
        let owner = existing
            .as_ref()
            .map(|c| c.owner.clone())
            .unwrap_or_default()
            .trim()
            .to_string();
        let volumes = if opts.volumes.is_empty() {
            existing
                .as_ref()
                .map(|c| c.volumes.clone())
                .unwrap_or_default()
        } else {
            opts.volumes
                .iter()
                .map(|spec| {
                    if let Some((name, path)) = spec.split_once('=') {
                        let mut v = VolumeConfig::new(path);
                        if !name.trim().is_empty() {
                            v.name = name.trim().to_string();
                        }
                        v
                    } else {
                        let mut v = VolumeConfig::new(spec);
                        if v.ignore.is_empty() {
                            v.ignore = default_ignores();
                        }
                        v
                    }
                })
                .collect()
        };
        let listen = opts
            .listen
            .or_else(|| existing.as_ref().map(|c| c.listen.clone()))
            .unwrap_or_else(|| "127.0.0.1:7360".to_string());
        let device_id = opts
            .device_id
            .or_else(|| existing.as_ref().map(|c| c.device_id.clone()))
            .unwrap_or_else(default_device_id);
        let config = ClientConfig {
            server_url: server.trim().trim_end_matches('/').to_string(),
            coordinator_url: opts
                .coordinator
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .or_else(|| existing.as_ref().map(|c| c.coordinator_url.clone()))
                .unwrap_or_default(),
            owner,
            device_id,
            listen,
            key_file: Some(key_path.to_string_lossy().to_string()),
            volumes,
        };
        config.save(&config_path)?;
        config
    } else {
        existing.expect("existing config")
    };
    let key_path = config.key_path();
    if let Some(src) = opts.import_key.as_deref() {
        key::import_key(&expand_tilde(&src.to_string_lossy()), &key_path)?;
    } else if key::load_key(&key_path)?.is_none() {
        let (new_key, id) = key::generate_key();
        key::save_key(&key_path, &id, &new_key)?;
        println!("Generated new client key {id}. Run `atrium client key backup` to back it up.");
    }
    let (user, home) = current_user_home();
    let bin_dir = system_bin_dir().to_string_lossy().to_string();
    let exe = component_exe()?;
    let exec = format!("{exe} client --config {} run", config_path.display());
    let unit = format!(
        "{}{}",
        unit_header("Atrium client (zero-trust local key, sync and UI)"),
        unit_service(&user, &home, &bin_dir, &exec, &[], 3)
    );
    let mut c = load_components();
    set_component_enabled(&mut c, "client", true)?;
    save_components(&c)?;
    let unit_name = "atrium-client";
    if install_system_unit(unit_name, &unit)? {
        println!("Enabled and started {unit_name}.service");
    } else {
        println!("Client enabled. Start it with: atrium client --config {} run", config_path.display());
    }
    fix_target_ownership(&[
        config_path.clone(),
        key_path.clone(),
        config_path.parent().map(PathBuf::from).unwrap_or_default(),
    ]);
    Ok(())
}

pub(crate) fn enable_storage(args: Vec<OsString>) -> Result<()> {
    let opts: StorageOpts = parse_component("storage", args)?;
    require_service_admin("enable storage")?;
    let path = storage_config_path();
    let existing = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<StorageConfig>(&raw).ok());
    let needs_metadata = existing
        .as_ref()
        .map(|c| c.control_url.trim().is_empty() || c.owner.trim().is_empty())
        .unwrap_or(false);
    let rewrite = opts.force
        || existing.is_none()
        || !opts.volumes.is_empty()
        || opts.id.is_some()
        || opts.coordinator.is_some()
        || opts.control.is_some()
        || needs_metadata;
    let config = if rewrite {
        let volumes = if opts.volumes.is_empty() {
            existing
                .as_ref()
                .map(|c| c.volumes.clone())
                .unwrap_or_default()
        } else {
            opts.volumes
                .iter()
                .map(|s| parse_volume_entry(s))
                .collect::<Result<Vec<_>>>()?
        };
        let coordinator = opts
            .coordinator
            .or_else(|| existing.as_ref().map(|c| c.coordinator_url.clone()))
            .context("--coordinator URL is required to configure storage")?;
        let coordinator = coordinator.trim().trim_end_matches('/').to_string();
        let control_url = opts
            .control
            .or_else(|| existing.as_ref().map(|c| c.control_url.clone()))
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| derive_control_url(&coordinator));
        let owner = existing
            .as_ref()
            .map(|c| c.owner.clone())
            .or_else(|| std::env::var("ATRIUM_COMPONENT_OWNER").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let id = opts
            .id
            .or_else(|| existing.as_ref().map(|c| c.id.clone()))
            .unwrap_or_else(hostname);
        let bind = opts
            .bind
            .or_else(|| existing.as_ref().map(|c| c.bind.clone()))
            .unwrap_or_else(|| "0.0.0.0:7363".to_string());
        let default_port = "7363";
        let port = bind.rsplit(':').next().unwrap_or(default_port);
        let advertise_url = opts
            .advertise_url
            .or_else(|| existing.as_ref().map(|c| c.advertise_url.clone()))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let host = tailscale_ipv4().unwrap_or_else(hostname);
                format!("http://{host}:{port}")
            });
        let location = opts
            .location
            .or_else(|| existing.as_ref().map(|c| c.location.clone()))
            .unwrap_or_else(default_location);
        let config = StorageConfig {
            id,
            bind,
            volumes,
            coordinator_url: coordinator,
            control_url,
            owner,
            advertise_url: advertise_url.trim().trim_end_matches('/').to_string(),
            location,
        };
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec_pretty(&config)?)?;
        std::fs::rename(&tmp, &path)?;
        config
    } else {
        existing.expect("existing storage config")
    };
    let (user, home) = current_user_home();
    let bin_dir = system_bin_dir().to_string_lossy().to_string();
    let exe = component_exe()?;
    let exec = format!("{exe} storage run --config {}", path.display());
    let unit = format!(
        "{}{}",
        unit_header("Atrium storage (encrypted blob store)"),
        unit_service(&user, &home, &bin_dir, &exec, &[], 2)
    );
    let mut c = load_components();
    set_component_enabled(&mut c, "storage", true)?;
    save_components(&c)?;
    let unit_name = "atrium-storage";
    if install_system_unit(unit_name, &unit)? {
        println!("Enabled and started {unit_name}.service (id {})", config.id);
    } else {
        println!("Storage enabled. Start it with: atrium storage run --config {}", path.display());
    }
    fix_target_ownership(&[path.clone(), path.parent().map(PathBuf::from).unwrap_or_default()]);
    Ok(())
}

pub(crate) fn fetch_server_join(server: &str, token: &str) -> Result<Value> {
    let base = server.trim().trim_end_matches('/');
    if base.is_empty() {
        bail!("--server URL is empty");
    }
    let url = format!("{base}/api/mesh/join");
    let response = ureq::post(&url)
        .timeout(std::time::Duration::from_secs(15))
        .send_json(json!({"token": token}))
        .map_err(|err| match err {
            ureq::Error::Status(code, resp) => {
                let body = resp.into_string().unwrap_or_default();
                anyhow::anyhow!("join mesh at {url} failed ({code}): {body}")
            }
            ureq::Error::Transport(err) => anyhow::anyhow!("join mesh at {url} failed: {err}"),
        })?;
    response
        .into_json::<Value>()
        .with_context(|| format!("parse mesh join response from {url}"))
}

pub(crate) fn enable_server(args: Vec<OsString>) -> Result<()> {
    let comp_name = "server";
    require_service_admin("enable server")?;
    let opts: ServerOpts = parse_component(comp_name, args)?;
    let config_path = opts
        .config
        .clone()
        .unwrap_or_else(server_config_path);
    let config_path = expand_tilde(&config_path.to_string_lossy());
    let control_port = 7361;
    let coord_port = 7362;
    let storage_port = 7363;
    let rqlite_http_port = 4001;
    let rqlite_raft_port = 4002;
    let default_id = hostname;
    let join_mesh = opts
        .server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let join_token_arg = opts
        .join_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut rqlite_join = opts
        .rqlite_join
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut joined_new = false;
    let mut join_owner = String::new();
    if !config_path.is_file() {
        let join_token = if let Some(server_url) = join_mesh.as_deref() {
            let token = join_token_arg.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "--join-token is required when joining an existing mesh with --server"
                )
            })?;
            let joined_info = fetch_server_join(server_url, &token)?;
            join_owner = joined_info["owner"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            if rqlite_join.is_none() {
                let target = joined_info["server_join"]["rqlite_join"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !target.is_empty() {
                    rqlite_join = Some(target);
                }
            }
            if rqlite_join.is_none() {
                let detail = joined_info["server_join"]["error"]
                    .as_str()
                    .unwrap_or("no voting rqlite member reported");
                bail!(
                    "could not determine an rqlite join address from {server_url} ({detail}); pass --rqlite-join HOST:4002"
                );
            }
            joined_new = true;
            Some(token)
        } else {
            if !opts.bootstrap {
                bail!(
                    "no server config at {} (pass --bootstrap for the first server, or --server URL --join-token ENROLLMENT_TOKEN to join an existing mesh)",
                    config_path.display()
                );
            }
            None
        };
        let env_owner = std::env::var("ATRIUM_COMPONENT_OWNER")
            .unwrap_or_default()
            .trim()
            .to_string();
        let owner = if !join_owner.trim().is_empty() {
            join_owner.trim().to_string()
        } else if !env_owner.is_empty() {
            env_owner
        } else {
            "default".to_string()
        };
        let location = opts.location.clone().unwrap_or_else(|| "default".to_string());
        let id = opts.id.clone().unwrap_or_else(default_id);
        let data_name = "atrium-data";
        let storage_dir = home_dir().join(data_name).to_string_lossy().to_string();
        let root_name = "Atrium";
        let bootstrap_token = random_token_hex();
        let node_config = json!({
            "control_url": format!("http://127.0.0.1:{control_port}"),
            "id": id,
            "bootstrap_token": bootstrap_token,
            "desired": {
                "node_id": id,
                "owner": owner,
                "location": location,
                "storage_dir": storage_dir,
                "quota_bytes": 0,
                "bind_host": "0.0.0.0",
                "bind_port": storage_port,
                "coordinator_url": format!("http://127.0.0.1:{coord_port}"),
                "advertise_url": "",
                "enabled": true,
                "atrium_root": "",
                "atrium_roots": [],
                "default_atrium_root": format!("~/{root_name}"),
                "ingress_kbps": 0,
                "egress_kbps": 0,
                "personal_volumes": [],
                "storage_volumes": []
            },
            "join_token": join_token,
            "rqlite_join": rqlite_join.clone(),
            "local_dirty": true
        });
        if let Some(parent) = config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&config_path, serde_json::to_vec_pretty(&node_config)?)?;
        if joined_new {
            println!(
                "Joined mesh {}; wrote server config at {}",
                join_mesh.as_deref().unwrap_or(""),
                config_path.display()
            );
        } else {
            println!("Bootstrapped server config at {}", config_path.display());
        }
    }
    let mut node_cfg: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config_path)?)?;
    let bootstrap_token = match node_cfg["bootstrap_token"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(token) => token.to_string(),
        None => {
            let token = random_token_hex();
            if let Some(obj) = node_cfg.as_object_mut() {
                obj.insert("bootstrap_token".into(), json!(token));
            }
            std::fs::write(&config_path, serde_json::to_vec_pretty(&node_cfg)?)?;
            token
        }
    };
    let is_joined = !node_cfg["join_token"].as_str().unwrap_or("").trim().is_empty();
    if rqlite_join.is_none() {
        rqlite_join = node_cfg["rqlite_join"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    let node_id = node_cfg["id"].as_str().unwrap_or(&hostname()).to_string();
    let rqlited = find_rqlited()?;
    let adv = opts
        .rqlite_adv
        .clone()
        .or_else(tailscale_ipv4)
        .unwrap_or_else(hostname);
    let rqlite_dir = home_dir()
        .join(".local")
        .join("share")
        .join("atrium")
        .join("rqlite");
    std::fs::create_dir_all(&rqlite_dir)?;
    let mut rqlite_args = vec![
        "-node-id".to_string(),
        node_id.clone(),
        "-http-addr".into(),
        format!("0.0.0.0:{rqlite_http_port}"),
        "-raft-addr".into(),
        format!("0.0.0.0:{rqlite_raft_port}"),
        "-raft-heartbeat-timeout".into(),
        "3s".into(),
        "-raft-election-timeout".into(),
        "5s".into(),
        "-raft-commit-timeout".into(),
        "500ms".into(),
        "-raft-leader-lease-timeout".into(),
        "2s".into(),
        "-http-adv-addr".into(),
        format!("{adv}:{rqlite_http_port}"),
        "-raft-adv-addr".into(),
        format!("{adv}:{rqlite_raft_port}"),
    ];
    if let Some(join) = rqlite_join.as_deref() {
        rqlite_args.push("-join".into());
        rqlite_args.push(join.to_string());
        rqlite_args.push("-raft-non-voter".into());
    }
    rqlite_args.push(rqlite_dir.to_string_lossy().to_string());
    let (user, home) = current_user_home();
    let exe = component_exe()?;
    let bin_dir = system_bin_dir().to_string_lossy().to_string();
    let rqlite_exec = format!("{} {}", rqlited, shell_quote_args(&rqlite_args));
    let rqlite_unit_name = "atrium-rqlited";
    let server_unit_name = "atrium-server";
    let rqlite_unit = format!(
        "{}{}",
        unit_header("Atrium rqlite metadata store"),
        unit_service(&user, &home, &bin_dir, &rqlite_exec, &[], 2)
    );
    let listen = opts
        .listen
        .unwrap_or_else(|| format!("0.0.0.0:{control_port}"));
    let coord_listen = opts
        .coord_listen
        .unwrap_or_else(|| format!("0.0.0.0:{coord_port}"));
    let edge_bind = opts.edge_bind.unwrap_or_else(|| "0.0.0.0:80".into());
    let replication = std::env::var("ATRIUM_REPLICATION").unwrap_or_else(|_| "2".into());
    let mut exec = format!(
        "{exe} server --config {} run --listen {listen} --coord-listen {coord_listen}",
        config_path.display()
    );
    if !edge_bind.trim().is_empty() {
        exec.push_str(&format!(" --edge-bind {edge_bind}"));
    }
    let env = vec![
        format!("ATRIUM_RQLITE_URL=http://127.0.0.1:{rqlite_http_port}"),
        format!("NODE_ID={node_id}"),
        "ATRIUM_MESH_INPROCESS=1".to_string(),
        format!("ATRIUM_REPLICATION={replication}"),
        format!("ATRIUM_BOOTSTRAP_TOKEN={bootstrap_token}"),
    ];
    let server_unit_fixed = format!(
        "[Unit]\nDescription=Atrium server\nAfter=network-online.target {rqlite_unit_name}.service\nWants=network-online.target\nRequires={rqlite_unit_name}.service\n\n{}",
        unit_service(&user, &home, &bin_dir, &exec, &env, 3)
    );
    fix_target_ownership(&[
        config_path.clone(),
        config_path.parent().map(PathBuf::from).unwrap_or_default(),
        rqlite_dir.clone(),
        home_dir().join(".local").join("share").join("atrium"),
    ]);
    if install_system_unit(rqlite_unit_name, &rqlite_unit)? {
        println!("Enabled and started {rqlite_unit_name}.service");
    }
    let mut c = load_components();
    set_component_enabled(&mut c, comp_name, true)?;
    save_components(&c)?;
    if install_system_unit(server_unit_name, &server_unit_fixed)? {
        println!("Enabled and started {server_unit_name}.service");
        if is_joined {
            println!(
                "Joined server is syncing mesh metadata; control the server via the Atrium GUI or CLI (control API http://127.0.0.1:{}).",
                listen.rsplit(':').next().unwrap_or("7361")
            );
        } else {
            println!(
                "Server enabled. Install Atrium on a client, connect it to this server (for example http://<server-host>:{}), and complete first-run setup there to create the first administrator account and claim this server node.",
                listen.rsplit(':').next().unwrap_or("7361")
            );
        }
    } else {
        println!("Server enabled. Start it with: {exec}");
    }
    Ok(())
}

fn find_rqlited() -> Result<String> {
    if let Ok(path) = std::env::var("ATRIUM_RQLITED_BIN") {
        if !path.trim().is_empty() && Path::new(path.trim()).is_file() {
            return Ok(path);
        }
    }
    #[allow(unused_mut)]
    let mut candidates = vec![
        system_bin_dir().join("rqlited"),
        PathBuf::from("/usr/local/bin/rqlited"),
        PathBuf::from("/usr/bin/rqlited"),
        PathBuf::from("/opt/homebrew/bin/rqlited"),
    ];
    #[cfg(windows)]
    if let Ok(pd) = std::env::var("ProgramData") {
        if !pd.trim().is_empty() {
            candidates.push(
                PathBuf::from(pd)
                    .join("atrium")
                    .join("bin")
                    .join("rqlited.exe"),
            );
        }
    }
    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate.to_string_lossy().to_string());
        }
    }
    bail!("rqlited binary not found; install rqlite or set ATRIUM_RQLITED_BIN")
}

fn random_token_hex() -> String {
    atrium_crypto::random_bytes(24)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn shell_quote_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:=+".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Parser, Debug)]
struct GuiOpts {
    #[arg(long)]
    force: bool,
}

fn gui_asset_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "atrium-gui-windows-x86_64.exe"
    } else if cfg!(target_os = "macos") {
        "atrium-gui-macos-universal.dmg"
    } else {
        "atrium-gui-linux-x86_64"
    }
}

fn gui_install_target() -> PathBuf {
    if cfg!(target_os = "windows") {
        if let Ok(pd) = std::env::var("ProgramData") {
            if !pd.trim().is_empty() {
                return PathBuf::from(pd).join("atrium").join("bin").join("atrium-gui.exe");
            }
        }
        home_dir().join(".local").join("bin").join("atrium-gui.exe")
    } else if cfg!(target_os = "macos") {
        home_dir().join("Applications").join("Atrium.app")
    } else {
        home_dir().join(".local").join("bin").join("atrium-gui")
    }
}

fn download_bytes(url: &str) -> Result<Vec<u8>> {
    let resp = ureq::get(url)
        .timeout(std::time::Duration::from_secs(180))
        .call()
        .with_context(|| format!("download {url}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .read_to_end(&mut bytes)
        .context("read downloaded desktop artifact")?;
    if bytes.is_empty() {
        bail!("downloaded desktop artifact is empty");
    }
    Ok(bytes)
}

fn write_gui_file(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "atrium-gui".into());
    let tmp = target
        .parent()
        .map(|p| p.join(format!("{name}.tmp-{}", std::process::id())))
        .unwrap_or_else(|| PathBuf::from(format!("{name}.tmp-{}", std::process::id())));
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        if target.exists() {
            let old = target.with_extension("old.exe");
            if old.exists() {
                let _ = std::fs::remove_file(&old);
            }
            if std::fs::rename(target, &old).is_ok() {
                if let Err(err) = std::fs::rename(&tmp, target) {
                    let _ = std::fs::rename(&old, target);
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err.into());
                }
                return Ok(());
            }
        }
    }
    std::fs::rename(&tmp, target).with_context(|| format!("replace {}", target.display()))?;
    Ok(())
}

fn install_gui_download(target: &Path, url: &str) -> Result<()> {
    if cfg!(target_os = "macos") {
        return install_gui_macos(target, url);
    }
    if let Ok(src) = std::env::var("ATRIUM_DESKTOP_BINARY") {
        if !src.trim().is_empty() && Path::new(src.trim()).is_file() {
            return install_file(src.trim(), target);
        }
    }
    let bytes = download_bytes(url)?;
    write_gui_file(target, &bytes)
}

fn download_gui_binary_with(
    force: bool,
    repo: &str,
    channel: &str,
    version: Option<&str>,
) -> Result<()> {
    let target = gui_install_target();
    if target.is_file() && !force {
        return Ok(());
    }
    if cfg!(target_os = "macos") && target.is_dir() && !force {
        return Ok(());
    }
    let url = format!(
        "{}/{}",
        atrium_server::version::release_asset_base(repo, channel, version),
        gui_asset_name()
    );
    install_gui_download(&target, &url)
}

fn download_gui_binary(force: bool) -> Result<()> {
    let channel = atrium_server::preferences::preferred_channel();
    download_gui_binary_with(force, atrium_server::version::DEFAULT_REPO, &channel, None)
}

/// Update the installed desktop app alongside the core binary when the GUI
/// component is enabled. Called by `atrium upgrade` (including elevated
/// updates started from the GUI).
pub(crate) fn update_gui_component(
    repo: &str,
    channel: &str,
    version: Option<&str>,
) -> Result<Option<PathBuf>> {
    let c = load_components();
    if !c.gui {
        return Ok(None);
    }
    let target = gui_install_target();
    download_gui_binary_with(true, repo, channel, version)?;
    fix_target_ownership(&[target.clone()]);
    Ok(Some(target))
}

#[cfg(target_os = "macos")]
fn install_gui_macos(target: &Path, url: &str) -> Result<()> {
    let dmg = std::env::temp_dir().join(format!("atrium-gui-{}.dmg", std::process::id()));
    let mount = std::env::temp_dir().join(format!("atrium-dmg-{}", std::process::id()));
    let bytes = download_bytes(url)?;
    std::fs::write(&dmg, &bytes)?;
    std::fs::create_dir_all(&mount)?;
    let attach = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(&mount)
        .arg(&dmg)
        .status()
        .context("mount macOS desktop DMG")?;
    if !attach.success() {
        let _ = std::fs::remove_file(&dmg);
        bail!("hdiutil attach failed for {}", dmg.display());
    }
    let app = std::fs::read_dir(&mount)
        .ok()
        .and_then(|rd| {
            rd.flatten().find_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("app") {
                    Some(p)
                } else {
                    None
                }
            })
        });
    let result = (|| -> Result<()> {
        let app = app.ok_or_else(|| anyhow::anyhow!("no .app found inside desktop DMG"))?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if target.exists() {
            std::fs::remove_dir_all(target)?;
        }
        let status = Command::new("cp")
            .args(["-R"])
            .arg(&app)
            .arg(target)
            .status()
            .context("copy Atrium.app")?;
        if !status.success() {
            bail!("copy Atrium.app failed");
        }
        Ok(())
    })();
    let _ = Command::new("hdiutil").args(["detach", "-quiet"]).arg(&mount).status();
    let _ = std::fs::remove_file(&dmg);
    let _ = std::fs::remove_dir_all(&mount);
    result
}

#[cfg(not(target_os = "macos"))]
fn install_gui_macos(_target: &Path, _url: &str) -> Result<()> {
    Ok(())
}

#[cfg(target_os = "windows")]
fn install_windows_shortcut(target: &Path) -> Result<()> {
    let ps = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path $env:APPDATA 'Microsoft\\Windows\\Start Menu\\Programs\\Atrium.lnk')); $s.TargetPath='{}'; $s.WorkingDirectory=Split-Path '{}'; $s.Save()",
        target.to_string_lossy().replace('\'', "''"),
        target.to_string_lossy().replace('\'', "''")
    );
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .status()
        .context("create Start Menu shortcut")?;
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn install_windows_shortcut(_target: &Path) -> Result<()> {
    Ok(())
}

fn install_file(src: &str, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub(crate) fn enable_gui(args: Vec<OsString>) -> Result<()> {
    let opts: GuiOpts = parse_component("gui", args)?;
    download_gui_binary(opts.force)?;
    #[cfg(target_os = "linux")]
    install_gui_launcher()?;
    #[cfg(target_os = "windows")]
    install_windows_shortcut(&gui_install_target())?;
    #[cfg(target_os = "macos")]
    println!("Installed Atrium.app to {}", gui_install_target().display());
    let mut c = load_components();
    set_component_enabled(&mut c, "gui", true)?;
    save_components(&c)?;
    fix_target_ownership(&[
        gui_install_target(),
        home_dir().join(".local").join("bin"),
        home_dir().join(".local").join("share").join("applications"),
        home_dir().join(".local").join("share").join("icons").join("hicolor"),
        registry_path().parent().map(PathBuf::from).unwrap_or_default(),
    ]);
    println!("GUI app installed.");
    Ok(())
}

fn disable_component(component: &str) -> Result<()> {
    let base = component;
    if base != "gui" {
        require_service_admin(&format!("disable {component}"))?;
    }
    let mut c = load_components();
    match base {
        "client" => {
            disable_system_unit("atrium-client", true)?;
            set_component_enabled(&mut c, component, false)?;
        }
        "storage" => {
            disable_system_unit("atrium-storage", true)?;
            set_component_enabled(&mut c, component, false)?;
        }
        "server" => {
            disable_system_unit("atrium-server", true)?;
            disable_system_unit("atrium-rqlited", false)?;
            set_component_enabled(&mut c, component, false)?;
        }
        "gui" => {
            remove_gui_launcher();
            let target = gui_install_target();
            if target.is_dir() {
                let _ = std::fs::remove_dir_all(&target);
            } else {
                let _ = std::fs::remove_file(&target);
            }
            set_component_enabled(&mut c, component, false)?;
        }
        _ => bail!(
            "unknown component '{component}' (expected one of: {})",
            COMPONENT_NAMES.join(", ")
        ),
    }
    save_components(&c)?;
    println!("Disabled component '{component}' (config/data kept)");
    Ok(())
}

fn component_units(name: &str) -> Vec<String> {
    match name {
        "server" => vec!["atrium-rqlited".to_string(), "atrium-server".to_string()],
        "client" => vec!["atrium-client".to_string()],
        "storage" => vec!["atrium-storage".to_string()],
        _ => Vec::new(),
    }
}

fn restart_component(component: Option<&str>) -> Result<()> {
    require_service_admin("restart")?;
    let c = load_components();
    let mut units = Vec::new();
    match component {
        Some(name) => {
            if !COMPONENT_NAMES.contains(&name) {
                bail!(
                    "unknown component '{name}' (expected one of: {})",
                    COMPONENT_NAMES.join(", ")
                );
            }
            if !component_enabled(&c, name) {
                bail!("component '{name}' is not enabled");
            }
            units = component_units(name);
        }
        None => {
            // Server/rqlited first so dependants restart after metadata.
            for name in ["server", "storage", "client"] {
                if component_enabled(&c, name) {
                    units.extend(component_units(name));
                }
            }
        }
    }
    if units.is_empty() {
        println!("No enabled components to restart.");
        return Ok(());
    }
    for unit in units {
        if restart_system_unit(&unit)? {
            println!("Restarted {unit}.service");
        } else {
            println!("Would restart {unit}.service (systemd unavailable)");
        }
    }
    Ok(())
}

fn status(json_out: bool) -> Result<()> {
    let c = load_components();
    if json_out {
        let mut components = serde_json::Map::new();
        let mut configs = serde_json::Map::new();
        for name in COMPONENT_NAMES {
            components.insert(name.to_string(), json!(component_enabled(&c, name)));
            let path = match name {
                "client" => client_config_path(),
                "storage" => storage_config_path(),
                "gui" => gui_install_target(),
                _ => server_config_path(),
            };
            configs.insert(name.to_string(), json!(path));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "components": components,
                "registry": registry_path(),
                "configs": configs,
            }))?
        );
    } else {
        for name in COMPONENT_NAMES {
            let path = match name {
                "client" => client_config_path(),
                "storage" => storage_config_path(),
                "gui" => gui_install_target(),
                _ => server_config_path(),
            };
            println!(
                "{:<12} {:<8} {}",
                name,
                if component_enabled(&c, name) { "enabled" } else { "disabled" },
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
fn init_windows_defaults() {
    let Ok(pd) = std::env::var("ProgramData") else {
        return;
    };
    if pd.trim().is_empty() {
        return;
    }
    let base = PathBuf::from(pd).join("atrium");
    for (var, file) in [
        ("ATRIUM_COMPONENTS_FILE", "components.json"),
        ("ATRIUM_CLIENT_CONFIG", "client.json"),
        ("ATRIUM_CLIENT_KEY_FILE", "client-key.json"),
        ("ATRIUM_CLIENT_CACHE_DIR", "cache"),
        ("ATRIUM_STORAGE_CONFIG", "storage.json"),
        ("ATRIUM_NODE_CONFIG", "node.json"),
    ] {
        let has_value = std::env::var(var)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if !has_value {
            std::env::set_var(var, base.join(file));
        }
    }
}

#[cfg(not(windows))]
fn init_windows_defaults() {}

pub async fn run_with_args(args: Vec<OsString>) -> Result<()> {
    init_windows_defaults();
    let mut argv = vec![OsString::from("atrium-components")];
    argv.extend(args);
    let cli = ComponentsCli::parse_from(argv);
    match cli.cmd {
        ComponentsCmd::Status { json } => status(json),
        ComponentsCmd::Current => {
            let c = load_components();
            let names: Vec<&str> = COMPONENT_NAMES
                .iter()
                .copied()
                .filter(|name| component_enabled(&c, name))
                .collect();
            println!("{}", names.join(","));
            Ok(())
        }
        ComponentsCmd::Enable { component, args } => {
            if !COMPONENT_NAMES.contains(&component.as_str()) {
                bail!(
                    "unknown component '{component}' (expected one of: {})",
                    COMPONENT_NAMES.join(", ")
                );
            }
            match component.as_str() {
                "client" => enable_client(args),
                "storage" => enable_storage(args),
                "server" => enable_server(args),
                "gui" => enable_gui(args),
                _ => unreachable!(),
            }
        }
        ComponentsCmd::Disable { component } => disable_component(&component),
        ComponentsCmd::Restart { component } => restart_component(component.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_parser_accepts_suffixes() {
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("1K").unwrap(), 1024);
        assert_eq!(parse_size("2G").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("0.5T").unwrap(), 512 * 1024 * 1024 * 1024);
        assert!(parse_size("nope").is_err());
    }

    #[test]
    fn volume_spec_requires_quota() {
        let vol = parse_volume_entry("/tmp/atrium=2G").unwrap();
        assert_eq!(vol.path, "/tmp/atrium");
        assert_eq!(vol.quota_bytes, Some(2 * 1024 * 1024 * 1024));
        assert!(parse_volume_entry("/tmp/atrium").is_err());
    }

    #[test]
    fn server_opts_accept_join_url_and_token() {
        let opts: ServerOpts = parse_component(
            "server",
            vec![
                "--server".into(),
                "http://mesh:7361".into(),
                "--join-token".into(),
                "ame_test".into(),
            ],
        )
        .unwrap();
        assert_eq!(opts.server.as_deref(), Some("http://mesh:7361"));
        assert_eq!(opts.join_token.as_deref(), Some("ame_test"));
        assert!(!opts.bootstrap);
    }
}

// ---------------------------------------------------------------------------
// Storage component daemon
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
struct StorageCli {
    #[command(subcommand)]
    cmd: StorageCmd,
}

#[derive(Subcommand, Debug)]
enum StorageCmd {
    /// Run the storage daemon from a storage.json config and register with the coordinator.
    Run {
        #[arg(long, env = "ATRIUM_STORAGE_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Manage storage volumes in storage.json.
    Volume {
        #[command(subcommand)]
        cmd: StorageVolumeCmd,
    },
}

#[derive(Subcommand, Debug)]
enum StorageVolumeCmd {
    /// List configured storage volumes.
    List {
        #[arg(long, env = "ATRIUM_STORAGE_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Add a storage volume: PATH SIZE (for example /srv/atrium 500G).
    Add {
        path: String,
        size: String,
        #[arg(long, env = "ATRIUM_STORAGE_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Remove a configured storage volume by path.
    Remove {
        path: String,
        #[arg(long, env = "ATRIUM_STORAGE_CONFIG")]
        config: Option<PathBuf>,
    },
}

fn load_storage_config(path: &Path) -> Result<StorageConfig> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read storage config {} (is the storage component enabled?)", path.display()))?;
    serde_json::from_str(&raw).context("parse storage config")
}

fn save_storage_config(path: &Path, cfg: &StorageConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(cfg)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn sync_storage_volumes_to_control(cfg: &StorageConfig) -> Result<()> {
    let node_path = server_config_path();
    let node_cfg: Value = std::fs::read_to_string(&node_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let token = node_cfg["node_token"]
        .as_str()
        .map(str::trim)
        .unwrap_or("");
    if token.is_empty() {
        eprintln!("note: server node token not available yet; add the volume after the server node is registered, or restart the server to resync.");
        return Ok(());
    }
    let control = if !cfg.control_url.trim().is_empty() {
        cfg.control_url.trim().trim_end_matches('/').to_string()
    } else {
        let node_control = node_cfg["control_url"]
            .as_str()
            .map(str::trim)
            .unwrap_or("");
        if !node_control.is_empty() {
            node_control.trim_end_matches('/').to_string()
        } else {
            derive_control_url(&cfg.coordinator_url)
        }
    };
    if control.is_empty() {
        eprintln!("warning: control URL is empty; storage volumes were not synced to the mesh.");
        return Ok(());
    }
    let node_id = node_cfg["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(cfg.id.trim());
    let volumes: Vec<Value> = cfg
        .volumes
        .iter()
        .map(|v| json!({"path": v.path, "quota_bytes": v.quota_bytes.unwrap_or(0)}))
        .collect();
    let url = format!("{control}/api/nodes/{node_id}/storage-volumes");
    match ureq::post(&url)
        .set("x-node-token", token)
        .timeout(std::time::Duration::from_secs(10))
        .send_json(json!({"storage_volumes": volumes}))
    {
        Ok(_) => {}
        Err(ureq::Error::Status(code, resp)) => {
            eprintln!("warning: control plane rejected storage volume sync ({code}): {}", resp.into_string().unwrap_or_default());
        }
        Err(err) => eprintln!("warning: could not sync storage volumes to control plane: {err}"),
    }
    Ok(())
}

fn apply_storage_volume_change(path: &Path, cfg: &StorageConfig) -> Result<()> {
    save_storage_config(path, cfg)?;
    sync_storage_volumes_to_control(cfg)?;
    if restart_system_unit("atrium-storage")? {
        println!("Restarted atrium-storage.service.");
    } else {
        println!("Restart atrium-storage.service to apply the volume change.");
    }
    Ok(())
}

fn normalize_volume_path_arg(raw: &str) -> Result<String> {
    let expanded = expand_tilde(raw.trim());
    let value = expanded.to_string_lossy().trim_end_matches('/').to_string();
    if value.is_empty() {
        bail!("storage volume path is required");
    }
    Ok(value)
}

fn run_storage_volume(cmd: StorageVolumeCmd) -> Result<()> {
    match cmd {
        StorageVolumeCmd::List { config } => {
            let path = config.unwrap_or_else(storage_config_path);
            let cfg = load_storage_config(&path)?;
            if cfg.volumes.is_empty() {
                println!("No storage volumes configured.");
            } else {
                for v in &cfg.volumes {
                    println!(
                        "{}\t{}",
                        v.path,
                        v.quota_bytes
                            .map(|b| format!("{b} bytes"))
                            .unwrap_or_else(|| "unlimited".to_string())
                    );
                }
            }
            Ok(())
        }
        StorageVolumeCmd::Add { path, size, config } => {
            require_service_admin("storage volume add")?;
            let config_path = config.unwrap_or_else(storage_config_path);
            let mut cfg = load_storage_config(&config_path)?;
            let volume_path = normalize_volume_path_arg(&path)?;
            let quota = parse_size(&size)?;
            if quota == 0 {
                bail!("storage capacity must be greater than zero");
            }
            if cfg
                .volumes
                .iter()
                .any(|v| normalize_volume_path_arg(&v.path).ok().as_deref() == Some(volume_path.as_str()))
            {
                bail!("storage volume '{}' is already configured", volume_path);
            }
            cfg.volumes.push(VolumeEntry {
                path: volume_path.clone(),
                quota_bytes: Some(quota),
            });
            apply_storage_volume_change(&config_path, &cfg)?;
            println!("Added storage volume {volume_path} ({quota} bytes).");
            Ok(())
        }
        StorageVolumeCmd::Remove { path, config } => {
            require_service_admin("storage volume remove")?;
            let config_path = config.unwrap_or_else(storage_config_path);
            let mut cfg = load_storage_config(&config_path)?;
            let volume_path = normalize_volume_path_arg(&path)?;
            let before = cfg.volumes.len();
            cfg.volumes.retain(|v| {
                normalize_volume_path_arg(&v.path)
                    .map(|p| p != volume_path)
                    .unwrap_or(true)
            });
            if cfg.volumes.len() == before {
                bail!("storage volume '{}' is not configured", volume_path);
            }
            apply_storage_volume_change(&config_path, &cfg)?;
            println!("Removed storage volume {volume_path}.");
            Ok(())
        }
    }
}

pub async fn run_storage(args: Vec<OsString>) -> Result<()> {
    init_windows_defaults();
    let mut argv = vec![OsString::from("atrium")];
    argv.extend(args);
    let cli = StorageCli::parse_from(argv);
    match cli.cmd {
        StorageCmd::Volume { cmd } => run_storage_volume(cmd),
        StorageCmd::Run { config } => {
            let path = config.unwrap_or_else(|| storage_config_path());
            let cfg: StorageConfig = serde_json::from_str(
                &std::fs::read_to_string(&path)
                    .with_context(|| format!("read storage config {}", path.display()))?,
            )
            .context("parse storage config")?;
            let node_config = StorageNodeConfig {
                id: cfg.id.clone(),
                volumes: cfg
                    .volumes
                    .iter()
                    .map(|v| (expand_tilde(&v.path), v.quota_bytes))
                    .collect(),
            };
            let bind: SocketAddr = cfg
                .bind
                .parse()
                .with_context(|| format!("invalid storage bind '{}'", cfg.bind))?;
            let app = atrium_storage::app(&node_config)?;
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()?;
            let coord = cfg.coordinator_url.trim().trim_end_matches('/').to_string();
            let advertise = if cfg.advertise_url.trim().is_empty() {
                let port = bind.port();
                format!("http://{}:{port}", hostname())
            } else {
                cfg.advertise_url.clone()
            };
            let reg_id = cfg.id.clone();
            let reg_loc = cfg.location.clone();
            let heartbeat_control = if cfg.control_url.trim().is_empty() {
                derive_control_url(&coord)
            } else {
                cfg.control_url.trim().trim_end_matches('/').to_string()
            };
            let heartbeat_id = cfg.id.clone();
            let heartbeat_owner = if cfg.owner.trim().is_empty() {
                "default".to_string()
            } else {
                cfg.owner.trim().to_string()
            };
            let heartbeat_status = {
                let id = cfg.id.clone();
                let bind = cfg.bind.clone();
                let advertise_url = advertise.clone();
                let location = cfg.location.clone();
                let coordinator_url = coord.clone();
                let volumes: Vec<serde_json::Value> = cfg
                    .volumes
                    .iter()
                    .map(|v| {
                        json!({
                            "path": v.path,
                            "quota_bytes": v.quota_bytes,
                        })
                    })
                    .collect();
                move || {
                    json!({
                        "role": "storage",
                        "id": id,
                        "bind": bind,
                        "advertise_url": advertise_url,
                        "location": location,
                        "coordinator_url": coordinator_url,
                        "volumes": volumes,
                    })
                }
            };
            atrium_server::component_heartbeat::spawn_component_heartbeat(
                heartbeat_control,
                heartbeat_id,
                "storage",
                heartbeat_owner,
                None,
                heartbeat_status,
            );
            if cfg.volumes.is_empty() {
                println!("atrium storage '{}' has no volumes configured; register a volume with: sudo atrium storage volume add <path> <size>", cfg.id);
            }
            // Keep the storage component registered even with zero volumes so
            // it stays visible/online; writes fail cleanly until a volume is
            // added instead of the component looking missing.
            if !coord.is_empty() {
                let register_client = client.clone();
                let coord_task = coord.clone();
                tokio::spawn(async move {
                    let url = format!("{coord_task}/api/storage/nodes");
                    loop {
                        match register_client
                            .post(&url)
                            .json(&json!({"id": reg_id, "url": advertise, "location": reg_loc}))
                            .send()
                            .await
                        {
                            Ok(resp) if resp.status().is_success() => {}
                            Ok(resp) => eprintln!("warning: coordinator registration returned {}", resp.status()),
                            Err(err) => eprintln!("warning: coordinator registration failed: {err}"),
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                    }
                });
            } else {
                eprintln!("warning: coordinator_url is empty; storage will not be registered");
            }
            let listener = tokio::net::TcpListener::bind(bind).await?;
            println!(
                "atrium storage '{}' listening on http://{bind} (coordinator {coord})",
                cfg.id
            );
            axum::serve(listener, app).await?;
            Ok(())
        }
    }
}
