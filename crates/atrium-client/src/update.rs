//! Local installation updates (`atrium upgrade`) from the client GUI.
//!
//! The client runs as the installing user, while the installed binary and
//! system services are root-owned. The GUI therefore invokes the same
//! `atrium upgrade` command through the platform's native elevation dialog.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use tokio::process::Command;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateStatus {
    /// idle | authorizing | installing | restarting | failed
    pub phase: String,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub started_at_ms: u64,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self {
            phase: "idle".into(),
            channel: None,
            version: None,
            message: None,
            error: None,
            started_at_ms: 0,
        }
    }
}

impl UpdateStatus {
    pub fn busy(&self) -> bool {
        matches!(
            self.phase.as_str(),
            "authorizing" | "installing" | "restarting"
        )
    }
}

pub fn supported() -> bool {
    if cfg!(any(target_os = "android", target_os = "ios")) {
        return false;
    }
    atrium_server::version::core_asset_name().is_ok()
}

fn upgrade_args(channel: &str, version: &str) -> Vec<String> {
    let mut args = vec![
        "upgrade".to_string(),
        "--channel".to_string(),
        channel.to_string(),
        "--target-version".to_string(),
        version.to_string(),
        "--skip-client-restart".to_string(),
    ];
    if let Some(user) = atrium_server::preferences::current_username() {
        args.push("--target-user".to_string());
        args.push(user);
    }
    args.push("--target-home".to_string());
    args.push(atrium_server::preferences::home_dir().to_string_lossy().to_string());
    args
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=+".contains(c))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn powershell_quote(value: &str) -> String {
    value.replace('\'', "''")
}

fn desktop_envs() -> Vec<(String, String)> {
    let keys = [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
    ];
    let mut values: Vec<(String, String)> = Vec::new();
    for key in keys {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                values.push((key.to_string(), value));
            }
        }
    }
    let missing = keys.iter().any(|key| !values.iter().any(|(k, _)| k == key));
    if missing {
        if let Ok(output) = std::process::Command::new("systemctl")
            .args(["--user", "show-environment"])
            .output()
        {
            if output.status.success() {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    if let Some((key, value)) = line.split_once('=') {
                        if keys.contains(&key) && !values.iter().any(|(k, _)| k == key) {
                            values.push((key.to_string(), value.to_string()));
                        }
                    }
                }
            }
        }
    }
    if !values.iter().any(|(k, _)| k == "XDG_RUNTIME_DIR") {
        if let Ok(output) = std::process::Command::new("id").arg("-u").output() {
            if output.status.success() {
                let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !uid.is_empty() {
                    values.push(("XDG_RUNTIME_DIR".into(), format!("/run/user/{uid}")));
                }
            }
        }
    }
    values
}

fn build_command(channel: &str, version: &str) -> Result<Command> {
    let exe = atrium_server::version::current_binary_path().map_err(|e| anyhow::anyhow!(e))?;
    let args = upgrade_args(channel, version);

    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("pkexec");
        cmd.arg(&exe);
        cmd.args(&args);
        for (key, value) in desktop_envs() {
            cmd.env(key, value);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        return Ok(cmd);
    }
    #[cfg(target_os = "macos")]
    {
        let mut parts = vec![shell_quote(&exe.to_string_lossy())];
        for arg in &args {
            parts.push(shell_quote(arg));
        }
        let shell = parts.join(" ");
        let script = format!(
            "do shell script \"{}\" with administrator privileges",
            shell.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let mut cmd = Command::new("osascript");
        cmd.arg("-e").arg(script);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        return Ok(cmd);
    }
    #[cfg(target_os = "windows")]
    {
        if atrium_server::version::current_binary_writable() {
            let mut cmd = Command::new(&exe);
            cmd.args(&args);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            return Ok(cmd);
        }
        let arg_list = args
            .iter()
            .map(|arg| format!("'{}'", powershell_quote(arg)))
            .collect::<Vec<_>>()
            .join(",");
        let script = format!(
            "$p = Start-Process -FilePath '{}' -ArgumentList @({}) -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
            powershell_quote(&exe.to_string_lossy()),
            arg_list
        );
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        return Ok(cmd);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (exe, args);
        bail!("GUI updates are not supported on this platform")
    }
}

fn cancelled(output: &str) -> bool {
    let lower = output.to_lowercase();
    lower.contains("dismissed")
        || lower.contains("cancel")
        || lower.contains("not authorized")
        || lower.contains("authentication failed")
        || lower.contains("user canceled")
}

/// Run the elevated `atrium upgrade` and wait for it to finish.
pub async fn run_elevated_upgrade(channel: &str, version: &str) -> Result<()> {
    if channel != "stable" && channel != "dev" {
        bail!("channel must be 'stable' or 'dev'");
    }
    if version.is_empty()
        || !version.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
        || !version.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        bail!("invalid target version '{version}'");
    }
    if !supported() {
        bail!(
            "no prebuilt Atrium release is available for this platform ({} / {})",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
    }
    let mut cmd = build_command(channel, version)?;
    let output = cmd
        .output()
        .await
        .context("launch elevated updater")?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    if cancelled(&detail) || matches!(output.status.code(), Some(126) | Some(127)) {
        bail!(
            "System authentication was cancelled or failed. You can also run `sudo atrium upgrade --channel {channel}` in a terminal."
        );
    }
    if detail.is_empty() {
        bail!(
            "Updater exited with {}. You can also run `sudo atrium upgrade --channel {channel}` in a terminal.",
            output.status
        );
    }
    bail!("{detail}");
}
