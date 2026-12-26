//! Android in-app Atrium client server.
//!
//! Mobile OSes do not run the desktop `atrium client run` service, so on
//! Android the Rust client core runs inside the Tauri process and serves the
//! local UI + encrypted file API on 127.0.0.1:7360. On first launch it serves
//! a setup form (server URL, owner, optional key import); after saving it
//! restarts as the client API.

use atrium_client::api::{self, ClientApiState};
use atrium_client::config::{
    default_ignores, ClientConfig, VolumeConfig,
};
use atrium_client::sync::ClientCore;
use atrium_client::{key, sync_all};
use axum::extract::{Form, State};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::Manager;

const LISTEN: &str = "127.0.0.1:7360";

const SETUP_HTML: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Atrium setup</title>
<style>
body{font-family:system-ui,sans-serif;background:#0d1117;color:#e6edf3;margin:0;padding:1.2rem}
main{max-width:28rem;margin:0 auto}
h1{font-size:1.35rem}p{color:#9da7b3;font-size:.9rem;line-height:1.4}
label{display:block;margin:.7rem 0 .25rem;font-size:.9rem}
input,textarea{width:100%;box-sizing:border-box;padding:.7rem;border-radius:.45rem;border:1px solid #30363d;background:#161b22;color:#e6edf3;font-size:1rem}
textarea{min-height:5rem}
button{width:100%;margin-top:1rem;padding:.85rem;font-size:1rem;font-weight:600;border:0;border-radius:.45rem;background:#238636;color:#fff}
.hint{color:#8b949e;font-size:.8rem}
</style></head><body><main>
<h1>Atrium Android client</h1>
<p>Keys and encryption stay on this device. Enter the mesh server and your owner name; the client
syncs and decrypts locally. A new key is generated unless you paste an existing key file.</p>
<form method="POST" action="/api/mobile/setup">
<label>Server URL</label><input name="server" placeholder="https://mesh.example.com" required>
<label>Owner</label><input name="owner" placeholder="test-user" required>
<label>Device name</label><input name="device_id" placeholder="pixel">
<label>Local sync folder path (inside app storage)</label><input name="volume" value="">
<label>Existing key file (optional JSON)</label><textarea name="key_json" placeholder='{"key_id":"...","key":"base64..."}'></textarea>
<button type="submit">Save &amp; start client</button>
</form>
<p class="hint">Note: the key is stored in the app's private data directory for this early build.</p>
</main></body></html>"#;

struct Paths {
    config: PathBuf,
    key: PathBuf,
    cache: PathBuf,
}

async fn setup_page() -> Html<&'static str> {
    Html(SETUP_HTML)
}

async fn setup_submit(
    State(paths): State<Arc<Paths>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let server = form.get("server").map(|s| s.trim().to_string()).unwrap_or_default();
    let owner = form.get("owner").map(|s| s.trim().to_string()).unwrap_or_default();
    if server.is_empty() || owner.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, Html("<p>Server and owner are required. <a href='/'>Back</a></p>")).into_response();
    }
    let device_id = form
        .get("device_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(atrium_client::config::default_device_id);
    let volume = form
        .get("volume")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            paths
                .config
                .parent()
                .unwrap_or(Path::new("."))
                .join("Atrium")
                .to_string_lossy()
                .to_string()
        });
    let key_json = form.get("key_json").map(|s| s.trim().to_string()).unwrap_or_default();
    let (key_id, key_bytes) = if !key_json.is_empty() {
        let value: Value = match serde_json::from_str(&key_json) {
            Ok(v) => v,
            Err(err) => {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Html(format!("<p>Invalid key JSON: {err}. <a href='/'>Back</a></p>")),
                )
                    .into_response();
            }
        };
        let b64 = value["key"].as_str().unwrap_or("");
        let bytes = match atrium_core::crypto::unb64(b64)
            .ok()
            .and_then(|b| atrium_core::crypto::to_key(&b).ok())
        {
            Some(k) => k,
            None => {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Html("<p>Key JSON must contain a base64 32-byte key. <a href='/'>Back</a></p>"),
                )
                    .into_response();
            }
        };
        let id = value["key_id"].as_str().unwrap_or("android").to_string();
        if let Err(err) = key::save_key(&paths.key, &id, &bytes) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Html(format!("Save key failed: {err:#}"))).into_response();
        }
        (id, bytes)
    } else {
        let (bytes, id) = key::generate_key();
        if let Err(err) = key::save_key(&paths.key, &id, &bytes) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Html(format!("Save key failed: {err:#}"))).into_response();
        }
        (id, bytes)
    };
    let mut vol = VolumeConfig::new(&volume);
    if vol.ignore.is_empty() {
        vol.ignore = default_ignores();
    }
    std::fs::create_dir_all(&volume).ok();
    let config = ClientConfig {
        server_url: server.trim_end_matches('/').to_string(),
        coordinator_url: String::new(),
        owner,
        device_id,
        listen: LISTEN.to_string(),
        key_file: Some(paths.key.to_string_lossy().to_string()),
        volumes: vec![vol],
    };
    if let Err(err) = config.save(&paths.config) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Html(format!("Save config failed: {err:#}"))).into_response();
    }
    let _ = (key_id, key_bytes);
    // Ask the setup server to stop; the outer loop then binds the client API.
    let _ = READY_TX.lock().map(|mut tx| {
        if let Some(sender) = tx.take() {
            let _ = sender.send(());
        }
    });
    Html("<!doctype html><meta name='viewport' content='width=device-width,initial-scale=1'><body style='font-family:system-ui;background:#0d1117;color:#e6edf3;padding:2rem'><h1>Saved. Starting Atrium…</h1><script>const t=setInterval(async()=>{try{const r=await fetch('/api/client/health');if(r.ok){clearInterval(t);location.href='/'}}catch(e){}},500);</script></body>").into_response()
}

