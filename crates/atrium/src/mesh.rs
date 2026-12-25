//! Local mesh metadata helpers: `atrium mesh status` and `atrium mesh reset`.

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

#[derive(Subcommand, Debug)]
pub enum MeshCmd {
    /// Show the local mesh configuration.
    Status {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Delete all mesh metadata from rqlite (and optionally local configs) so
    /// first-run setup can be repeated.
    Reset {
        /// rqlite HTTP endpoint (defaults to ATRIUM_RQLITE_URL or http://127.0.0.1:4001).
        #[arg(long, env = "ATRIUM_RQLITE_URL")]
        rqlite_url: Option<String>,
        /// Skip the confirmation prompt.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Also remove local ~/.config/atrium/mesh.json and node.json.
        #[arg(long)]
        local: bool,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MeshService {
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub tailscale_ip: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MeshConfig {
    pub name: String,
    pub network_mode: String,
    pub control_url: String,
    pub coordinator_url: String,
    #[serde(default)]
    pub services: BTreeMap<String, MeshService>,
    #[serde(default)]
    pub peers: BTreeMap<String, String>,
    #[serde(default)]
    pub join_token: String,
    #[serde(default)]
    pub created_at: f64,
    #[serde(default)]
    pub auth_provider: String,
    #[serde(default)]
    pub public_url: String,
}

fn prompt_line(label: &str, default: &str) -> Result<String> {
    if !io::stdin().is_terminal() {
        return Ok(default.to_string());
    }
    if default.is_empty() {
        print!("{label}: ");
    } else {
        print!("{label} [{default}]: ");
    }
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let value = line.trim();
    if value.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(value.to_string())
    }
}

pub fn mesh_config_path(opt: Option<PathBuf>) -> PathBuf {
    if let Some(p) = opt {
        return p;
    }
    if let Ok(p) = std::env::var("ATRIUM_MESH_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("atrium").join("mesh.json");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("atrium")
            .join("mesh.json");
    }
    PathBuf::from("atrium-mesh.json")
}

pub fn load_mesh_config(path: &Path) -> Result<MeshConfig> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read mesh config {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse mesh config {}", path.display()))
}

pub async fn run(cmd: MeshCmd) -> Result<()> {
    match cmd {
        MeshCmd::Status { config } => {
            let path = mesh_config_path(config);
            let cfg = load_mesh_config(&path)?;
            let mut shown = cfg.clone();
            if !shown.join_token.is_empty() {
                shown.join_token = "<hidden>".into();
            }
            println!("{}", serde_json::to_string_pretty(&shown)?);
            Ok(())
        }
        MeshCmd::Reset {
            rqlite_url,
            yes,
            local,
        } => run_reset(rqlite_url, yes, local).await,
    }
}

async fn run_reset(rqlite_url: Option<String>, yes: bool, local: bool) -> Result<()> {
    if !yes && io::stdin().is_terminal() {
        let answer = prompt_line(
            "Delete ALL mesh metadata (users, nodes, files, settings) from rqlite? [y/N]",
            "n",
        )?;
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(());
        }
    } else if !yes {
        bail!("refusing to reset without --yes when not interactive");
    }
    let url = rqlite_url
        .filter(|u| !u.trim().is_empty())
        .or_else(|| {
            let env = std::env::var("ATRIUM_RQLITE_URL").unwrap_or_default();
            if env.trim().is_empty() {
                None
            } else {
                Some(env)
            }
        })
        .unwrap_or_else(|| "http://127.0.0.1:4001".to_string());
    let auth = std::env::var("ATRIUM_RQLITE_AUTH").unwrap_or_default();
    let db = atrium_rqlite::Db::connect(&url, &auth)
        .with_context(|| format!("connect to rqlite at {url}"))?;
    for table in [
        "users",
        "auth_states",
        "sessions",
        "nodes",
        "settings",
        "warnings",
        "mesh_leases",
        "mesh_nodes",
        "node_latencies",
        "user_keys",
    ] {
        db.execute(&format!("DELETE FROM {table}"), &[])
            .with_context(|| format!("clear {table}"))?;
    }
    for table in ["coord_nodes", "repos", "repo_objects", "coord_leases"] {
        db.execute(&format!("DROP TABLE IF EXISTS {table}"), &[])
            .with_context(|| format!("drop {table}"))?;
    }
    println!("Reset Atrium mesh metadata in rqlite at {url}.");
    if local {
        let mesh = mesh_config_path(None);
        if mesh.exists() {
            std::fs::remove_file(&mesh).ok();
            println!("Removed {}", mesh.display());
        }
        let node = if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                PathBuf::from(xdg).join("atrium").join("node.json")
            } else {
                PathBuf::new()
            }
        } else if let Some(home) = std::env::var("HOME").ok().map(PathBuf::from) {
            home.join(".config").join("atrium").join("node.json")
        } else {
            PathBuf::new()
        };
        if !node.as_os_str().is_empty() && node.exists() {
            std::fs::remove_file(&node).ok();
            println!("Removed {}", node.display());
        }
    }
    Ok(())
}
