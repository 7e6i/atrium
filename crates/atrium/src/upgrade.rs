use anyhow::{bail, Context, Result};
use clap::Args;

#[derive(Args, Debug)]
pub struct UpgradeArgs {
    /// Release repository (default 7e6i/atrium).
    #[arg(long, default_value = "7e6i/atrium")]
    pub repo: String,
    /// Explicit download URL (otherwise choose the platform's release asset).
    #[arg(long)]
    pub url: Option<String>,
    /// Enable pre-release updates (follow the dev-latest release).
    #[arg(long, conflicts_with = "disable_dev")]
    pub enable_dev: bool,
    /// Disable pre-release updates (follow the latest stable release).
    #[arg(long, conflicts_with = "enable_dev")]
    pub disable_dev: bool,
    /// One-off release channel override: `stable` (latest) or `dev` (dev-latest).
    #[arg(long)]
    pub channel: Option<String>,
    /// Install a specific release version (pinned to its release tag).
    #[arg(long)]
    pub target_version: Option<String>,
    /// Do not restart the atrium.service systemd unit after replacing the binary.
    #[arg(long)]
    pub no_restart: bool,
    /// Internal: only restart the installed service (used after replacing the
    /// binary so the *new* binary performs the restart, not the old one).
    #[arg(long, hide = true)]
    pub restart_only: bool,
    /// Internal: real user owning the installation when elevated by the GUI.
    #[arg(long, hide = true)]
    pub target_user: Option<String>,
    /// Internal: real user home directory when elevated by the GUI.
    #[arg(long, hide = true)]
    pub target_home: Option<String>,
    /// Internal: leave the local client service alone; the client process exits
    /// itself after the elevated updater finishes so the supervisor restarts it.
    #[arg(long, hide = true)]
    pub skip_client_restart: bool,
}