static READY_TX: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>> =
    std::sync::Mutex::new(None);

pub fn start(handle: tauri::AppHandle) {
    let dir = handle
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("/data/local/tmp/atrium"));
    let paths = Paths {
        config: dir.join("client.json"),
        key: dir.join("client-key.json"),
        cache: dir.join("cache"),
    };
    std::fs::create_dir_all(&dir).ok();
    std::env::set_var("ATRIUM_CLIENT_CONFIG", &paths.config);
    std::env::set_var("ATRIUM_CLIENT_KEY_FILE", &paths.key);
    std::env::set_var("ATRIUM_CLIENT_CACHE_DIR", &paths.cache);
    tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(LISTEN).await {
            Ok(l) => l,
            Err(err) => {
                eprintln!("android client bind failed: {err}");
                return;
            }
        };
        if paths.config.is_file() && paths.key.is_file() {
            serve_client(listener, paths).await;
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        *READY_TX.lock().unwrap() = Some(tx);
        let state = Arc::new(paths.clone());
        let app = Router::new()
            .route("/", get(setup_page))
            .route("/index.html", get(setup_page))
            .route("/api/mobile/setup", post(setup_submit))
            .with_state(state);
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
        // Rebind once the setup listener has shut down, then serve the client.
        for _ in 0..40 {
            if let Ok(listener) = tokio::net::TcpListener::bind(LISTEN).await {
                serve_client(listener, paths).await;
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    });
}

impl Clone for Paths {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            key: self.key.clone(),
            cache: self.cache.clone(),
        }
    }
}

async fn serve_client(listener: tokio::net::TcpListener, paths: Paths) {
    let config = match ClientConfig::load(&paths.config) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("android client config error: {err:#}");
            return;
        }
    };
    let key_path = config.key_path();
    let (key_id, key) = match key::load_key(&key_path) {
        Ok(Some(k)) => k,
        _ => {
            eprintln!("android client key missing at {}", key_path.display());
            return;
        }
    };
    let core = ClientCore::new(config, key_id, key);
    let state = Arc::new(ClientApiState::new(core).with_config_path(paths.config));
    let _ = sync_all(&state).await;
    let sync_state = state.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let _ = sync_all(&sync_state).await;
        }
    });
    let _ = axum::serve(listener, api::router(state)).await;
}
