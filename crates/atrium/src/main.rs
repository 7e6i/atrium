//! Atrium: one program. Every installed instance is a node running the same
//! stack; the commands below are the roles inside it and the join/upgrade tools.

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::ffi::OsString;

mod components;
mod mesh;
mod service;
mod setup;
mod upgrade;

#[derive(Parser, Debug)]
#[command(name = "atrium", version = atrium_server::version::VERSION, about = "Atrium distributed family data mesh")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run this node (control plane, coordinator, storage, entrypoint).
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Run the zero-trust server role (control plane + coordinator + storage,
    /// no data keys or decryption). Same arguments as `run`.
    Server {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Zero-trust client: local key, client-side crypto, sync and local UI.
    Client {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Manage installed components (client, storage, server).
    Components {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Configure components and install system services (requires sudo).
    Setup {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Run the storage component daemon from storage.json.
    Storage {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Run the storage node role.
    Node {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Run the coordinator role.
    Coord {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Mesh bootstrap/configuration commands.
    Mesh {
        #[command(subcommand)]
        cmd: mesh::MeshCmd,
    },
    /// Join an existing mesh: write this node's config and register it.
    Join {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Run the central control plane (web UI + management API).
    Control {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Run the mesh entrypoint (load balancer for control plane + coordinator).
    Edge {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Download and replace this binary with the latest GitHub release build.
    Upgrade(upgrade::UpgradeArgs),
    /// Run as the Windows service supervisor (installed by install.ps1).
    #[command(hide = true)]
    Service,
}

fn with_prog(extra: Vec<OsString>) -> Vec<OsString> {
    let mut out = vec![OsString::from("atrium")];
    out.extend(extra);
    out
}

fn parse_cli_with_leading_config() -> Cli {
    let raw: Vec<OsString> = std::env::args_os().collect();
    let known = [
        "run", "server", "client", "components", "setup", "storage", "node", "coord", "control", "edge",
        "mesh", "join", "upgrade", "service",
    ];
    let found = raw
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, a)| a.to_str().map(|s| known.contains(&s)).unwrap_or(false))
        .map(|(i, _)| i);
    if let Some(idx) = found {
        let mut rest: Vec<OsString> = vec![raw[0].clone(), raw[idx].clone()];
        let mut config_args: Vec<OsString> = Vec::new();
        let mut i = 1;
        while i < idx {
            if raw[i] == "--config" && i + 1 < idx {
                config_args.push(raw[i].clone());
                config_args.push(raw[i + 1].clone());
                i += 2;
            } else if raw[i]
                .to_str()
                .map(|s| s.starts_with("--config="))
                .unwrap_or(false)
            {
                config_args.push(raw[i].clone());
                i += 1;
            } else {
                rest.push(raw[i].clone());
                i += 1;
            }
        }
        rest.extend(config_args);
        rest.extend(raw[idx + 1..].iter().cloned());
        Cli::parse_from(rest)
    } else {
        Cli::parse_from(raw)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = parse_cli_with_leading_config();
    match cli.cmd {
        None => {
            use clap::CommandFactory;
            let mut cmd = Cli::command();
            cmd.print_help()?;
            println!();
            Ok(())
        }
        Some(Cmd::Run { args }) => {
            // Legacy all-in-one trusted-node mode keeps its server-side key
            // behaviour unless ATRIUM_ZERO_TRUST is explicitly set.
            if std::env::var_os("ATRIUM_ZERO_TRUST").is_none() {
                std::env::set_var("ATRIUM_ZERO_TRUST", "0");
            }
            let mut v = vec![OsString::from("atrium"), OsString::from("run")];
            v.extend(args);
            atrium_node::run_with_args(v).await
        }
        Some(Cmd::Server { args }) => {
            std::env::set_var("ATRIUM_ZERO_TRUST", "1");
            std::env::set_var("ATRIUM_SERVER_ROLE", "1");
            // `atrium server [--config PATH] run ...` forwards the node CLI
            // arguments (including its `run` subcommand) unchanged.
            let mut v = vec![OsString::from("atrium")];
            v.extend(args);
            atrium_node::run_with_args(v).await
        }
        Some(Cmd::Client { args }) => {
            let mut v = vec![OsString::from("atrium")];
            v.extend(args);
            atrium_client::run_with_args(v).await
        }
        Some(Cmd::Components { args }) => components::run_with_args(args).await,
        Some(Cmd::Setup { args }) => setup::run(args).await,
        Some(Cmd::Storage { args }) => components::run_storage(args).await,
        Some(Cmd::Node { args }) => atrium_storage::run_with_args(with_prog(args)).await,
        Some(Cmd::Coord { args }) => atrium_coord::run_with_args(with_prog(args)).await,
        Some(Cmd::Mesh { cmd }) => mesh::run(cmd).await,
        Some(Cmd::Join { args }) => {
            let mut v = vec![OsString::from("atrium"), OsString::from("join")];
            v.extend(args);
            atrium_node::run_with_args(v).await
        }
        Some(Cmd::Control { args }) => atrium_control::run_with_args(with_prog(args)).await,
        Some(Cmd::Edge { args }) => atrium_control::edge::run_with_args(with_prog(args)).await,
        Some(Cmd::Upgrade(args)) => upgrade::run(args).await,
        Some(Cmd::Service) => service::run(),
    }
}