fn restart_service(no_restart: bool, skip_client_restart: bool, channel: &str) {
    if no_restart {
        return;
    }
    #[cfg(windows)]
    {
        let _ = (skip_client_restart, channel);
        // A fresh binary under the AtriumNode Windows service is restarted by
        // the service supervisor; standalone installs restart however started.
        println!("Upgrade complete. The node restarts automatically when running as the AtriumNode service.");
        return;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = channel;
        let mut restarted = Vec::new();
        let mut manual = Vec::new();
        let roles: &[&str] = if skip_client_restart {
            &["server", "storage", "rqlited"]
        } else {
            &["server", "storage", "client", "rqlited"]
        };
        for role in roles {
            let unit = format!("atrium-{role}.service");
            let system_unit = std::path::Path::new("/etc/systemd/system").join(&unit);
            if system_unit.is_file() {
                let mut cmd = if unsafe { libc_geteuid() } == 0 {
                    std::process::Command::new("systemctl")
                } else {
                    let mut c = std::process::Command::new("sudo");
                    c.arg("-n").arg("systemctl");
                    c
                };
                let ok = cmd.arg("restart").arg(&unit).status().map(|s| s.success()).unwrap_or(false);
                if ok { restarted.push(unit); } else { manual.push(unit); }
            }
        }
        if !restarted.is_empty() {
            println!("Restarted: {}", restarted.join(", "));
        }
        if !manual.is_empty() {
            println!("Upgrade complete. Restart manually: sudo systemctl restart {}", manual.join(" "));
        }
        if restarted.is_empty() && manual.is_empty() {
            println!("Upgrade complete. No component service units were found; restart the node however you started it.");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = channel;
        let mut restarted = Vec::new();
        let mut manual = Vec::new();
        let roles: &[&str] = if skip_client_restart {
            &["server", "storage", "rqlited"]
        } else {
            &["server", "storage", "client", "rqlited"]
        };
        for role in roles {
            let label = format!("net.atrium.{role}");
            let plist = format!("/Library/LaunchDaemons/{label}.plist");
            if !std::path::Path::new(&plist).is_file() {
                continue;
            }
            let mut cmd = if unsafe { libc_geteuid() } == 0 {
                std::process::Command::new("launchctl")
            } else {
                let mut c = std::process::Command::new("sudo");
                c.arg("-n").arg("launchctl");
                c
            };
            let ok = cmd
                .args(["kickstart", "-k", &format!("system/{label}")])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok { restarted.push(label); } else { manual.push(label); }
        }
        if !restarted.is_empty() {
            println!("Restarted: {}", restarted.join(", "));
        }
        if !manual.is_empty() {
            println!("Upgrade complete. Restart manually (sudo launchctl kickstart -k system/<label>): {}", manual.join(", "));
        }
        if restarted.is_empty() && manual.is_empty() {
            println!("Upgrade complete. No component launchd daemons were found; restart the node however you started it.");
        }
    }
}

#[cfg(not(windows))]
unsafe fn libc_geteuid() -> u32 {
    extern "C" { fn geteuid() -> u32; }
    geteuid()
}

fn installed_version(exe: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new(exe).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let value = text.trim().trim_start_matches("atrium ").trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn is_release_version(value: &str) -> bool {
    let trimmed = value.trim().trim_start_matches('v');
    !trimmed.is_empty()
        && trimmed.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
        && trimmed.chars().all(|c| c.is_ascii_digit() || c == '.')
}

pub async fn run(args: UpgradeArgs) -> Result<()> {
    if let Some(home) = args.target_home.as_deref() {
        let home = home.trim();
        if !home.is_empty() {
            std::env::set_var("ATRIUM_TARGET_HOME", home);
        }
    }
    #[cfg(unix)]
    if let Some(user) = args.target_user.as_deref() {
        let user = user.trim();
        if !user.is_empty() && user != "root" {
            std::env::set_var("SUDO_USER", user);
        }
    }

    let channel = if args.enable_dev {
        atrium_server::preferences::save_channel("dev")?;
        "dev".to_string()
    } else if args.disable_dev {
        atrium_server::preferences::save_channel("stable")?;
        "stable".to_string()
    } else if let Some(raw) = args.channel.as_deref() {
        atrium_server::version::normalize_channel(raw).to_string()
    } else {
        atrium_server::preferences::preferred_channel()
    };
    if args.restart_only {
        restart_service(args.no_restart, args.skip_client_restart, &channel);
        return Ok(());
    }
    #[cfg(unix)]
    if !atrium_server::version::current_binary_writable() {
        bail!(
            "Atrium is installed as a system binary. Update it with: sudo atrium upgrade{}",
            if args.enable_dev { " --enable-dev" } else if args.disable_dev { " --disable-dev" } else { "" }
        );
    }
    let current = atrium_server::version::VERSION.to_string();
    let explicit_channel = args.enable_dev || args.disable_dev || args.channel.is_some();
    let mut target_version = args
        .target_version
        .as_deref()
        .map(|v| v.trim().trim_start_matches('v').to_string())
        .filter(|v| !v.is_empty());
    if let Some(version) = target_version.as_deref() {
        if !is_release_version(version) {
            bail!("invalid target version '{version}'");
        }
    }

    let mut core_needs_update = true;
    if args.url.is_none() {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .context("build update client")?;
        let info =
            atrium_server::version::check_update_channel(&client, &args.repo, &current, &channel)
                .await;
        let latest = info["latest"]
            .as_str()
            .map(|v| v.trim().trim_start_matches('v').to_string())
            .filter(|v| !v.is_empty());
        let checked = info["checked"].as_bool() == Some(true);
        if target_version.is_none() {
            target_version = latest.clone();
        }
        let known_target = target_version.as_deref();
        core_needs_update = match known_target {
            Some(version) => version != current,
            None => true,
        };
        if !core_needs_update
            && !explicit_channel
            && checked
            && info["update_available"].as_bool() == Some(false)
            && latest.is_some()
        {
            // Keep going to update the desktop app if it is installed; the
            // core binary itself is already current.
        } else if !explicit_channel
            && checked
            && info["update_available"].as_bool() == Some(false)
            && known_target.is_none()
        {
            println!("atrium {current} is already up to date.");
            core_needs_update = false;
        }
    }

    let gui_version = target_version
        .as_deref()
        .filter(|v| is_release_version(v));
    let gui_updated = crate::components::update_gui_component(
        &args.repo,
        &channel,
        gui_version,
    )?;
    if let Some(path) = gui_updated.as_ref() {
        println!("Updated desktop app {}", path.display());
    }

    if !core_needs_update {
        if gui_updated.is_none() {
            println!(
                "atrium {current} is already up to date{}.",
                target_version
                    .as_deref()
                    .map(|v| format!(" ({v})"))
                    .unwrap_or_default()
            );
        }
        return Ok(());
    }

    let exe: std::path::PathBuf = if let Some(url) = args.url.as_deref() {
        println!("Downloading {url}");
        atrium_server::version::replace_current_binary_url(url, target_version.as_deref())
            .await
            .map_err(|e| anyhow::anyhow!(e))?
    } else if let Some(version) = target_version.as_deref() {
        let asset = atrium_server::version::core_asset_name().map_err(|e| anyhow::anyhow!(e))?;
        println!(
            "Downloading {} ({})",
            atrium_server::version::release_asset_url_version(&args.repo, Some(version), asset),
            version
        );
        atrium_server::version::replace_current_binary_version(&args.repo, version)
            .await
            .map_err(|e| anyhow::anyhow!(e))?
    } else {
        let asset = atrium_server::version::core_asset_name().map_err(|e| anyhow::anyhow!(e))?;
        println!(
            "Downloading {} ({})",
            atrium_server::version::release_asset_url_version(&args.repo, None, asset),
            channel
        );
        atrium_server::version::replace_current_binary_channel(&args.repo, &channel)
            .await
            .map_err(|e| anyhow::anyhow!(e))?
    };
    let new_version = installed_version(&exe).unwrap_or_else(|| "new build".into());
    if let Some(expected) = target_version.as_deref() {
        if new_version != expected {
            bail!(
                "installed binary reports version {new_version}, expected {expected}"
            );
        }
    }
    if new_version == current {
        println!("atrium {current} is already up to date.");
        return Ok(());
    }
    println!(
        "Upgraded {} ({} -> {})",
        exe.display(),
        current,
        new_version
    );

    if args.no_restart {
        return Ok(());
    }
    // Hand the restart to the binary we just installed. Otherwise the upgrade
    // is performed by the old code, which may be exactly what needs fixing.
    let mut command = std::process::Command::new(&exe);
    command.args(["upgrade", "--restart-only", "--channel", &channel]);
    if args.skip_client_restart {
        command.arg("--skip-client-restart");
    }
    let restarted = command.status().map(|s| s.success()).unwrap_or(false);
    if !restarted {
        restart_service(false, args.skip_client_restart, &channel);
    }
    Ok(())
}
