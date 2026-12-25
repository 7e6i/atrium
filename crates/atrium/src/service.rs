//! Windows service supervisor for Atrium components.
//!
//! `install.ps1` registers `atrium.exe service` as the `AtriumNode` Windows
//! service. The supervisor reads `service.json` next to its `bin` directory
//! for the available child processes (client, storage, server, rqlited) and
//! `components.json` for which components are enabled. Enabled children run
//! as SYSTEM at boot; toggling components in `components.json` starts/stops
//! them without reinstalling the service.

#[cfg(not(windows))]
pub fn run(_user_mode: bool) -> anyhow::Result<()> {
    anyhow::bail!("`atrium service` is only supported on Windows")
}

#[cfg(windows)]
mod imp {
    use anyhow::Context;
    use serde::Deserialize;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};

    const SERVICE_NAME: &str = "AtriumNode";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[derive(Deserialize, Clone)]
    struct ChildSpec {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        component: Option<String>,
        exe: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    }

    #[derive(Deserialize)]
    struct ServiceConfig {
        #[serde(default)]
        log_dir: Option<String>,
        /// Component-tagged children (new format).
        #[serde(default)]
        children: Vec<ChildSpec>,
        /// Legacy single-node format.
        #[serde(default)]
        rqlited: Option<ChildSpec>,
        #[serde(default)]
        atrium: Option<ChildSpec>,
    }

    #[derive(Deserialize, Default)]
    struct Components {
        #[serde(default)]
        client: bool,
        #[serde(default)]
        storage: bool,
        #[serde(default)]
        server: bool,
        #[serde(default, rename = "client-dev")]
        client_dev: bool,
        #[serde(default, rename = "storage-dev")]
        storage_dev: bool,
        #[serde(default, rename = "server-dev")]
        server_dev: bool,
    }

    impl Components {
        fn all() -> Self {
            Self {
                client: true,
                storage: true,
                server: true,
                client_dev: true,
                storage_dev: true,
                server_dev: true,
            }
        }
        fn allows(&self, name: &str) -> bool {
            match name {
                "client" => self.client,
                "storage" => self.storage,
                "server" => self.server,
                "rqlited" => self.server,
                "client-dev" => self.client_dev,
                "storage-dev" => self.storage_dev,
                "server-dev" => self.server_dev,
                "rqlited-dev" => self.server_dev,
                _ => true,
            }
        }
    }

    struct Managed {
        name: String,
        component: Option<String>,
        spec: ChildSpec,
        child: Option<Child>,
        last_start: Option<Instant>,
        disabled: bool,
    }

    define_windows_service!(ffi_service_main, service_main);

    pub fn run(user_mode: bool) -> anyhow::Result<()> {
        if user_mode {
            run_user()
        } else {
            service_dispatcher::start(SERVICE_NAME, ffi_service_main)
                .map_err(|err| anyhow::anyhow!("start Windows service dispatcher: {err}"))
        }
    }

    fn install_dir() -> PathBuf {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("atrium.exe"));
        // <install>\bin\atrium.exe -> <install>
        exe.parent()
            .and_then(|bin| bin.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn log_line(log_dir: &Path, message: &str) {
        let _ = fs::create_dir_all(log_dir);
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("service.log"))
        {
            let _ = writeln!(file, "{message}");
        }
    }

    fn service_main(_arguments: Vec<OsString>) {
        if let Err(err) = run_service() {
            log_line(&install_dir().join("logs"), &format!("service error: {err:#}"));
        }
    }

    fn status(state: ServiceState, controls: ServiceControlAccept) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: controls,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        }
    }

    fn read_components(base: &Path, log_dir: &Path) -> Components {
        let path = base.join("components.json");
        match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<Components>(&raw).unwrap_or_else(|err| {
                log_line(log_dir, &format!("components.json parse error: {err}; enabling all"));
                Components::all()
            }),
            // Legacy installs without components.json run everything defined.
            Err(_) => Components::all(),
        }
    }

    fn load_service_context() -> anyhow::Result<(PathBuf, PathBuf, ServiceConfig)> {
        let base = install_dir();
        let config_path = base.join("service.json");
        let raw = fs::read_to_string(&config_path)
            .with_context(|| format!("read {}", config_path.display()))?;
        let config: ServiceConfig = serde_json::from_str(&raw).context("parse service.json")?;
        let log_dir = config
            .log_dir
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| base.join("logs"));
        fs::create_dir_all(&log_dir)
            .with_context(|| format!("create {}", log_dir.display()))?;
        Ok((base, log_dir, config))
    }

    fn build_managed(config: ServiceConfig) -> Vec<Managed> {
        let mut managed = Vec::new();
        if !config.children.is_empty() {
            for spec in config.children {
                let name = spec.name.clone().unwrap_or_else(|| "child".to_string());
                let component = spec.component.clone();
                managed.push(Managed {
                    name,
                    component,
                    spec,
                    child: None,
                    last_start: None,
                    disabled: false,
                });
            }
        } else {
            // Legacy service.json: rqlited + full node, governed by server flag.
            if let Some(spec) = config.rqlited {
                managed.push(Managed {
                    name: "rqlited".into(),
                    component: Some("rqlited".into()),
                    spec,
                    child: None,
                    last_start: None,
                    disabled: false,
                });
            }
            if let Some(spec) = config.atrium {
                managed.push(Managed {
                    name: "atrium".into(),
                    component: Some("server".into()),
                    spec,
                    child: None,
                    last_start: None,
                    disabled: false,
                });
            }
        }
        managed
    }

    fn supervise_loop(base: &Path, log_dir: &Path, managed: &mut Vec<Managed>, stop: &AtomicBool) {
        while !stop.load(Ordering::SeqCst) {
            let components = read_components(base, log_dir);
            for entry in managed.iter_mut() {
                let allowed = entry
                    .component
                    .as_deref()
                    .map(|c| components.allows(c))
                    .unwrap_or(true);
                if !allowed {
                    if let Some(mut child) = entry.child.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                        log_line(log_dir, &format!("{} stopped (component disabled)", entry.name));
                    }
                    entry.disabled = true;
                    continue;
                }
                if entry.disabled {
                    entry.disabled = false;
                    log_line(log_dir, &format!("{} enabled", entry.name));
                }
                let exited = match entry.child.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(Some(st)) => {
                            log_line(log_dir, &format!("{} exited ({st}); restarting", entry.name));
                            true
                        }
                        Ok(None) => false,
                        Err(err) => {
                            log_line(log_dir, &format!("{} wait error: {err}", entry.name));
                            true
                        }
                    },
                    None => true,
                };
                if !exited {
                    continue;
                }
                if let Some(mut child) = entry.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                if let Some(last) = entry.last_start {
                    if last.elapsed() < Duration::from_millis(1500) {
                        continue;
                    }
                }
                entry.last_start = Some(Instant::now());
                match spawn_child(entry, log_dir) {
                    Ok(child) => {
                        entry.child = Some(child);
                        log_line(log_dir, &format!("{} started", entry.name));
                    }
                    Err(err) => {
                        log_line(log_dir, &format!("{} start failed: {err:#}", entry.name));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        for entry in managed.iter_mut() {
            if let Some(mut child) = entry.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn run_service() -> anyhow::Result<()> {
        let (base, log_dir, config) = load_service_context()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_handler = stop.clone();
        let status_handle = service_control_handler::register(SERVICE_NAME, move |event| {
            match event {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    stop_handler.store(true, Ordering::SeqCst);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        })
        .map_err(|err| anyhow::anyhow!("register service handler: {err}"))?;

        status_handle
            .set_service_status(status(
                ServiceState::Running,
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            ))
            .map_err(|err| anyhow::anyhow!("report running status: {err}"))?;

        let mut managed = build_managed(config);
        supervise_loop(&base, &log_dir, &mut managed, &stop);
        let _ = status_handle.set_service_status(status(
            ServiceState::Stopped,
            ServiceControlAccept::empty(),
        ));
        log_line(&log_dir, "service stopped");
        Ok(())
    }

    fn run_user() -> anyhow::Result<()> {
        let (base, log_dir, config) = load_service_context()?;
        let stop = Arc::new(AtomicBool::new(false));
        log_line(&log_dir, "user supervisor started");
        let mut managed = build_managed(config);
        supervise_loop(&base, &log_dir, &mut managed, &stop);
        Ok(())
    }

    fn spawn_child(entry: &Managed, log_dir: &Path) -> anyhow::Result<Child> {
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join(format!("{}.log", entry.name)))
            .with_context(|| format!("open {}.log", entry.name))?;
        let stderr: File = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join(format!("{}.err.log", entry.name)))
            .with_context(|| format!("open {}.err.log", entry.name))?;
        let child = Command::new(&entry.spec.exe)
            .args(&entry.spec.args)
            .envs(&entry.spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .with_context(|| format!("spawn {}", entry.spec.exe))?;
        Ok(child)
    }
}

#[cfg(windows)]
pub use imp::run;
