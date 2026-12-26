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
    #[arg(long, default_value = "default")]
    location: String,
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

fn require_root() -> Result<()> {
    if is_root() {
        return Ok(());
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "atrium".to_string());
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

fn target_home() -> PathBuf {
    // components::home_dir resolves SUDO_USER's home when run via sudo.
    components::home_dir()
}

fn target_bin_dir() -> PathBuf {
    components::system_bin_dir()
}

fn init_unix_env() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let bin_dir = target_bin_dir();
    std::fs::create_dir_all(&bin_dir)?;
    let current = std::env::current_exe()?;
    let prod_exe = bin_dir.join("atrium");
    if current != prod_exe {
        let tmp = prod_exe.with_extension(format!("new-{}", std::process::id()));
        std::fs::copy(&current, &tmp)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, &prod_exe)?;
    }
    std::env::set_var("ATRIUM_PROD_BIN", &prod_exe);
    Ok(())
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
        bin_dir.join("rqlited"),
        PathBuf::from("/usr/local/bin/rqlited"),
        PathBuf::from("/usr/bin/rqlited"),
    ];
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            candidates.push(Path::new(dir).join("rqlited"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn ensure_rqlited() -> Result<()> {
    if rqlited_path().is_some() {
        return Ok(());
    }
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
    Ok(())
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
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
            },
            "client" => Selection {
                client: true,
                storage: false,
                server: false,
                gui: true,
            },
            _ => Selection {
                client: true,
                storage: true,
                server: false,
                gui: true,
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
            Selection {
                client,
                storage,
                server,
                gui,
            }
        }
    };

    let home = target_home();
    let host = hostname();
    let location = opts.location.trim().to_string();

    let default_sync = home.join("Atrium").to_string_lossy().to_string();
    let mut sync_dir = opts.sync_dir.clone().unwrap_or(default_sync);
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
    if sel.client && !mesh_url.is_empty() {
        mesh_url = normalize_server_url(&mesh_url)?;
    }
    let prod_control = if sel.server && !server_join {
        "http://127.0.0.1:7361".to_string()
    } else {
        mesh_url.clone()
    };
    let prod_coord = derive_coordinator(&prod_control);

    if sel.server {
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
        components::enable_server(os_args(&args))?;
    }
    if sel.storage {
        let args = vec![
            "--id".to_string(), host.clone(),
            "--coordinator".to_string(), prod_coord.clone(),
            "--control".to_string(), prod_control.clone(),
            "--location".to_string(), location.clone(),
        ];
        components::enable_storage(os_args(&args))?;
    }
    if sel.client {
        let mut args = vec![
            "--volume".to_string(), sync_dir.clone(),
            "--listen".to_string(), "127.0.0.1:7360".to_string(),
        ];
        if !prod_control.is_empty() {
            args.push("--server".to_string());
            args.push(prod_control.clone());
        }
        if !prod_coord.is_empty() {
            args.push("--coordinator".to_string());
            args.push(prod_coord.clone());
        }
        components::enable_client(os_args(&args))?;
    }
    if sel.gui {
        components::enable_gui(Vec::new())?;
    }

    let _ = &mut sync_dir;

    println!("\nSetup complete. Check components with: atrium components status");
    if sel.storage {
        println!("Storage is installed with no volumes. After claiming the server, add one with: sudo atrium storage volume add <path> <size>");
    }
    if sel.client {
        if prod_control.is_empty() {
            println!("Open the Atrium client UI at http://127.0.0.1:7360 (or the Atrium GUI) to enter the server URL and sign in.");
        } else {
            println!("Open the Atrium client UI at http://127.0.0.1:7360 (or the Atrium GUI) to sign in.");
        }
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
