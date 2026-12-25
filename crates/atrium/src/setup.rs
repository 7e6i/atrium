//! Privileged setup command (`sudo atrium setup`).
//!
//! Mirrors the Tailscale model: the installer only stages the user-local
//! binary; this command is the explicit sudo step that writes component
//! configs as the invoking user and installs/enables system services.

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
    /// Control-plane URL for client/storage components on another machine.
    #[arg(long)]
    mesh_url: Option<String>,
    /// Optional dev control-plane URL when it differs from `--mesh-url`.
    #[arg(long)]
    dev_mesh_url: Option<String>,
    #[arg(long, default_value = "default")]
    owner: String,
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

fn ask_line(prompt: &str) -> String {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return String::new();
    }
    line.trim().to_string()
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
    let bin_dir = target_home().join(".local").join("bin");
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
            chown_target(&target);
            return Ok(());
        }
    }
    let url = "https://github.com/7e6i/atrium/releases/download/dev-latest/atrium-linux-x86_64";
    println!("Downloading dev binary from {url}");
    let resp = ureq::get(url)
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
    chown_target(&target);
    Ok(())
}

fn ensure_rqlited() -> Result<()> {
    if let Ok(explicit) = std::env::var("ATRIUM_RQLITED_BIN") {
        if !explicit.trim().is_empty() && Path::new(explicit.trim()).is_file() {
            return Ok(());
        }
    }
    let bin_dir = target_home().join(".local").join("bin");
    let candidates = [
        bin_dir.join(if cfg!(windows) { "rqlited.exe" } else { "rqlited" }),
        PathBuf::from("/usr/local/bin/rqlited"),
        PathBuf::from("/usr/bin/rqlited"),
    ];
    if candidates.iter().any(|p| p.is_file())
        || std::env::var("PATH")
            .map(|p| p.split(':').any(|d| Path::new(d).join("rqlited").is_file()))
            .unwrap_or(false)
    {
        return Ok(());
    }
    if cfg!(not(target_os = "linux")) || cfg!(not(target_arch = "x86_64")) {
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
    std::fs::create_dir_all(&bin_dir)?;
    let target = bin_dir.join("rqlited");
    std::fs::copy(&extracted, &target)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = std::fs::remove_dir_all(&tmp);
    chown_target(&target);
    println!("Installed {}", target.display());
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
    if !cfg!(target_os = "linux") {
        bail!(
            "`atrium setup` currently installs system services on Linux only. On macOS use `sudo scripts/install-macos.sh`; on Windows run `install.ps1` from an elevated PowerShell."
        );
    }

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
    let owner = opts.owner.trim().to_string();
    let owner = if owner.is_empty() { "default".to_string() } else { owner };

    let default_sync = home.join("Atrium").to_string_lossy().to_string();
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
    if sel.client && mesh_url.is_empty() {
        if interactive {
            let ans = ask_line("\n\tConfigure client\n\tServer URL [http://127.0.0.1:7361]: ");
            if !ans.is_empty() {
                mesh_url = ans.trim().trim_end_matches('/').to_string();
            }
        }
        if mesh_url.is_empty() {
            mesh_url = "http://127.0.0.1:7361".to_string();
        }
    }
    let prod_control = if sel.server && opts.mesh_url.is_none() {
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
    }

    if sel.server {
        let mut args = vec!["--bootstrap".to_string(), "--location".to_string(), location.clone(), "--id".to_string(), host.clone()];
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
            "--owner".to_string(), owner.clone(),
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
            "--owner".to_string(), owner.clone(),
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
    println!("\nSetup complete. Check components with: atrium components status");
    Ok(())
}
