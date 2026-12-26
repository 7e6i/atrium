//! Atrium zero-trust client.
//!
//! The client owns the user's data key (in a mode-0600 local key file), builds
//! and reads encrypted restic snapshots directly against storage nodes via the
//! coordinator, keeps an encrypted local tree cache, and serves the Vue UI + a
//! local file API on loopback. Servers only authenticate, route and store
//! ciphertext; they never receive the key or plaintext.

pub mod api;
pub mod assets;
pub mod config;
pub mod key;
pub mod sync;
pub mod update;
pub mod vault;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::{default_config_path, expand_tilde, ClientConfig, VolumeConfig};
use serde_json::json;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use api::ClientApiState;
use sync::ClientCore;

#[derive(Parser, Debug)]
#[command(name = "atrium client", about = "Atrium zero-trust desktop/server client")]
struct Cli {
    /// Client config path (defaults to ATRIUM_CLIENT_CONFIG or ~/.config/atrium/client.json).
    #[arg(long, env = "ATRIUM_CLIENT_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Create a client config and local key (generate a new key or import a legacy node-key.json).
    Init {
        #[arg(long)]
        server: String,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        coordinator: Option<String>,
        /// Personal folder to sync (repeatable). May be given as NAME=PATH.
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Import an existing key file (e.g. ~/.config/atrium/node-key.json).
        #[arg(long)]
        import_key: Option<PathBuf>,
        #[arg(long)]
        listen: Option<String>,
        #[arg(long)]
        device_id: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Manage the client-held encryption key and its encrypted server vault backup.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// Run the client daemon: background sync + local UI/file API.
    Run {
        #[arg(long)]
        listen: Option<String>,
    },
    /// Run one sync pass over the configured volumes.
    Sync,
    /// List a folder in the logical Atrium (decrypted locally).
    Ls {
        #[arg(long, default_value = "")]
        path: String,
    },
    /// Download/decrypt a file to stdout or a local path.
    Cat {
        #[arg(long)]
        path: String,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Encrypt and upload a local file into the logical Atrium.
    Upload {
        #[arg(long)]
        path: String,
        #[arg(long)]
        file: PathBuf,
    },
    /// List snapshots in the owner's repository.
    Snapshots,
    /// Restore a snapshot into a local directory.
    Restore {
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        target: PathBuf,
    },
    /// Show client configuration and status summary.
    Status,
}

#[derive(Subcommand, Debug)]
enum KeyCmd {
    Show,
    /// Wrap the key locally with a vault passphrase and upload the ciphertext to the server.
    Backup,
    /// Fetch the encrypted vault from the server and unwrap it locally with the vault passphrase.
    Restore {
        #[arg(long)]
        force: bool,
    },
    /// Export the raw key file for offline backup.
    Export {
        #[arg(long)]
        file: PathBuf,
    },
    /// Import a raw key file.
    Import {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        force: bool,
    },
}

fn secret(env_name: &str, prompt: &str) -> Result<String> {
    if let Ok(value) = std::env::var(env_name) {
        if !value.is_empty() {
            return Ok(value);
        }
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("read secret from stdin")?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn resolve_config_path(path: Option<PathBuf>) -> PathBuf {
    path.unwrap_or_else(default_config_path)
}

fn load_core(path: Option<PathBuf>) -> Result<(PathBuf, ClientConfig, ClientCore)> {
    let config_path = resolve_config_path(path);
    let config = ClientConfig::load(&config_path)?;
    let key_path = config.key_path();
    let (key_id, key) = key::load_key(&key_path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "no client key at {} (run `atrium client init`, `key import`, or `key restore`)",
            key_path.display()
        )
    })?;
    let core = ClientCore::new(config.clone(), key_id, key);
    Ok((config_path, config, core))
}

fn parse_volume(spec: &str) -> VolumeConfig {
    if let Some((name, path)) = spec.split_once('=') {
        let mut volume = VolumeConfig::new(path);
        if !name.trim().is_empty() {
            volume.name = name.trim().to_string();
        }
        volume
    } else {
        VolumeConfig::new(spec)
    }
}

async fn cmd_init(path: Option<PathBuf>, args: InitArgs) -> Result<()> {
    let config_path = resolve_config_path(path);
    if config_path.exists() && !args.force {
        anyhow::bail!(
            "client config already exists at {} (use --force to replace it)",
            config_path.display()
        );
    }
    let volumes: Vec<VolumeConfig> = args.volumes.iter().map(|s| parse_volume(s)).collect();
    let config = ClientConfig {
        server_url: args.server.trim().trim_end_matches('/').to_string(),
        coordinator_url: args
            .coordinator
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .unwrap_or_default(),
        owner: args.owner.trim().to_string(),
        device_id: args
            .device_id
            .unwrap_or_else(|| config::default_device_id()),
        listen: args
            .listen
            .unwrap_or_else(|| "127.0.0.1:7360".to_string()),
        key_file: None,
        volumes,
    };
    config.save(&config_path)?;
    let key_path = config.key_path();
    let (key_id, _key) = if let Some(src) = args.import_key.as_deref() {
        let (id, key) = key::import_key(&expand_tilde(&src.to_string_lossy()), &key_path)?;
        (id, key)
    } else if let Some((id, key)) = key::load_key(&key_path)? {
        (id, key)
    } else {
        let (key, id) = key::generate_key();
        key::save_key(&key_path, &id, &key)?;
        (id, key)
    };
    println!("Client config: {}", config_path.display());
    println!("Client key:    {} (key_id {key_id})", key_path.display());
    println!("Owner:         {}", config.owner);
    println!("Server:        {}", config.server_url);
    println!("Coordinator:   {}", config.coordinator());
    println!("Volumes:       {}", config.volumes.len());
    println!();
    println!("Back up the key now so another device can unlock your data:");
    println!("  atrium client key backup   # prompts for a local vault passphrase");
    Ok(())
}

async fn cmd_key(path: Option<PathBuf>, cmd: KeyCmd) -> Result<()> {
    let (_, config, core) = {
        // Restore/import do not require an existing key.
        let config_path = resolve_config_path(path);
        if let Ok(config) = ClientConfig::load(&config_path) {
            match key::load_key(&config.key_path()) {
                Ok(Some((key_id, key))) => {
                    let core = ClientCore::new(config.clone(), key_id, key);
                    (config_path, config, core)
                }
                _ => (
                    config_path.clone(),
                    config.clone(),
                    ClientCore::new(config, String::new(), [0u8; 32]),
                ),
            }
        } else {
            return Err(anyhow::anyhow!(
                "no client config at {} (run `atrium client init` first)",
                config_path.display()
            ));
        }
    };
    match cmd {
        KeyCmd::Show => {
            println!("{}", json!({
                "key_id": core.key_id,
                "key_file": config.key_path(),
                "server": config.server_url,
                "owner": config.owner,
            }));
        }
        KeyCmd::Export { file } => {
            if core.key_id.is_empty() {
                anyhow::bail!("no client key loaded");
            }
            let file = expand_tilde(&file.to_string_lossy());
            key::save_key(&file, &core.key_id, &core.key)?;
            println!("Exported raw key to {} (mode 0600)", file.display());
        }
        KeyCmd::Import { file, force } => {
            let key_path = config.key_path();
            if key_path.exists() && !force {
                anyhow::bail!(
                    "a client key already exists at {} (use --force to replace it)",
                    key_path.display()
                );
            }
            let (id, _) = key::import_key(&expand_tilde(&file.to_string_lossy()), &key_path)?;
            println!("Imported key {id} to {}", key_path.display());
        }
        KeyCmd::Backup => {
            if core.key_id.is_empty() {
                anyhow::bail!("no client key loaded");
            }
            let passphrase = secret("ATRIUM_VAULT_PASSPHRASE", "Vault passphrase: ")?;
            let login_password = secret("ATRIUM_LOGIN_PASSWORD", "Server account password: ")?;
            let vault = key::wrap_vault(&core.key, &core.key_id, &passphrase)?;
            let session = vault::login(&config.server_url, &config.owner, &login_password).await?;
            vault::put_vault(&session, &vault).await?;
            println!(
                "Encrypted key vault uploaded to {} (server only holds ciphertext).",
                config.server_url
            );
        }
        KeyCmd::Restore { force } => {
            let key_path = config.key_path();
            if key_path.exists() && !force {
                anyhow::bail!(
                    "a client key already exists at {} (use --force to replace it)",
                    key_path.display()
                );
            }
            let passphrase = secret("ATRIUM_VAULT_PASSPHRASE", "Vault passphrase: ")?;
            let login_password = secret("ATRIUM_LOGIN_PASSWORD", "Server account password: ")?;
            let session = vault::login(&config.server_url, &config.owner, &login_password).await?;
            let Some(vault) = vault::get_vault(&session).await? else {
                anyhow::bail!("no encrypted key vault is stored on the server for this account");
            };
            let (key_id, key) = key::unwrap_vault(&vault, &passphrase)?;
            key::save_key(&key_path, &key_id, &key)?;
            println!("Restored key {key_id} to {}", key_path.display());
        }
    }
    Ok(())
}

pub async fn sync_all(state: &Arc<ClientApiState>) -> Vec<sync::VolumeSyncStatus> {
    api::sync_all(state).await
}

async fn cmd_run(path: Option<PathBuf>, listen: Option<String>) -> Result<()> {
    let (config_path, config, core) = load_core(path)?;
    for volume in &config.volumes {
        if let Err(err) = sync::ensure_volume_directory(volume) {
            eprintln!("warning: {err:#}");
        }
    }
    let listen = listen.unwrap_or_else(|| config.listen.clone());
    let addr: SocketAddr = listen
        .parse()
        .with_context(|| format!("invalid listen address '{listen}'"))?;
    let state = Arc::new(ClientApiState::new(core).with_config_path(config_path));
    let heartbeat_state = state.clone();
    let heartbeat_config = config.clone();
    let heartbeat_volumes = state.volumes.clone();
    atrium_server::component_heartbeat::spawn_component_heartbeat(
        config.server_url.clone(),
        config.device_id.clone(),
        "client",
        config.owner.clone(),
        None,
        move || {
            let volume_sync: Vec<sync::VolumeSyncStatus> = heartbeat_state
                .statuses
                .lock()
                .map(|m| m.values().cloned().collect())
                .unwrap_or_default();
            let volumes: Vec<serde_json::Value> = heartbeat_volumes
                .read()
                .map(|volumes| volumes.clone())
                .unwrap_or_default()
                .iter()
                .map(|v| json!({"name": v.name, "path": v.path}))
                .collect();
            json!({
                "role": "client",
                "server_url": heartbeat_config.server_url.trim().trim_end_matches('/'),
                "coordinator_url": heartbeat_config.coordinator(),
                "listen": heartbeat_config.listen,
                "key_id": heartbeat_state.core.key_id.clone(),
                "volumes": volumes,
                "volume_sync": volume_sync,
            })
        },
    );
    // Start syncing in the background: the local UI/API must be available
    // immediately, even while the first large backup or restore is running.
    let sync_state = state.clone();
    tokio::spawn(async move {
        loop {
            let _ = sync_all(&sync_state).await;
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        }
    });
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind client UI on {addr}"))?;
    let local = listener.local_addr().unwrap_or(addr);
    println!("Atrium client running for '{}'", config.owner);
    println!("  Local UI:  http://{local}");
    println!("  Server:    {}", config.server_url);
    println!("  Device:    {}", config.device_id);
    println!("  Key:       {} (stays on this device)", state.core.key_id);
    let app = api::router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("client API server")?;
    Ok(())
}

pub async fn run_with_args<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = Cli::parse_from(args);
    let config_arg = cli.config.clone();
    match cli.cmd {
        Cmd::Init {
            server,
            owner,
            coordinator,
            volumes,
            import_key,
            listen,
            device_id,
            force,
        } => {
            cmd_init(
                config_arg,
                InitArgs {
                    server,
                    owner,
                    coordinator,
                    volumes,
                    import_key,
                    listen,
                    device_id,
                    force,
                },
            )
            .await
        }
        Cmd::Key { cmd } => cmd_key(config_arg, cmd).await,
        Cmd::Run { listen } => cmd_run(config_arg, listen).await,
        Cmd::Sync => {
            let (_, _, core) = load_core(config_arg)?;
            let state = Arc::new(ClientApiState::new(core));
            let statuses = sync_all(&state).await;
            println!("{}", serde_json::to_string_pretty(&statuses)?);
            Ok(())
        }
        Cmd::Ls { path } => {
            let (_, _, core) = load_core(config_arg)?;
            let entries = core.tree(&path)?;
            for entry in entries {
                println!("{:<8} {:>12} {}", entry.kind, entry.size, entry.path);
            }
            Ok(())
        }
        Cmd::Cat { path, output } => {
            let (_, _, core) = load_core(config_arg)?;
            let bytes = core.read_file(&path)?;
            if let Some(output) = output {
                let output = expand_tilde(&output.to_string_lossy());
                std::fs::write(&output, &bytes)
                    .with_context(|| format!("write {}", output.display()))?;
                println!("Wrote {} bytes to {}", bytes.len(), output.display());
            } else {
                std::io::stdout().write_all(&bytes)?;
            }
            Ok(())
        }
        Cmd::Upload { path, file } => {
            let (_, _, core) = load_core(config_arg)?;
            let file = expand_tilde(&file.to_string_lossy());
            let bytes = std::fs::read(&file)
                .with_context(|| format!("read {}", file.display()))?;
            let outcome = core.upload_file(&path, &bytes)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "path": path,
                    "size": bytes.len(),
                    "snapshot": outcome.snapshot,
                    "replaced": outcome.replaced,
                }))?
            );
            Ok(())
        }
        Cmd::Snapshots => {
            let (_, _, core) = load_core(config_arg)?;
            println!("{}", serde_json::to_string_pretty(&core.snapshots()?)?);
            Ok(())
        }
        Cmd::Restore { snapshot, target } => {
            let (_, _, core) = load_core(config_arg)?;
            let target = expand_tilde(&target.to_string_lossy());
            let report = core.restore(&snapshot, &target)?;
            println!(
                "Restored {} files ({} bytes) to {}",
                report.files,
                report.bytes,
                target.display()
            );
            Ok(())
        }
        Cmd::Status => {
            let (config_path, config, core) = load_core(config_arg)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "config": config_path,
                    "server_url": config.server_url,
                    "coordinator_url": config.coordinator(),
                    "owner": config.owner,
                    "device_id": config.device_id,
                    "key_file": config.key_path(),
                    "key_id": core.key_id,
                    "volumes": config.volumes,
                    "zero_trust": true,
                }))?
            );
            Ok(())
        }
    }
}

struct InitArgs {
    server: String,
    owner: String,
    coordinator: Option<String>,
    volumes: Vec<String>,
    import_key: Option<PathBuf>,
    listen: Option<String>,
    device_id: Option<String>,
    force: bool,
}
