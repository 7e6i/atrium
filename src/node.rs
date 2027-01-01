use crate::images::{image_by_id, images_json};
use crate::rates::{format_rate_mbps, parse_rate_mbps};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path as FsPath, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Clone, Serialize, Deserialize)]
struct NodeConfig {
    name: String,
    listen: String,
    token: String,
    #[serde(default)]
    zone: String,
}

struct NodeState {
    config: Mutex<NodeConfig>,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn load_or_create_config(path: &FsPath) -> Result<NodeConfig, String> {
    if !path.exists() {
        let hostname = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
            .unwrap_or_else(|| "node".to_string());
        let cfg = NodeConfig {
            name: hostname,
            listen: "127.0.0.1:7360".to_string(),
            token: random_hex(32),
            zone: String::new(),
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(path, serde_json::to_string_pretty(&cfg).unwrap() + "\n")
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        return Ok(cfg);
    }
    let data = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&data).map_err(|e| format!("invalid node config {}: {e}", path.display()))
}

fn ok_json(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

fn err_json(message: impl Into<String>, status: StatusCode) -> Response {
    (status, Json(json!({"ok": false, "error": message.into()}))).into_response()
}

fn authorized(headers: &HeaderMap, state: &NodeState) -> bool {
    let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(supplied) = value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("bearer ")) else {
        return false;
    };
    let token = state.config.lock().unwrap().token.clone();
    supplied.trim() == token
}

fn run_incus(args: &[String], timeout_secs: u64) -> Result<(String, String), String> {
    let mut child = Command::new("incus")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "The `incus` command was not found in PATH.".to_string()
            } else {
                e.to_string()
            }
        })?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(timeout_secs) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("Command timed out after {timeout_secs}s: incus"));
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok((stdout, stderr))
    } else {
        Err((if stderr.trim().is_empty() { stdout } else { stderr }).trim().to_string())
    }
}

fn incus_json(args: &[&str], timeout_secs: u64) -> Result<Value, String> {
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let (out, _) = run_incus(&owned, timeout_secs)?;
    if out.trim().is_empty() {
        return Ok(json!([]));
    }
    serde_json::from_str(&out).map_err(|e| format!("Unexpected non-JSON output from Incus: {e}"))
}

fn incus_text(args: &[&str], timeout_secs: u64) -> Result<String, String> {
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let (out, _) = run_incus(&owned, timeout_secs)?;
    Ok(out.trim().to_string())
}

fn meminfo() -> Value {
    let mut map = HashMap::new();
    if let Ok(text) = fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some((key, rest)) = line.split_once(':') {
                if let Some(first) = rest.split_whitespace().next() {
                    if let Ok(kb) = first.parse::<u64>() {
                        map.insert(key.to_string(), kb * 1024);
                    }
                }
            }
        }
    }
    let total = *map.get("MemTotal").unwrap_or(&0);
    let avail = *map.get("MemAvailable").or_else(|| map.get("MemFree")).unwrap_or(&0);
    json!({"total": total, "available": avail, "used": total.saturating_sub(avail)})
}

fn host_info() -> Value {
    let mem = meminfo();
    let load = {
        let mut parts = [0.0f64; 3];
        if let Ok(text) = fs::read_to_string("/proc/loadavg") {
            for (i, p) in text.split_whitespace().take(3).enumerate() {
                parts[i] = p.parse().unwrap_or(0.0);
            }
        }
        parts
    };
    let uptime = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
        .unwrap_or(0.0) as u64;
    let (mut total, mut used, mut free) = (0u64, 0u64, 0u64);
    if let Ok(out) = Command::new("df").args(["-B1", "--output=size,used,avail", "/"]).output() {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = text.lines().nth(1) {
            let cols: Vec<u64> = line.split_whitespace().filter_map(|v| v.parse().ok()).collect();
            if cols.len() == 3 {
                total = cols[0];
                used = cols[1];
                free = cols[2];
            }
        }
    }
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string();
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim().to_string();
    json!({
        "hostname": hostname,
        "kernel": kernel,
        "architecture": std::env::consts::ARCH,
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        "load": load,
        "memory": mem,
        "disk": {"total": total, "used": used, "free": free},
        "uptime_seconds": uptime
    })
}

