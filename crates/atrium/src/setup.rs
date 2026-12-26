//! Privileged setup command (`sudo atrium setup`).
//!
//! The installer stages the binary without privileges; this command is the
//! explicit sudo step that installs the binary into the system bin, writes
//! component configs as the invoking user, and installs/enables system
//! services.

use crate::components;
use anyhow::{bail, Context, Result};
use clap::Parser;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const RQLITE_VERSION: &str = "v10.10.2";

#[derive(Parser, Debug)]
#[command(about = "Configure components and install system services (requires sudo)")]
struct SetupArgs {
    /// Starting point: server, client or custom.
    #[arg(long)]
    preset: Option<String>,
    /// Explicit component list (overrides preset/prompts).
    #[arg(long)]
    components: Option<String>,
    /// Control-plane URL for client/storage components on another machine, or
    /// the existing mesh URL when joining as an additional server.
    #[arg(long)]
    mesh_url: Option<String>,
    /// Per-admin enrollment token used when joining an existing mesh as an additional server.
    #[arg(long = "join-token", alias = "token")]
    join_token: Option<String>,
    /// Optional dev control-plane URL when it differs from `--mesh-url`.
    #[arg(long)]
    dev_mesh_url: Option<String>,
    #[arg(long, default_value = "default")]
    location: String,
    #[arg(long)]
    storage_dir: Option<String>,
    #[arg(long)]
    storage_gb: Option<f64>,
    #[arg(long)]
    sync_dir: Option<String>,
    #[arg(long)]
    edge_bind: Option<String>,
    /// Accept the selected/default answers without prompting.
    #[arg(long, short = 'y')]
    yes: bool,
}

#[derive(Default, Clone, Copy)]
struct Selection {
    client: bool,
    storage: bool,
    server: bool,
    gui: bool,
    dev: bool,
}

fn is_root() -> bool {
    if cfg!(windows) {
        return Command::new("net")
            .arg("session")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false)
}

fn require_root() -> Result<()> {
    if is_root() {
        return Ok(());
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "atrium".to_string());
    if cfg!(windows) {
        bail!(
            "`atrium setup` installs system services and requires Administrator privileges.\nRe-run from an elevated PowerShell: {} setup",
            exe
        );
    }
    let mut args = vec![exe];
    args.extend(std::env::args().skip(1));
    bail!(
        "`atrium setup` installs system services and must be run with sudo.\nRe-run with: sudo {}",
        args.iter()
            .map(|a| if a.contains(' ') { format!("'{a}'") } else { a.clone() })
            .collect::<Vec<_>>()
            .join(" ")
    );
}

fn ask_line_opt(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

fn ask_line(prompt: &str) -> String {
    ask_line_opt(prompt).unwrap_or_default()
}

fn normalize_server_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("Server URL is required.");
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|err| anyhow::anyhow!("Invalid server URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("Server URL must start with http:// or https://.");
    }
    if parsed
        .host_str()
        .map(|host| host.trim().is_empty())
        .unwrap_or(true)
    {
        bail!("Server URL must include a host.");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("Server URL must not include a query or fragment.");
    }
    Ok(trimmed.to_string())
}

fn ask_yes_no(prompt: &str, default: bool) -> bool {
    let suffix = if default { "[Y/n]" } else { "[y/N]" };
    if !std::io::stdin().is_terminal() {
        return default;
    }
    loop {
        let answer = ask_line(&format!("\n\t{prompt} {suffix} "));
        if answer.is_empty() {
            return default;
        }
        match answer.to_ascii_lowercase().as_str() {
            "y" | "yes" | "1" | "true" => return true,
            "n" | "no" | "0" | "false" => return false,
            _ => println!("\tPlease answer y or n."),
        }
    }
}

fn choose_preset(interactive: bool) -> Result<String> {
    if !interactive {
        return Ok("client".to_string());
    }
    loop {
        println!("\n\tSet up this machine as:");
        println!("\t  1) Server - control plane + storage");
        println!("\t  2) Client - local file sync + GUI");
        println!("\t  3) Custom - choose components individually");
        let answer = ask_line("\tChoose a starting point [1/2/3] (default 2): ");
        match answer.to_ascii_lowercase().replace(' ', "").as_str() {
            "" | "2" | "client" | "laptop" => return Ok("client".to_string()),
            "1" | "server" => return Ok("server".to_string()),
            "3" | "custom" => return Ok("custom".to_string()),
            _ => println!("\tEnter 1, 2, or 3."),
        }
    }
}

fn parse_component_list(raw: &str) -> Result<Selection> {
    let mut sel = Selection::default();
    for part in raw.split(',') {
        match part.trim().to_ascii_lowercase().as_str() {
            "client" => sel.client = true,
            "storage" => sel.storage = true,
            "server" => sel.server = true,
            "gui" => sel.gui = true,
            "client-dev" | "storage-dev" | "server-dev" => sel.dev = true,
            "" | "none" => {}
            other => bail!("unknown component '{other}' in --components"),
        }
    }
    Ok(sel)
}

fn derive_coordinator(control: &str) -> String {
    let trimmed = control.trim().trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix(":7361") {
        return format!("{base}:7362");
    }
    if let Some(base) = trimmed.strip_suffix(":7461") {
        return format!("{base}:7462");
    }
    trimmed.to_string()
}

