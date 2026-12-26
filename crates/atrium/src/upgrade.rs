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
    /// Do not restart the atrium.service systemd unit after replacing the binary.
    #[arg(long)]
    pub no_restart: bool,
    /// Internal: only restart the installed service (used after replacing the
    /// binary so the *new* binary performs the restart, not the old one).
    #[arg(long, hide = true)]
    pub restart_only: bool,
}

fn restart_service(no_restart: bool, channel: &str) {
    if no_restart {
        return;
    }
    #[cfg(windows)]
    {
        // A fresh binary under the AtriumNode Windows service is restarted by
        // the service supervisor; standalone installs restart however started.
        println!("Upgrade complete. The node restarts automatically when running as the AtriumNode service.");
        return;
    }
    #[cfg(not(windows))]
    {
        let _ = channel;
        let mut restarted = Vec::new();
        let mut manual = Vec::new();
        for role in ["server", "storage", "client", "rqlited"] {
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
}

#[cfg(not(windows))]
unsafe fn libc_geteuid() -> u32 {
    extern "C" { fn geteuid() -> u32; }
    geteuid()
}

fn preferences_path() -> std::path::PathBuf {
    crate::components::home_dir()
        .join(".config")
        .join("atrium")
        .join("preferences.json")
}

fn stored_channel() -> String {
    let raw = std::fs::read_to_string(preferences_path()).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    atrium_server::version::normalize_channel(
        value["channel"].as_str().unwrap_or(if std::env::var("ATRIUM_CHANNEL")
            .map(|c| c.eq_ignore_ascii_case("dev"))
            .unwrap_or(false)
        {
            "dev"
        } else {
            "stable"
        }),
    )
    .to_string()
}

fn save_channel(channel: &str) -> Result<()> {
    let path = preferences_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut value: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = value.as_object_mut() {
        obj.insert("channel".into(), serde_json::json!(channel));
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&value)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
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

pub async fn run(args: UpgradeArgs) -> Result<()> {
    let channel = if args.enable_dev {
        save_channel("dev")?;
        "dev".to_string()
    } else if args.disable_dev {
        save_channel("stable")?;
        "stable".to_string()
    } else if let Some(raw) = args.channel.as_deref() {
        atrium_server::version::normalize_channel(raw).to_string()
    } else {
        stored_channel()
    };
    if args.restart_only {
        restart_service(args.no_restart, &channel);
        return Ok(());
    }
    #[cfg(unix)]
    if !atrium_server::version::current_binary_writable() {
        bail!("Atrium is installed as a system binary. Update it with: sudo atrium upgrade");
    }
    let current = atrium_server::version::VERSION;

    if args.url.is_none() {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .context("build update client")?;
        let info = atrium_server::version::check_update_channel(&client, &args.repo, current, &channel).await;
        if info["checked"].as_bool() == Some(true)
            && info["update_available"].as_bool() == Some(false)
            && !info["latest"].is_null()
        {
            println!(
                "atrium {current} is already up to date ({}).",
                info["latest"].as_str().unwrap_or("")
            );
            return Ok(());
        }
    }

    let exe: std::path::PathBuf = if let Some(url) = args.url.as_deref() {
        println!("Downloading {url}");
        let bytes = reqwest::get(url)
            .await
            .context("download binary")?
            .bytes()
            .await
            .context("read downloaded binary")?;
        if bytes.is_empty() {
            bail!("downloaded binary is empty");
        }
        let exe = atrium_server::version::current_binary_path()
            .map_err(|e| anyhow::anyhow!(e))?;
        let tmp = exe.with_extension(format!("new-{}", std::process::id()));
        std::fs::write(&tmp, &bytes).with_context(|| format!("write {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        #[cfg(not(windows))]
        std::fs::rename(&tmp, &exe).with_context(|| format!("replace {}", exe.display()))?;
        #[cfg(windows)]
        {
            let old = exe.with_extension("old.exe");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&exe, &old).context("rename running executable")?;
            std::fs::rename(&tmp, &exe).context("replace executable")?;
        }
        exe
    } else {
        let asset = atrium_server::version::release_asset_url_channel(&args.repo, &channel)
            .map_err(|e| anyhow::anyhow!(e))?;
        println!("Downloading {asset} ({channel})");
        let exe = atrium_server::version::replace_current_binary_channel(&args.repo, &channel)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        exe
    };
    let new_version = installed_version(&exe).unwrap_or_else(|| "new build".into());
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
    let restarted = std::process::Command::new(&exe)
        .args(["upgrade", "--restart-only", "--channel", &channel])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !restarted {
        restart_service(false, &channel);
    }
    Ok(())
}