fn incus_info() -> Value {
    let mut version = Value::Null;
    let mut server_version = Value::Null;
    if let Ok(text) = incus_text(&["version"], 10) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once(':') {
                match k.trim().to_lowercase().as_str() {
                    "client version" => version = json!(v.trim()),
                    "server version" => server_version = json!(v.trim()),
                    _ => {}
                }
            }
        }
    }
    let mut pools = vec![];
    if let Ok(Value::Array(arr)) = incus_json(&["storage", "list", "--format", "json"], 15) {
        for p in arr {
            pools.push(json!({"name": p["name"], "driver": p["driver"], "used_by": p["used_by"].as_array().map(|a| a.len()).unwrap_or(0)}));
        }
    }
    let mut networks = vec![];
    if let Ok(Value::Array(arr)) = incus_json(&["network", "list", "--format", "json"], 15) {
        for n in arr {
            if n["managed"] != false {
                networks.push(json!({"name": n["name"], "type": n["type"], "managed": n["managed"]}));
            }
        }
    }
    json!({"version": version, "server_version": server_version, "storage_pools": pools, "networks": networks})
}

fn list_instances() -> Result<Vec<Value>, String> {
    let raw = incus_json(&["list", "--format", "json"], 30)?;
    let Some(items) = raw.as_array() else { return Ok(vec![]); };
    let mut result = Vec::new();
    for item in items {
        let cfg = &item["config"];
        let state = &item["state"];
        let mut ips4: Vec<String> = vec![];
        let mut ips6: Vec<String> = vec![];
        if let Some(net) = state["network"].as_object() {
            for iface in net.values() {
                if let Some(addrs) = iface["addresses"].as_array() {
                    for addr in addrs {
                        if addr["scope"] != "global" { continue; }
                        let Some(value) = addr["address"].as_str() else { continue; };
                        let value = value.to_string();
                        if addr["family"] == "inet" {
                            if !ips4.contains(&value) { ips4.push(value); }
                        } else if addr["family"] == "inet6" {
                            if !ips6.contains(&value) { ips6.push(value); }
                        }
                    }
                }
            }
        }
        let mut ips = ips4;
        ips.extend(ips6);
        let mut nic_name = String::new();
        let mut nic_dev = Value::Null;
        if let Some(expanded) = item["expanded_devices"].as_object() {
            for (key, dev) in expanded {
                if dev["type"] == "nic" {
                    nic_name = key.clone();
                    nic_dev = dev.clone();
                    break;
                }
            }
        }
        let kind = if item["type"] == "virtual-machine" { "vm" } else { "container" };
        let root = &item["expanded_devices"]["root"];
        let overrides: Vec<String> = item["devices"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
        result.push(json!({
            "name": item["name"],
            "status": item["status"],
            "type": item["type"],
            "kind": kind,
            "architecture": item["architecture"],
            "created_at": item["created_at"],
            "last_used_at": item["last_used_at"],
            "description": if item["description"].as_str().unwrap_or("").is_empty() { cfg["image.description"].clone() } else { item["description"].clone() },
            "os": cfg["image.os"],
            "release": cfg["image.release"],
            "image": if cfg["image.description"].is_string() { cfg["image.description"].clone() } else { cfg["image.os"].clone() },
            "cpu": cfg["limits.cpu"],
            "memory": cfg["limits.memory"],
            "disk": root["size"],
            "nic": nic_name,
            "device_overrides": overrides,
            "ingress_mbps": parse_rate_mbps(nic_dev["limits.ingress"].as_str()),
            "egress_mbps": parse_rate_mbps(nic_dev["limits.egress"].as_str()),
            "ips": ips,
            "pid": state["pid"],
            "processes": state["processes"],
            "snapshot_count": item["snapshots"].as_array().map(|a| a.len()).unwrap_or(0)
        }));
    }
    result.sort_by(|a, b| a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")));
    Ok(result)
}

fn get_instance(name: &str) -> Result<Option<Value>, String> {
    Ok(list_instances()?.into_iter().find(|i| i["name"] == name))
}

fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    (3..=63).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[b.len() - 1].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn valid_snap(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && b.len() <= 61 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
}

fn set_bandwidth_limits(name: &str, ingress: f64, egress: f64) -> Result<String, String> {
    let inst = get_instance(name)?.ok_or_else(|| format!("No instance named '{name}'."))?;
    let nic = inst["nic"].as_str().filter(|s| !s.is_empty()).unwrap_or("eth0").to_string();
    let overrides: Vec<String> = inst["device_overrides"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let mut overridden = overrides.contains(&nic);
    let has_limits = ingress > 0.0 || egress > 0.0;
    if has_limits {
        let mut args: Vec<String> = vec!["config".into(), "device".into(), if overridden { "set".into() } else { "override".into() }, name.into(), nic.clone()];
        if ingress > 0.0 { args.push(format!("limits.ingress={}", format_rate_mbps(ingress))); }
        if egress > 0.0 { args.push(format!("limits.egress={}", format_rate_mbps(egress))); }
        run_incus(&args, 60)?;
        overridden = true;
    }
    if overridden {
        let mut args: Vec<String> = vec!["config".into(), "device".into(), "unset".into(), name.into(), nic.clone()];
        if ingress <= 0.0 { args.push("limits.ingress".into()); }
        if egress <= 0.0 { args.push("limits.egress".into()); }
        if args.len() > 5 { run_incus(&args, 60)?; }
    }
    Ok(format!("Bandwidth limits for '{name}': download {}, upload {}",
        if ingress <= 0.0 { "unlimited".to_string() } else { format!("{ingress} Mbps") },
        if egress <= 0.0 { "unlimited".to_string() } else { format!("{egress} Mbps") }))
}

fn create_instance(payload: &Value) -> Result<Value, String> {
    let name = payload["name"].as_str().unwrap_or("").trim();
    if !valid_name(name) { return Err("Name must be 3–63 characters, lowercase letters/numbers/hyphens, start with a letter and end with a letter or number.".into()); }
    let kind = payload["kind"].as_str().unwrap_or("container");
    if kind != "container" && kind != "vm" { return Err("Kind must be container or vm.".into()); }
    let image_id = payload["image"].as_str().unwrap_or("");
    let image = image_by_id(image_id).ok_or_else(|| "Unsupported image.".to_string())?;
    if !image["kinds"].as_array().map(|a| a.iter().any(|k| k == kind)).unwrap_or(false) {
        return Err(format!("{} does not support {kind}.", image["name"].as_str().unwrap_or("Image")));
    }
    let cpus = payload["cpus"].as_i64().unwrap_or(1);
    let memory = payload["memory_mb"].as_i64().unwrap_or(512);
    let disk = payload["disk_gb"].as_i64().unwrap_or(if kind == "vm" { 8 } else { 2 });
    if !(1..=64).contains(&cpus) { return Err("CPUs must be between 1 and 64.".into()); }
    if !(128..=65536).contains(&memory) { return Err("Memory must be between 128 MiB and 64 GiB.".into()); }
    let min_disk = if kind == "vm" { 8 } else { 2 };
    if disk < min_disk || disk > 1000 { return Err(format!("Disk must be between {min_disk} and 1000 GiB.")); }
    let ingress = payload["ingress_mbps"].as_f64().unwrap_or(0.0).max(0.0);
    let egress = payload["egress_mbps"].as_f64().unwrap_or(0.0).max(0.0);
    if get_instance(name)?.is_some() { return Err(format!("An instance named '{name}' already exists.")); }
    let start = payload["start"].as_bool().unwrap_or(true);
    let mut args: Vec<String> = vec![if start { "launch".into() } else { "init".into() }, format!("images:{image_id}"), name.to_string()];
    if kind == "vm" { args.push("--vm".into()); }
    args.extend(["-c".into(), format!("limits.cpu={cpus}"), "-c".into(), format!("limits.memory={memory}MiB"), "-d".into(), format!("root,size={disk}GiB")]);
    if let Err(err) = run_incus(&args, 1800) {
        if get_instance(name).ok().flatten().is_some() {
            let _ = run_incus(&["delete".into(), "--force".into(), name.to_string()], 120);
        }
        return Err(err);
    }
    if ingress > 0.0 || egress > 0.0 {
        set_bandwidth_limits(name, ingress, egress)?;
    }
    Ok(get_instance(name)?.unwrap_or_else(|| json!({"name": name, "status": "unknown"})))
}

fn instance_action(name: &str, action: &str) -> Result<String, String> {
    if !valid_name(name) { return Err("Invalid instance name.".into()); }
    if get_instance(name)?.is_none() { return Err(format!("No instance named '{name}'.")); }
    let args: Vec<String> = match action {
        "start" | "stop" | "restart" | "freeze" | "unfreeze" => vec![action.into(), name.into()],
        "delete" => vec!["delete".into(), "--force".into(), name.into()],
        _ => return Err("Unknown action.".into()),
    };
    let (out, _) = run_incus(&args, 180)?;
    Ok(if out.trim().is_empty() { "Done".into() } else { out.trim().to_string() })
}

fn list_snapshots(name: &str) -> Result<Vec<Value>, String> {
    if get_instance(name)?.is_none() { return Err(format!("No instance named '{name}'.")); }
    let raw = incus_json(&["snapshot", "list", name, "--format", "json"], 30)?;
    let mut out = vec![];
    if let Some(arr) = raw.as_array() {
        for item in arr {
            out.push(json!({"name": item["name"], "created_at": item["created_at"], "stateful": item["stateful"].as_bool().unwrap_or(false)}));
        }
    }
    Ok(out)
}

fn snapshot_action(name: &str, action: &str, snap: Option<&str>) -> Result<String, String> {
    if get_instance(name)?.is_none() { return Err(format!("No instance named '{name}'.")); }
    let (args, title): (Vec<String>, String) = match action {
        "create" => {
            let snap_name = snap.map(String::from).unwrap_or_else(|| chrono::Local::now().format("snap-%Y%m%d-%H%M%S").to_string());
            if !valid_snap(&snap_name) { return Err("Snapshot names may use letters, numbers and hyphens only.".into()); }
            (vec!["snapshot".into(), "create".into(), name.into(), snap_name.clone()], format!("Snapshot {name} → {snap_name}"))
        }
        "restore" => {
            let s = snap.ok_or("Invalid snapshot name.")?;
            if !valid_snap(s) { return Err("Invalid snapshot name.".into()); }
            (vec!["snapshot".into(), "restore".into(), name.into(), s.into()], format!("Restore {name} → {s}"))
        }
        "delete" => {
            let s = snap.ok_or("Invalid snapshot name.")?;
            if !valid_snap(s) { return Err("Invalid snapshot name.".into()); }
            (vec!["snapshot".into(), "delete".into(), name.into(), s.into()], format!("Delete snapshot {name}/{s}"))
        }
        _ => return Err("Unknown snapshot action.".into()),
    };
    run_incus(&args, 300)?;
    Ok(title)
}

// ---------------------------------------------------------------------------
// Console WebSocket (PTY)
// ---------------------------------------------------------------------------
async fn console_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<NodeState>>,
    Path(name): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state) {
        return err_json("Unauthorized.", StatusCode::UNAUTHORIZED);
    }
    if !valid_name(&name) {
        return err_json("Invalid instance name.", StatusCode::BAD_REQUEST);
    }
    let inst = match get_instance(&name) {
        Ok(Some(i)) => i,
        Ok(None) => return err_json(format!("No instance named '{name}'."), StatusCode::NOT_FOUND),
        Err(e) => return err_json(e, StatusCode::BAD_GATEWAY),
    };
    if inst["status"].as_str().unwrap_or("").to_lowercase() != "running" {
        return err_json("Start the instance before opening a console.", StatusCode::CONFLICT);
    }
    let cols: u16 = q.get("cols").and_then(|v| v.parse().ok()).unwrap_or(100).clamp(10, 400);
    let rows: u16 = q.get("rows").and_then(|v| v.parse().ok()).unwrap_or(30).clamp(2, 200);
    let kind = inst["kind"].as_str().unwrap_or("container").to_string();
    ws.on_upgrade(move |socket| console_session(socket, name, kind, cols, rows))
}

async fn console_session(mut socket: WebSocket, name: String, kind: String, cols: u16, rows: u16) {
    let pty_system = native_pty_system();
    let pair = match pty_system.openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }) {
        Ok(p) => p,
        Err(e) => {
            let _ = socket.send(Message::Text(json!({"type":"error","message": format!("PTY error: {e}")}).to_string().into())).await;
            return;
        }
    };
    let mut cmd = CommandBuilder::new("incus");
    if kind == "vm" {
        cmd.args(["console", "--force", &name]);
    } else {
        cmd.args([
            "exec", "--force-interactive", "--env", "TERM=xterm-256color", &name, "--", "sh", "-c",
            "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi",
        ]);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("LANG", "C.UTF-8");
    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(c) => c,
        Err(e) => {
            let _ = socket.send(Message::Text(json!({"type":"error","message": format!("Spawn error: {e}")}).to_string().into())).await;
            return;
        }
    };
    drop(pair.slave);
    let master = pair.master;
    let mut reader = match master.try_clone_reader() {
        Ok(r) => r,
        Err(e) => {
            let _ = socket.send(Message::Text(json!({"type":"error","message": format!("Reader error: {e}")}).to_string().into())).await;
            return;
        }
    };
    let mut writer = match master.take_writer() {
        Ok(w) => w,
        Err(e) => {
            let _ = socket.send(Message::Text(json!({"type":"error","message": format!("Writer error: {e}")}).to_string().into())).await;
            return;
        }
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if tx.send(text).is_err() { break; }
                }
            }
        }
    });
    let ready = json!({"type": "ready", "name": name, "kind": kind});
    let _ = socket.send(Message::Text(ready.to_string().into())).await;
    let mut size = PtySize { rows, cols, pixel_width: 0, pixel_height: 0 };
    loop {
        tokio::select! {
            out = rx.recv() => {
                match out {
                    Some(text) => {
                        let msg = json!({"type": "output", "data": text});
                        if socket.send(Message::Text(msg.to_string().into())).await.is_err() { break; }
                    }
                    None => {
                        let _ = socket.send(Message::Text(json!({"type":"exit","code": Value::Null}).to_string().into())).await;
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else { break; };
                match msg {
                    Message::Text(text) => {
                        if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                            match v["type"].as_str() {
                                Some("input") => {
                                    if let Some(data) = v["data"].as_str() {
                                        if writer.write_all(data.as_bytes()).is_err() { break; }
                                        let _ = writer.flush();
                                    }
                                }
                                Some("resize") => {
                                    let c = v["cols"].as_u64().unwrap_or(cols as u64).clamp(10, 400) as u16;
                                    let r = v["rows"].as_u64().unwrap_or(rows as u64).clamp(2, 200) as u16;
                                    size.cols = c;
                                    size.rows = r;
                                    let _ = master.resize(size);
                                }
                                _ => {}
                            }
                        }
                    }
                    Message::Binary(data) => {
                        let _ = writer.write_all(&data);
                        let _ = writer.flush();
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }
    let _ = child.kill();
}

// ---------------------------------------------------------------------------
// Handlers + router
// ---------------------------------------------------------------------------
async fn health(State(state): State<Arc<NodeState>>) -> Response {
    let cfg = state.config.lock().unwrap().clone();
    ok_json(json!({"ok": true, "service": "atrium-node", "name": cfg.name, "version": env!("CARGO_PKG_VERSION")}))
}

async fn root_info(State(state): State<Arc<NodeState>>) -> Response {
    let cfg = state.config.lock().unwrap().clone();
    ok_json(json!({"ok": true, "service": "atrium-node", "name": cfg.name, "version": env!("CARGO_PKG_VERSION"), "message": "API-only node agent. Use the mesh hub for provisioning."}))
}

async fn info(State(state): State<Arc<NodeState>>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    let cfg = state.config.lock().unwrap().clone();
    let instances = list_instances();
    let count = instances.as_ref().map(|v| v.len()).unwrap_or(0);
    let err = instances.as_ref().err().cloned();
    ok_json(json!({
        "ok": true, "name": cfg.name, "zone": cfg.zone, "version": env!("CARGO_PKG_VERSION"),
        "host": host_info(), "incus": incus_info(), "kvm": FsPath::new("/dev/kvm").exists(),
        "images": images_json(), "instances_count": count, "incus_error": err
    }))
}

async fn instances_get(State(state): State<Arc<NodeState>>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    match tokio::task::spawn_blocking(list_instances).await {
        Ok(Ok(list)) => ok_json(json!({"ok": true, "instances": list})),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn instances_post(State(state): State<Arc<NodeState>>, headers: HeaderMap, Json(payload): Json<Value>) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    match tokio::task::spawn_blocking(move || create_instance(&payload)).await {
        Ok(Ok(inst)) => (StatusCode::CREATED, Json(json!({"ok": true, "instance": inst}))).into_response(),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn action_post(State(state): State<Arc<NodeState>>, headers: HeaderMap, Path(name): Path<String>, Json(payload): Json<Value>) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    let action = payload["action"].as_str().unwrap_or("").to_string();
    match tokio::task::spawn_blocking(move || instance_action(&name, &action)).await {
        Ok(Ok(out)) => ok_json(json!({"ok": true, "output": out})),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn limits_post(State(state): State<Arc<NodeState>>, headers: HeaderMap, Path(name): Path<String>, Json(payload): Json<Value>) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    let ingress = payload["ingress_mbps"].as_f64().unwrap_or(0.0);
    let egress = payload["egress_mbps"].as_f64().unwrap_or(0.0);
    if ingress < 0.0 || egress < 0.0 { return err_json("Bandwidth limits cannot be negative.", StatusCode::BAD_REQUEST); }
    match tokio::task::spawn_blocking(move || set_bandwidth_limits(&name, ingress, egress)).await {
        Ok(Ok(out)) => ok_json(json!({"ok": true, "output": out})),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn snapshots_get(State(state): State<Arc<NodeState>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    match tokio::task::spawn_blocking(move || list_snapshots(&name)).await {
        Ok(Ok(snaps)) => ok_json(json!({"ok": true, "snapshots": snaps})),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn snapshots_post(State(state): State<Arc<NodeState>>, headers: HeaderMap, Path(name): Path<String>, Json(payload): Json<Value>) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    let snap = payload["name"].as_str().map(String::from).filter(|s| !s.is_empty());
    match tokio::task::spawn_blocking(move || snapshot_action(&name, "create", snap.as_deref())).await {
        Ok(Ok(out)) => ok_json(json!({"ok": true, "output": out})),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn snapshot_restore_post(State(state): State<Arc<NodeState>>, headers: HeaderMap, Path((name, snap)): Path<(String, String)>) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    match tokio::task::spawn_blocking(move || snapshot_action(&name, "restore", Some(&snap))).await {
        Ok(Ok(out)) => ok_json(json!({"ok": true, "output": out})),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn snapshot_delete(State(state): State<Arc<NodeState>>, headers: HeaderMap, Path((name, snap)): Path<(String, String)>) -> Response {
    if !authorized(&headers, &state) { return err_json("Unauthorized.", StatusCode::UNAUTHORIZED); }
    match tokio::task::spawn_blocking(move || snapshot_action(&name, "delete", Some(&snap))).await {
        Ok(Ok(out)) => ok_json(json!({"ok": true, "output": out})),
        Ok(Err(e)) => err_json(e, StatusCode::BAD_GATEWAY),
        Err(e) => err_json(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub async fn run(config_path: String, listen_override: Option<String>) -> Result<(), String> {
    let path = PathBuf::from(&config_path);
    let mut cfg = load_or_create_config(&path)?;
    if let Some(listen) = listen_override {
        cfg.listen = listen;
    }
    let (host, port) = cfg.listen.rsplit_once(':').ok_or("Listen address must be in host:port form.")?;
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let addr = format!("{host}:{port}");
    let state = Arc::new(NodeState { config: Mutex::new(cfg.clone()) });
    let app = Router::new()
        .route("/", get(root_info))
        .route("/api/health", get(health))
        .route("/api/info", get(info))
        .route("/api/instances", get(instances_get).post(instances_post))
        .route("/api/instances/{name}/action", post(action_post))
        .route("/api/instances/{name}/limits", post(limits_post))
        .route("/api/instances/{name}/console", get(console_ws))
        .route("/api/instances/{name}/snapshots", get(snapshots_get).post(snapshots_post))
        .route("/api/instances/{name}/snapshots/{snap}/restore", post(snapshot_restore_post))
        .route("/api/instances/{name}/snapshots/{snap}", axum::routing::delete(snapshot_delete))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| format!("cannot bind {addr}: {e}"))?;
    println!("Atrium node '{}' listening on http://{addr}", cfg.name);
    println!("Config: {}", path.display());
    println!("Token: {}", cfg.token);
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}
