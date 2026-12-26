//! Debug helper: print the snapshot tree of an owner's fleet repository.
//!
//! `cargo run -p atrium-backend --example dump -- <owner> [coordinator-url]`
//! Reads the node key from `~/.config/atrium/node-key.json`.

use atrium_backend::{FleetConfig, Repo};
use atrium_crypto as crypto;

fn main() -> anyhow::Result<()> {
    let owner = std::env::args().nth(1).unwrap_or_else(|| "test-user".to_string());
    let coordinator = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "http://127.0.0.1:7362".to_string());
    let home = std::env::var("HOME")?;
    let raw = std::fs::read_to_string(format!("{home}/.config/atrium/node-key.json"))?;
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    let key = crypto::to_key(&crypto::unb64(value["key"].as_str().unwrap_or(""))?)?;
    let password = crypto::repo_password(&key, &owner);
    let config = FleetConfig::new(atrium_core::repo_id(&owner), coordinator, &owner);
    let repo = Repo::open_fleet(config, &password)?;
    let snaps = repo.snapshots()?;
    println!("{} snapshot(s)", snaps.len());
    println!("logical_ls(/):");
    for entry in repo.logical_ls("")? {
        println!("    {:?} {:?} size={:?}", entry.path, entry.kind, entry.size);
    }
    for snap in snaps.iter().take(3) {
        println!(
            "{} files={} bytes={} paths={:?} label={} id={}",
            snap.time, snap.files, snap.bytes, snap.paths, snap.label, snap.id
        );
        for entry in repo.ls(&snap.id)? {
            println!("    {:?} {:?} size={:?}", entry.path, entry.kind, entry.size);
        }
    }
    Ok(())
}
