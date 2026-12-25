//! Periodic component heartbeat client.
//!
//! Every running Atrium service (client, storage and server) reports its
//! host/owner/channel/version and role-specific status to the control plane,
//! and receives queued admin commands (restart or update) in the reply.
//! Restarting means exiting so the service manager (systemd/launchd/Windows
//! supervisor) brings the component back; updating runs `atrium upgrade
//! --no-restart` and then exits so the new binary is loaded.

use crate::version;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

pub fn component_name(base: &str) -> String {
    if version::runtime_channel().eq_ignore_ascii_case(version::DEV_CHANNEL) {
        format!("{base}-dev")
    } else {
        base.to_string()
    }
}

fn local_hostname() -> String {
    if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
        let name = name.trim();
        if !name.is_empty() {
            return name.split('.').next().unwrap_or(name).to_string();
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "atrium".to_string())
}

fn schedule_restart(component: &str) {
    let component = component.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        eprintln!("component {component}: restart requested by administrator; exiting for service manager restart");
        std::process::exit(0);
    });
}

fn schedule_update(component: &str) {
    let component = component.to_string();
    tokio::spawn(async move {
        let Ok(exe) = std::env::current_exe() else {
            eprintln!("component {component}: update failed: cannot resolve current executable");
            return;
        };
        let status = Command::new(&exe)
            .args(["upgrade", "--no-restart"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .status()
            .await;
        match status {
            Ok(status) if status.success() => {
                eprintln!("component {component}: update installed; exiting for service manager restart");
                tokio::time::sleep(Duration::from_millis(300)).await;
                std::process::exit(0);
            }
            Ok(status) => eprintln!("component {component}: upgrade exited with {status}"),
            Err(err) => eprintln!("component {component}: upgrade failed: {err}"),
        }
    });
}

/// Spawn the background heartbeat loop for one component.
///
/// `status` is called on every tick so the component can report live values
/// (sync state, volumes, etc.) rather than only startup snapshot data.
pub fn spawn_component_heartbeat<F>(
    control_url: String,
    node_id: String,
    base_component: &'static str,
    owner: String,
    node_token: Option<String>,
    status: F,
) where
    F: Fn() -> Value + Send + 'static,
{
    let base = control_url.trim().trim_end_matches('/').to_string();
    let node_id = node_id.trim().to_string();
    if base.is_empty() || node_id.is_empty() {
        return;
    }
    let component = component_name(base_component);
    let channel = version::runtime_channel();
    let version = version::VERSION.to_string();
    let hostname = local_hostname();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    tokio::spawn(async move {
        let url = format!("{base}/api/components/heartbeat");
        let mut warned = false;
        let mut first = true;
        loop {
            if first {
                first = false;
                // Give an in-process/locally-started control plane a moment to
                // start accepting requests before the first report.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let body = json!({
                "node_id": node_id,
                "component": component,
                "hostname": hostname,
                "owner": owner,
                "channel": channel,
                "version": version,
                "status": status(),
            });
            let mut req = client.post(&url).json(&body);
            if let Some(token) = node_token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                req = req.header("x-node-token", token);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    warned = false;
                    let value = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                    match value["command"]["action"].as_str().unwrap_or("") {
                        "restart" => schedule_restart(&component),
                        "update" => schedule_update(&component),
                        _ => {}
                    }
                }
                Ok(resp) => {
                    if !warned {
                        eprintln!(
                            "warning: component heartbeat {component} returned {}",
                            resp.status()
                        );
                        warned = true;
                    }
                }
                Err(err) => {
                    if !warned {
                        eprintln!("warning: component heartbeat {component} failed: {err}");
                        warned = true;
                    }
                }
            }
            tokio::time::sleep(HEARTBEAT_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_names_are_channel_scoped() {
        let name = component_name("client");
        if version::runtime_channel() == version::DEV_CHANNEL {
            assert_eq!(name, "client-dev");
        } else {
            assert_eq!(name, "client");
        }
    }
}
