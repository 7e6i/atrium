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
    /// Release channel: `stable` (latest) or `dev` (dev-latest). Defaults to the
    /// channel derived from the running binary name (`atrium-dev` -> dev).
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
        let dev = channel.eq_ignore_ascii_case("dev");
        let suffix = if dev { "-dev" } else { "" };
        let home = std::env::var("HOME").unwrap_or_default();
        let user_unit_dir = std::path::PathBuf::from(&home)
            .join(".config/systemd/user");
        let mut restarted = Vec::new();
        let mut manual = Vec::new();
        for role in ["server", "storage", "client", "rqlited"] {
            let unit = format!("atrium-{role}{suffix}.service");
            let user_unit = user_unit_dir.join(&unit);
            let system_unit = std::path::Path::new("/etc/systemd/system").join(&unit);
            if user_unit.is_file() {
                let ok = std::process::Command::new("systemctl")
                    .args(["--user", "restart", &unit])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok { restarted.push(unit); } else { manual.push(unit); }
            } else if system_unit.is_file() {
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
            println!("Upgrade complete. Restart manually: systemctl {} restart {}",
                if dev { "--user" } else { "sudo" }, manual.join(" "));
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
    let channel = args
        .channel
        .clone()
        .unwrap_or_else(atrium_server::version::runtime_channel);
    let channel = if channel.eq_ignore_ascii_case("dev") {
        "dev".to_string()
    } else {
        "stable".to_string()
    };
    if args.restart_only {
        restart_service(args.no_restart, &channel);
        return Ok(());
    }
    if channel == "dev" && !atrium_server::version::is_dev_binary() && args.url.is_none() {
        bail!("the dev channel must be updated with the atrium-dev binary; refusing to overwrite the production atrium binary");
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