fn derive_dev_control(prod: &str) -> String {
    let trimmed = prod.trim().trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix(":7361") {
        return format!("{base}:7461");
    }
    trimmed.to_string()
}

fn target_home() -> PathBuf {
    // components::home_dir resolves SUDO_USER's home when run via sudo.
    components::home_dir()
}

fn target_bin_dir() -> PathBuf {
    components::system_bin_dir()
}

#[cfg(not(target_os = "windows"))]
fn init_unix_env() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let bin_dir = target_bin_dir();
    std::fs::create_dir_all(&bin_dir)?;
    let current = std::env::current_exe()?;
    let current_name = current
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("atrium");
    let bin_name = if current_name.starts_with("atrium-dev") {
        "atrium-dev"
    } else {
        "atrium"
    };
    let prod_exe = bin_dir.join(bin_name);
    if current != prod_exe {
        let tmp = prod_exe.with_extension(format!("new-{}", std::process::id()));
        std::fs::copy(&current, &tmp)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, &prod_exe)?;
    }
    if bin_name == "atrium" {
        std::env::set_var("ATRIUM_PROD_BIN", &prod_exe);
    } else {
        std::env::set_var("ATRIUM_DEV_BIN", &prod_exe);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn windows_base_dir() -> PathBuf {
    std::env::var("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"))
        .join("atrium")
}

#[cfg(target_os = "windows")]
fn init_windows_env() -> Result<()> {
    let base = windows_base_dir();
    let bin = base.join("bin");
    std::fs::create_dir_all(&bin)?;
    let current = std::env::current_exe()?;
    let prod_exe = bin.join("atrium.exe");
    if current != prod_exe {
        std::fs::copy(&current, &prod_exe)?;
    }
    std::env::set_var("ATRIUM_PROD_BIN", &prod_exe);
    for (var, file) in [
        ("ATRIUM_COMPONENTS_FILE", "components.json"),
        ("ATRIUM_CLIENT_CONFIG", "client.json"),
        ("ATRIUM_CLIENT_KEY_FILE", "client-key.json"),
        ("ATRIUM_CLIENT_CACHE_DIR", "cache"),
        ("ATRIUM_STORAGE_CONFIG", "storage.json"),
        ("ATRIUM_NODE_CONFIG", "node.json"),
        ("ATRIUM_CLIENT_DEV_CONFIG", "client-dev.json"),
        ("ATRIUM_CLIENT_DEV_KEY_FILE", "client-dev-key.json"),
        ("ATRIUM_CLIENT_DEV_CACHE_DIR", "cache-dev"),
        ("ATRIUM_STORAGE_DEV_CONFIG", "storage-dev.json"),
        ("ATRIUM_NODE_DEV_CONFIG", "node-dev.json"),
    ] {
        std::env::set_var(var, base.join(file));
    }
    let dev = bin.join("atrium-dev.exe");
    if dev.is_file() {
        std::env::set_var("ATRIUM_DEV_BIN", &dev);
    }
    let rqlited = bin.join("rqlited.exe");
    if rqlited.is_file() {
        std::env::set_var("ATRIUM_RQLITED_BIN", &rqlited);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn chown_target(path: &Path) {
    #[cfg(unix)]
    {
        if !is_root() {
            return;
        }
        if let Ok(user) = std::env::var("SUDO_USER") {
            let user = user.trim();
            if !user.is_empty() && user != "root" {
                let group = Command::new("id")
                    .args(["-gn", user])
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| user.to_string());
                let _ = Command::new("chown")
                    .args(["-R", &format!("{user}:{group}")])
                    .arg(path)
                    .status();
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn ensure_dev_binary() -> Result<()> {
    let bin_dir = target_bin_dir();
    let target = bin_dir.join(if cfg!(windows) {
        "atrium-dev.exe"
    } else {
        "atrium-dev"
    });
    if target.is_file() {
        return Ok(());
    }
    if let Ok(src) = std::env::var("ATRIUM_DEV_BINARY") {
        if Path::new(src.trim()).is_file() {
            std::fs::create_dir_all(&bin_dir)?;
            std::fs::copy(src.trim(), &target)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
            }
            return Ok(());
        }
    }
    let asset = if cfg!(target_os = "windows") {
        "atrium.exe"
    } else if cfg!(target_os = "macos") {
        "atrium-macos-universal"
    } else {
        "atrium-linux-x86_64"
    };
    let url = format!("https://github.com/7e6i/atrium/releases/download/dev-latest/{asset}");
    println!("Downloading dev binary from {url}");
    let resp = ureq::get(&url)
        .timeout(std::time::Duration::from_secs(180))
        .call()
        .with_context(|| format!("download {url}"))?;
    let mut bytes = Vec::new();
    use std::io::Read;
    resp.into_reader().read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        bail!("downloaded dev binary is empty");
    }
    std::fs::create_dir_all(&bin_dir)?;
    let tmp = target.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, &target)?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn find_file_recursive(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, name) {
                return Some(found);
            }
        }
    }
    None
}

fn rqlited_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("ATRIUM_RQLITED_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_file() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let bin_dir = target_bin_dir();
    let mut candidates = vec![
        bin_dir.join(if cfg!(windows) { "rqlited.exe" } else { "rqlited" }),
        PathBuf::from("/usr/local/bin/rqlited"),
        PathBuf::from("/usr/bin/rqlited"),
        PathBuf::from("/opt/homebrew/bin/rqlited"),
    ];
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(if cfg!(windows) { ';' } else { ':' }) {
            candidates.push(
                Path::new(dir).join(if cfg!(windows) { "rqlited.exe" } else { "rqlited" }),
            );
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn ensure_rqlited() -> Result<()> {
    if rqlited_path().is_some() {
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        bail!("rqlited not found; install rqlite (for example `brew install rqlite`) or set ATRIUM_RQLITED_BIN");
    }
    #[cfg(target_os = "windows")]
    {
        let url = format!(
            "https://github.com/rqlite/rqlite/releases/download/{RQLITE_VERSION}/rqlite-{RQLITE_VERSION}-win64.zip"
        );
        println!("Downloading rqlite {RQLITE_VERSION}");
        let resp = ureq::get(&url)
            .timeout(std::time::Duration::from_secs(180))
            .call()
            .with_context(|| format!("download {url}"))?;
        let tmp = std::env::temp_dir().join(format!("atrium-rqlite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        let zip = tmp.join("rqlite.zip");
        let mut bytes = Vec::new();
        use std::io::Read;
        resp.into_reader().read_to_end(&mut bytes)?;
        std::fs::write(&zip, &bytes)?;
        let extract = tmp.join("extract");
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!(
                "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                zip.display(),
                extract.display()
            ))
            .status()
            .context("extract rqlite")?;
        if !status.success() {
            bail!("could not extract rqlite");
        }
        let extracted = find_file_recursive(&extract, "rqlited.exe")
            .ok_or_else(|| anyhow::anyhow!("rqlite archive did not contain rqlited.exe"))?;
        let bin_dir = target_bin_dir();
        std::fs::create_dir_all(&bin_dir)?;
        let target = bin_dir.join("rqlited.exe");
        std::fs::copy(&extracted, &target)?;
        let _ = std::fs::remove_dir_all(&tmp);
        println!("Installed {}", target.display());
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        if !cfg!(target_arch = "x86_64") {
            bail!("rqlited not found; install rqlite or set ATRIUM_RQLITED_BIN");
        }
        let url = format!(
            "https://github.com/rqlite/rqlite/releases/download/{RQLITE_VERSION}/rqlite-{RQLITE_VERSION}-linux-amd64.tar.gz"
        );
        println!("Downloading rqlite {RQLITE_VERSION}");
        let resp = ureq::get(&url)
            .timeout(std::time::Duration::from_secs(180))
            .call()
            .with_context(|| format!("download {url}"))?;
        let tmp = std::env::temp_dir().join(format!("atrium-rqlite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        let archive = tmp.join("rqlite.tar.gz");
        let mut bytes = Vec::new();
        use std::io::Read;
        resp.into_reader().read_to_end(&mut bytes)?;
        std::fs::write(&archive, &bytes)?;
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&tmp)
            .status()
            .context("extract rqlite")?;
        if !status.success() {
            bail!("could not extract rqlite");
        }
        let extracted = tmp
            .join(format!("rqlite-{RQLITE_VERSION}-linux-amd64"))
            .join("rqlited");
        if !extracted.is_file() {
            bail!("rqlite archive did not contain rqlited");
        }
        let bin_dir = target_bin_dir();
        std::fs::create_dir_all(&bin_dir)?;
        let target = bin_dir.join("rqlited");
        std::fs::copy(&extracted, &target)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
        let _ = std::fs::remove_dir_all(&tmp);
        println!("Installed {}", target.display());
        return Ok(());
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    bail!("rqlited not found; install rqlite or set ATRIUM_RQLITED_BIN");
    #[allow(unreachable_code)]
    Ok(())
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "atrium".to_string())
        .split('.')
        .next()
        .unwrap_or("atrium")
        .to_string()
}

fn os_args(parts: &[String]) -> Vec<OsString> {
    parts.iter().map(OsString::from).collect()
}

pub async fn run(args: Vec<OsString>) -> Result<()> {
    let mut argv = vec![OsString::from("atrium setup")];
    argv.extend(args);
    let opts = SetupArgs::parse_from(argv);
    require_root()?;
    #[cfg(target_os = "windows")]
    init_windows_env()?;
    #[cfg(not(target_os = "windows"))]
    init_unix_env()?;

    let interactive = !opts.yes && std::io::stdin().is_terminal();
    let sel = if let Some(list) = opts.components.as_deref() {
        parse_component_list(list)?
    } else {
        let preset = match opts.preset.as_deref() {
            Some(p) => match p.trim().to_ascii_lowercase().as_str() {
                "server" | "1" => "server".to_string(),
                "client" | "laptop" | "2" => "client".to_string(),
                "custom" | "3" => "custom".to_string(),
                other => bail!("unknown preset '{other}' (expected server, client or custom)"),
            },
            None => choose_preset(interactive)?,
        };
        let base = match preset.as_str() {
            "server" => Selection {
                client: false,
                storage: true,
                server: true,
                gui: false,
                dev: false,
            },
            "client" => Selection {
                client: true,
                storage: false,
                server: false,
                gui: true,
                dev: false,
            },
            _ => Selection {
                client: true,
                storage: true,
                server: false,
                gui: true,
                dev: false,
            },
        };
        if !interactive {
            base
        } else {
            println!("\n\tSee docs/components.md for more details.");
            let client = ask_yes_no("Install Client (local file sync)?", base.client);
            let storage = ask_yes_no("Install Storage (share space with the mesh)?", base.storage);
            let server = ask_yes_no("Install Server (control plane/coordination)?", base.server);
            let gui = ask_yes_no("Install GUI (management app)?", client);
            let dev = ask_yes_no(
                "Install dev components (client-dev, storage-dev, server-dev)?",
                base.dev,
            );
            Selection {
                client,
                storage,
                server,
                gui,
                dev,
            }
        }
    };

    let home = target_home();
    let host = hostname();
    let location = opts.location.trim().to_string();

    let default_sync = home.join("Atrium").to_string_lossy().to_string();
    #[cfg(target_os = "windows")]
    let default_storage = windows_base_dir().join("data").to_string_lossy().to_string();
    #[cfg(not(target_os = "windows"))]
    let default_storage = home.join("atrium-data").to_string_lossy().to_string();
    let mut sync_dir = opts.sync_dir.clone().unwrap_or(default_sync);
    let mut storage_dir = opts.storage_dir.clone().unwrap_or(default_storage);
    let mut storage_gb = opts.storage_gb.unwrap_or(100.0);
    if interactive && sel.storage {
        println!("\n\tConfigure defaults (can change later). See docs/config.md for more details.");
        let ans = ask_line(&format!("\n\tStorage volume [{storage_dir}]: "));
        if !ans.is_empty() {
            storage_dir = ans;
        }
        loop {
            let ans = ask_line(&format!("\n\tStorage capacity (GiB) [{storage_gb}]: "));
            if ans.is_empty() {
                break;
            }
            match ans.parse::<f64>() {
                Ok(v) if v > 0.0 => {
                    storage_gb = v;
                    break;
                }
                _ => println!("\tEnter a positive number."),
            }
        }
    }
    if storage_gb <= 0.0 || !storage_gb.is_finite() {
        bail!("storage capacity must be a positive number");
    }
    let mut mesh_url = opts.mesh_url.clone().unwrap_or_default().trim().trim_end_matches('/').to_string();
    let mut join_token = opts.join_token.clone().unwrap_or_default().trim().to_string();
    let mut server_join = false;
    if sel.server {
        if opts.mesh_url.is_none() && interactive {
            let ans = ask_line(
                "\n\tJoin an existing mesh? Server URL (leave blank to create a new mesh): ",
            );
            if !ans.is_empty() {
                mesh_url = ans.trim().trim_end_matches('/').to_string();
            }
        }
        server_join = !mesh_url.is_empty();
        if server_join && join_token.is_empty() && interactive {
            let ans = ask_line("\tEnrollment token: ");
            join_token = ans.trim().to_string();
        }
        if server_join && join_token.is_empty() {
            bail!("--join-token (enrollment token) is required when --mesh-url points at an existing mesh");
        }
    }
    let mut join_owner = String::new();
    if sel.server && server_join {
        let joined = components::fetch_server_join(&mesh_url, &join_token)?;
        join_owner = joined["owner"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    let owner = if !join_owner.is_empty() {
        join_owner
    } else {
        "default".to_string()
    };
    std::env::set_var("ATRIUM_COMPONENT_OWNER", &owner);
    if sel.client && mesh_url.is_empty() {
        if sel.server && !server_join {
            // Same-machine server + client uses the local control plane.
            mesh_url = "http://127.0.0.1:7361".to_string();
        } else {
            if interactive {
                loop {
                    let Some(ans) = ask_line_opt(
                        "\n\tConfigure client\n\tServer URL (e.g. http://server-host:7361): ",
                    ) else {
                        bail!("Server URL is required.");
                    };
                    if ans.trim().is_empty() {
                        println!("\tServer URL is required.");
                        continue;
                    }
                    match normalize_server_url(&ans) {
                        Ok(url) => {
                            mesh_url = url;
                            break;
                        }
                        Err(err) => println!("\t{err}"),
                    }
                }
            }
            if mesh_url.is_empty() {
                bail!(
                    "--mesh-url is required for client setup (e.g. --mesh-url http://server-host:7361)"
                );
            }
            mesh_url = normalize_server_url(&mesh_url)?;
        }
    } else if sel.client {
        mesh_url = normalize_server_url(&mesh_url)?;
    }
    let prod_control = if sel.server && !server_join {
        "http://127.0.0.1:7361".to_string()
    } else if !mesh_url.is_empty() {
        mesh_url.clone()
    } else {
        "http://127.0.0.1:7361".to_string()
    };
    let prod_coord = derive_coordinator(&prod_control);
    let derived_dev = if let Some(u) = opts.dev_mesh_url.as_deref() {
        u.trim().trim_end_matches('/').to_string()
    } else if !mesh_url.is_empty() {
        derive_dev_control(&mesh_url)
    } else if sel.dev {
        "http://127.0.0.1:7461".to_string()
    } else {
        String::new()
    };
    let dev_control = if derived_dev.is_empty() {
        "http://127.0.0.1:7461".to_string()
    } else {
        derived_dev
    };
    let dev_coord = derive_coordinator(&dev_control);

    if sel.dev {
        ensure_dev_binary()?;
    }
    if sel.server || sel.dev {
        ensure_rqlited()?;
        if let Some(path) = rqlited_path() {
            std::env::set_var("ATRIUM_RQLITED_BIN", path);
        }
    }

    if sel.server {
        let mut args = Vec::new();
        if server_join {
            args.push("--server".to_string());
            args.push(mesh_url.clone());
            args.push("--join-token".to_string());
            args.push(join_token.clone());
        } else {
            args.push("--bootstrap".to_string());
        }
        args.push("--location".to_string());
        args.push(location.clone());
        args.push("--id".to_string());
        args.push(host.clone());
        if let Some(edge) = opts.edge_bind.as_deref() {
            args.push("--edge-bind".to_string());
            args.push(edge.to_string());
        }
        components::enable_server(os_args(&args), false)?;
    }
    if sel.storage {
        let bytes = (storage_gb * 1024.0 * 1024.0 * 1024.0).round() as u64;
        let volume = format!("{storage_dir}={bytes}");
        let args = vec![
            "--id".to_string(), host.clone(),
            "--coordinator".to_string(), prod_coord.clone(),
            "--control".to_string(), prod_control.clone(),
            "--volume".to_string(), volume,
            "--location".to_string(), location.clone(),
        ];
        components::enable_storage(os_args(&args), false)?;
    }
    if sel.client {
        let mut args = vec![
            "--server".to_string(), prod_control.clone(),
            "--volume".to_string(), sync_dir.clone(),
            "--listen".to_string(), "127.0.0.1:7360".to_string(),
        ];
        if !prod_coord.is_empty() {
            args.push("--coordinator".to_string());
            args.push(prod_coord.clone());
        }
        components::enable_client(os_args(&args), false)?;
    }
    if sel.gui {
        components::enable_gui(Vec::new())?;
    }

    let dev_sync = home.join("Atrium-dev").to_string_lossy().to_string();
    #[cfg(target_os = "windows")]
    let dev_storage = windows_base_dir().join("data-dev").to_string_lossy().to_string();
    #[cfg(not(target_os = "windows"))]
    let dev_storage = home.join("atrium-data-dev").to_string_lossy().to_string();
    if sel.dev {
        let mut server_args = vec![
            "--bootstrap".to_string(),
            "--location".to_string(),
            location.clone(),
            "--id".to_string(),
            format!("{host}-dev"),
        ];
        if let Some(edge) = opts.edge_bind.as_deref() {
            let dev_edge = if edge == "0.0.0.0:80" { "127.0.0.1:8080" } else { edge };
            server_args.push("--edge-bind".to_string());
            server_args.push(dev_edge.to_string());
        }
        components::enable_server(os_args(&server_args), true)?;
        let dev_bytes = 10u64 * 1024 * 1024 * 1024;
        let dev_volume = format!("{dev_storage}={dev_bytes}");
        let storage_args = vec![
            "--id".to_string(), format!("{host}-dev"),
            "--coordinator".to_string(), dev_coord.clone(),
            "--control".to_string(), dev_control.clone(),
            "--volume".to_string(), dev_volume,
            "--location".to_string(), location.clone(),
        ];
        components::enable_storage(os_args(&storage_args), true)?;
        let client_args = vec![
            "--server".to_string(), dev_control.clone(),
            "--volume".to_string(), dev_sync,
            "--listen".to_string(), "127.0.0.1:7460".to_string(),
            "--coordinator".to_string(), dev_coord,
        ];
        components::enable_client(os_args(&client_args), true)?;
    }

    let _ = &mut sync_dir;
    let _ = &mut storage_dir;

    #[cfg(target_os = "windows")]
    install_windows_service(&host)?;
    #[cfg(target_os = "macos")]
    install_launchd_services(sel, &home, &host, &target_user_name())?;

    println!("\nSetup complete. Check components with: atrium components status");
    Ok(())
}

#[cfg(target_os = "macos")]
fn target_user_name() -> String {
    #[cfg(unix)]
    if let Ok(user) = std::env::var("SUDO_USER") {
        let user = user.trim();
        if !user.is_empty() && user != "root" {
            return user.to_string();
        }
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "atrium".to_string())
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn node_rqlite_join(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let config: serde_json::Value = serde_json::from_str(&raw).ok()?;
    config["rqlite_join"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(target_os = "windows")]
fn tailscale_ipv4() -> String {
    for candidate in ["tailscale", r"C:\Program Files\Tailscale\tailscale.exe"] {
        if let Ok(out) = Command::new(candidate).args(["ip", "-4"]).output() {
            if out.status.success() {
                if let Ok(text) = String::from_utf8(out.stdout) {
                    if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
                        return line.to_string();
                    }
                }
            }
        }
    }
    String::new()
}

#[cfg(target_os = "windows")]
fn install_windows_service(host: &str) -> Result<()> {
    let base = windows_base_dir();
    let bin = base.join("bin");
    let exe = bin.join("atrium.exe");
    let dev_exe = bin.join("atrium-dev.exe");
    let rqlite_exe = rqlited_path().unwrap_or_else(|| bin.join("rqlited.exe"));
    if !exe.is_file() {
        bail!("Atrium binary not found at {}", exe.display());
    }
    let base_s = base.to_string_lossy().to_string();
    let bin_s = bin.to_string_lossy().to_string();
    let exe_s = exe.to_string_lossy().to_string();
    let dev_s = dev_exe.to_string_lossy().to_string();
    let rq_s = rqlite_exe.to_string_lossy().to_string();
    let adv = tailscale_ipv4();

    let mut children: Vec<serde_json::Value> = Vec::new();
    children.push(serde_json::json!({
        "name": "client", "component": "client", "exe": exe_s,
        "args": ["client", "--config", format!("{base_s}\\client.json"), "run"]
    }));
    children.push(serde_json::json!({
        "name": "storage", "component": "storage", "exe": exe_s,
        "args": ["storage", "run", "--config", format!("{base_s}\\storage.json")]
    }));
    children.push(serde_json::json!({
        "name": "client-dev", "component": "client-dev", "exe": dev_s,
        "args": ["client", "--config", format!("{base_s}\\client-dev.json"), "run"]
    }));
    children.push(serde_json::json!({
        "name": "storage-dev", "component": "storage-dev", "exe": dev_s,
        "args": ["storage", "run", "--config", format!("{base_s}\\storage-dev.json")]
    }));
    if rqlite_exe.is_file() {
        let rqlite_dir = base.join("data").join("rqlite");
        std::fs::create_dir_all(&rqlite_dir)?;
        let rqlite_join = node_rqlite_join(&base.join("node.json"));
        let mut rq_args = vec![
            "-node-id".to_string(), host.to_string(),
            "-http-addr".to_string(), "0.0.0.0:4001".to_string(),
            "-raft-addr".to_string(), "0.0.0.0:4002".to_string(),
            "-raft-heartbeat-timeout".to_string(), "3s".to_string(),
            "-raft-election-timeout".to_string(), "5s".to_string(),
            "-raft-commit-timeout".to_string(), "500ms".to_string(),
            "-raft-leader-lease-timeout".to_string(), "2s".to_string(),
        ];
        if !adv.is_empty() {
            rq_args.push("-http-adv-addr".to_string());
            rq_args.push(format!("{adv}:4001"));
            rq_args.push("-raft-adv-addr".to_string());
            rq_args.push(format!("{adv}:4002"));
        }
        if let Some(join) = rqlite_join.as_deref() {
            rq_args.push("-join".to_string());
            rq_args.push(join.to_string());
            rq_args.push("-raft-non-voter".to_string());
        }
        rq_args.push(rqlite_dir.to_string_lossy().to_string());
        children.push(serde_json::json!({
            "name": "rqlited", "component": "rqlited", "exe": rq_s, "args": rq_args
        }));
        children.push(serde_json::json!({
            "name": "server", "component": "server", "exe": exe_s,
            "args": ["server", "--config", format!("{base_s}\\node.json"), "run",
                     "--listen", "0.0.0.0:7361", "--coord-listen", "0.0.0.0:7362",
                     "--edge-bind", "0.0.0.0:80"],
            "env": {
                "NODE_ID": host,
                "ATRIUM_RQLITE_URL": "http://127.0.0.1:4001",
                "ATRIUM_MESH_INPROCESS": "1",
                "ATRIUM_ZERO_TRUST": "1",
                "ATRIUM_SERVER_ROLE": "1",
                "ATRIUM_REPLICATION": "2"
            }
        }));

        let rqlite_dev_dir = base.join("data-dev").join("rqlite");
        std::fs::create_dir_all(&rqlite_dev_dir)?;
        let mut rq_dev_args = vec![
            "-node-id".to_string(), format!("{host}-dev"),
            "-http-addr".to_string(), "0.0.0.0:4401".to_string(),
            "-raft-addr".to_string(), "0.0.0.0:4402".to_string(),
            "-raft-heartbeat-timeout".to_string(), "3s".to_string(),
            "-raft-election-timeout".to_string(), "5s".to_string(),
            "-raft-commit-timeout".to_string(), "500ms".to_string(),
            "-raft-leader-lease-timeout".to_string(), "2s".to_string(),
        ];
        if !adv.is_empty() {
            rq_dev_args.push("-http-adv-addr".to_string());
            rq_dev_args.push(format!("{adv}:4401"));
            rq_dev_args.push("-raft-adv-addr".to_string());
            rq_dev_args.push(format!("{adv}:4402"));
        }
        rq_dev_args.push(rqlite_dev_dir.to_string_lossy().to_string());
        children.push(serde_json::json!({
            "name": "rqlited-dev", "component": "rqlited-dev", "exe": rq_s, "args": rq_dev_args
        }));
        children.push(serde_json::json!({
            "name": "server-dev", "component": "server-dev", "exe": dev_s,
            "args": ["server", "--config", format!("{base_s}\\node-dev.json"), "run",
                     "--listen", "0.0.0.0:7461", "--coord-listen", "0.0.0.0:7462",
                     "--edge-bind", "127.0.0.1:8080"],
            "env": {
                "NODE_ID": format!("{host}-dev"),
                "ATRIUM_RQLITE_URL": "http://127.0.0.1:4401",
                "ATRIUM_MESH_INPROCESS": "1",
                "ATRIUM_ZERO_TRUST": "1",
                "ATRIUM_SERVER_ROLE": "1",
                "ATRIUM_REPLICATION": "1"
            }
        }));
    }
    let log_dir = base.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let service_json = serde_json::json!({
        "log_dir": log_dir.to_string_lossy(),
        "children": children,
    });
    std::fs::write(
        base.join("service.json"),
        serde_json::to_vec_pretty(&service_json)?,
    )?;
    let _ = &bin_s;

    for port in [7360, 7361, 7362, 7363, 7460, 7461, 7462, 7463, 80, 8080, 8081, 4001, 4002, 4401, 4402] {
        let _ = Command::new("netsh")
            .args([
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name=Atrium node {port}"),
                "dir=in",
                "action=allow",
                "protocol=TCP",
                &format!("localport={port}"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    let _ = Command::new("sc.exe").args(["stop", "AtriumNode"]).status();
    std::thread::sleep(std::time::Duration::from_millis(800));
    let _ = Command::new("sc.exe").args(["delete", "AtriumNode"]).status();
    std::thread::sleep(std::time::Duration::from_millis(800));

    let bin_path = format!("\"{}\" service", exe.display());
    let status = Command::new("sc.exe")
        .args([
            "create",
            "AtriumNode",
            "binPath=",
            &bin_path,
            "start=",
            "auto",
            "DisplayName=",
            "Atrium Node",
        ])
        .status()
        .context("create AtriumNode Windows service")?;
    if !status.success() {
        bail!("sc.exe create AtriumNode failed with {status}");
    }
    let _ = Command::new("sc.exe")
        .args(["description", "AtriumNode", "Atrium components: client, storage, server"])
        .status();
    let _ = Command::new("sc.exe")
        .args([
            "failure",
            "AtriumNode",
            "reset=",
            "86400",
            "actions=",
            "restart/5000/restart/5000/restart/5000",
        ])
        .status();
    let status = Command::new("sc.exe")
        .args(["start", "AtriumNode"])
        .status()
        .context("start AtriumNode Windows service")?;
    if !status.success() {
        bail!("sc.exe start AtriumNode failed with {status}");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(target_os = "macos")]
fn mac_tailscale_ipv4() -> String {
    Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string))
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn write_launchd_daemon(
    label: &str,
    program: &Path,
    args: &[String],
    envs: &[(&str, String)],
    user: &str,
    home: &Path,
) -> Result<()> {
    let log_dir = home.join("Library").join("Logs").join("Atrium");
    std::fs::create_dir_all(&log_dir)?;
    chown_target(&log_dir);
    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    xml.push_str("<plist version=\"1.0\"><dict>\n");
    xml.push_str(&format!("  <key>Label</key><string>{}</string>\n", xml_escape(label)));
    xml.push_str(&format!("  <key>UserName</key><string>{}</string>\n", xml_escape(user)));
    xml.push_str(&format!("  <key>WorkingDirectory</key><string>{}</string>\n", xml_escape(&home.to_string_lossy())));
    xml.push_str("  <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><true/>\n");
    xml.push_str(&format!("  <key>StandardOutPath</key><string>{}/{}.out.log</string>\n", xml_escape(&log_dir.to_string_lossy()), xml_escape(label)));
    xml.push_str(&format!("  <key>StandardErrorPath</key><string>{}/{}.err.log</string>\n", xml_escape(&log_dir.to_string_lossy()), xml_escape(label)));
    xml.push_str("  <key>ProgramArguments</key><array>\n");
    xml.push_str(&format!("    <string>{}</string>\n", xml_escape(&program.to_string_lossy())));
    for arg in args {
        xml.push_str(&format!("    <string>{}</string>\n", xml_escape(arg)));
    }
    xml.push_str("  </array>\n");
    if !envs.is_empty() {
        xml.push_str("  <key>EnvironmentVariables</key><dict>\n");
        for (key, value) in envs {
            xml.push_str(&format!("    <key>{}</key><string>{}</string>\n", xml_escape(key), xml_escape(value)));
        }
        xml.push_str("  </dict>\n");
    }
    xml.push_str("</dict></plist>\n");

    let target = PathBuf::from(format!("/Library/LaunchDaemons/{label}.plist"));
    std::fs::write(&target, xml)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))?;
    }
    let _ = Command::new("chown")
        .args(["root:wheel"])
        .arg(&target)
        .status();
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("system/{label}")])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let status = Command::new("launchctl")
        .arg("bootstrap")
        .arg("system")
        .arg(&target)
        .status()
        .with_context(|| format!("bootstrap launchd daemon {label}"))?;
    if !status.success() {
        bail!("launchctl bootstrap failed for {label}");
    }
    let _ = Command::new("launchctl")
        .args(["enable", &format!("system/{label}")])
        .status();
    let _ = Command::new("launchctl")
        .args(["kickstart", "-k", &format!("system/{label}")])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    println!("Loaded launchd daemon {label}");
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_launchd_services(sel: Selection, home: &Path, host: &str, user: &str) -> Result<()> {
    let bin_dir = target_bin_dir();
    let prod = bin_dir.join("atrium");
    let dev = bin_dir.join("atrium-dev");
    let rqlited = rqlited_path().ok_or_else(|| anyhow::anyhow!("rqlited not found; install rqlite or set ATRIUM_RQLITED_BIN"))?;
    let config_dir = home.join(".config").join("atrium");
    let adv = mac_tailscale_ipv4();
    let adv = if adv.is_empty() { host.to_string() } else { adv };

    if sel.server || sel.dev {
        let (rq_label, rq_args, rq_data, rq_http, rq_raft) = if sel.server {
            let mut args = vec![
                "-node-id".to_string(), host.to_string(),
                "-http-addr".to_string(), "0.0.0.0:4001".to_string(),
                "-raft-addr".to_string(), "0.0.0.0:4002".to_string(),
                "-raft-heartbeat-timeout".to_string(), "3s".to_string(),
                "-raft-election-timeout".to_string(), "5s".to_string(),
                "-raft-commit-timeout".to_string(), "500ms".to_string(),
                "-raft-leader-lease-timeout".to_string(), "2s".to_string(),
                "-http-adv-addr".to_string(), format!("{adv}:4001"),
                "-raft-adv-addr".to_string(), format!("{adv}:4002"),
            ];
            let join = node_rqlite_join(&config_dir.join("node.json"));
            if let Some(join) = join.as_deref() {
                args.push("-join".to_string());
                args.push(join.to_string());
                args.push("-raft-non-voter".to_string());
            }
            let data = home.join(".local").join("share").join("atrium").join("rqlite");
            std::fs::create_dir_all(&data)?;
            chown_target(&data);
            args.push(data.to_string_lossy().to_string());
            ("net.atrium.rqlited", args, data, 4001, 4002)
        } else {
            ("", Vec::new(), PathBuf::new(), 0, 0)
        };
        if sel.server {
            write_launchd_daemon(&rq_label, &rqlited, &rq_args, &[], user, home)?;
            let _ = (rq_data, rq_http, rq_raft);
            let mut server_args = vec![
                "server".to_string(),
                "--config".to_string(),
                config_dir.join("node.json").to_string_lossy().to_string(),
                "run".to_string(),
                "--listen".to_string(), "0.0.0.0:7361".to_string(),
                "--coord-listen".to_string(), "0.0.0.0:7362".to_string(),
                "--edge-bind".to_string(), "0.0.0.0:80".to_string(),
            ];
            let _ = &mut server_args;
            let envs = vec![
                ("NODE_ID", host.to_string()),
                ("ATRIUM_RQLITE_URL", "http://127.0.0.1:4001".to_string()),
                ("ATRIUM_MESH_INPROCESS", "1".to_string()),
                ("ATRIUM_ZERO_TRUST", "1".to_string()),
                ("ATRIUM_SERVER_ROLE", "1".to_string()),
                ("ATRIUM_REPLICATION", "2".to_string()),
            ];
            write_launchd_daemon("net.atrium.server", &prod, &server_args, &envs, user, home)?;
        }
        if sel.dev {
            let mut args = vec![
                "-node-id".to_string(), format!("{host}-dev"),
                "-http-addr".to_string(), "0.0.0.0:4401".to_string(),
                "-raft-addr".to_string(), "0.0.0.0:4402".to_string(),
                "-raft-heartbeat-timeout".to_string(), "3s".to_string(),
                "-raft-election-timeout".to_string(), "5s".to_string(),
                "-raft-commit-timeout".to_string(), "500ms".to_string(),
                "-raft-leader-lease-timeout".to_string(), "2s".to_string(),
                "-http-adv-addr".to_string(), format!("{adv}:4401"),
                "-raft-adv-addr".to_string(), format!("{adv}:4402"),
            ];
            let data = home.join(".local").join("share").join("atrium").join("rqlite-dev");
            std::fs::create_dir_all(&data)?;
            chown_target(&data);
            args.push(data.to_string_lossy().to_string());
            write_launchd_daemon("net.atrium.rqlited-dev", &rqlited, &args, &[], user, home)?;
            let server_args = vec![
                "server".to_string(),
                "--config".to_string(),
                config_dir.join("node-dev.json").to_string_lossy().to_string(),
                "run".to_string(),
                "--listen".to_string(), "0.0.0.0:7461".to_string(),
                "--coord-listen".to_string(), "0.0.0.0:7462".to_string(),
                "--edge-bind".to_string(), "127.0.0.1:8080".to_string(),
            ];
            let envs = vec![
                ("NODE_ID", format!("{host}-dev")),
                ("ATRIUM_RQLITE_URL", "http://127.0.0.1:4401".to_string()),
                ("ATRIUM_MESH_INPROCESS", "1".to_string()),
                ("ATRIUM_ZERO_TRUST", "1".to_string()),
                ("ATRIUM_SERVER_ROLE", "1".to_string()),
                ("ATRIUM_REPLICATION", "1".to_string()),
            ];
            write_launchd_daemon("net.atrium.server-dev", &dev, &server_args, &envs, user, home)?;
        }
    }
    if sel.client {
        let args = vec![
            "client".to_string(),
            "--config".to_string(),
            config_dir.join("client.json").to_string_lossy().to_string(),
            "run".to_string(),
        ];
        write_launchd_daemon("net.atrium.client", &prod, &args, &[], user, home)?;
    }
    if sel.storage {
        let args = vec![
            "storage".to_string(),
            "run".to_string(),
            "--config".to_string(),
            config_dir.join("storage.json").to_string_lossy().to_string(),
        ];
        write_launchd_daemon("net.atrium.storage", &prod, &args, &[], user, home)?;
    }
    if sel.dev {
        let args = vec![
            "client".to_string(),
            "--config".to_string(),
            config_dir.join("client-dev.json").to_string_lossy().to_string(),
            "run".to_string(),
        ];
        write_launchd_daemon("net.atrium.client-dev", &dev, &args, &[], user, home)?;
        let args = vec![
            "storage".to_string(),
            "run".to_string(),
            "--config".to_string(),
            config_dir.join("storage-dev.json").to_string_lossy().to_string(),
        ];
        write_launchd_daemon("net.atrium.storage-dev", &dev, &args, &[], user, home)?;
    }
    Ok(())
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
