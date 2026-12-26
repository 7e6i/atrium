pub mod assets;
pub mod auth;
pub mod client;
pub mod components;
pub mod enrollment;
pub use atrium_rqlite as db;
pub mod nodes;
pub mod edge;
pub mod error;
pub mod geocode;
pub mod invites;
pub mod keys;
pub mod map;
pub mod mesh;
pub mod oidc;
pub mod repos;
pub mod resolver;
pub mod state;
pub mod storage;
pub mod version;

use anyhow::{Context, Result};
use axum::extract::{DefaultBodyLimit, State};
use axum::routing::{delete, get, post};
use axum::Router;
use clap::Parser;
use state::{env_trim, trim_slash, AppState};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Parser, Debug)]
#[command(about = "Atrium control plane (web UI + management API)")]
struct Args {
    /// Listen address (defaults to ATRIUM_APP_HOST:ATRIUM_APP_PORT or 127.0.0.1:7361).
    #[arg(long)]
    bind: Option<SocketAddr>,
    /// Data directory for control.db and logs.
    #[arg(long, env = "ATRIUM_APP_DIR")]
    data: Option<PathBuf>,
    /// Internal coordinator URL.
    #[arg(long)]
    coordinator: Option<String>,
    /// Public control-plane URL.
    #[arg(long)]
    control_url: Option<String>,
    /// rqlite HTTP endpoint (required; default http://127.0.0.1:4001).
    #[arg(long, env = "ATRIUM_RQLITE_URL")]
    rqlite_url: Option<String>,
    /// Optional static frontend directory (defaults to embedded Vue build).
    #[arg(long, env = "ATRIUM_STATIC_DIR")]
    static_dir: Option<PathBuf>,
    /// Zero-trust server mode (default true): never unwrap/store data keys or
    /// decrypt files server-side. Set 0 for the legacy trusted-node mode.
    #[arg(long, env = "ATRIUM_ZERO_TRUST")]
    zero_trust: Option<String>,
}

fn resolve_bind(explicit: Option<SocketAddr>) -> SocketAddr {
    if let Some(addr) = explicit {
        return addr;
    }
    let host = env_trim("APP_HOST", "127.0.0.1");
    let port = env_trim("APP_PORT", "7361");
    format!("{host}:{port}")
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 7361)))
}

fn resolve_repo_root() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("install.sh").is_file() {
            return cwd;
        }
    }
    let compile_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::canonicalize(&compile_root).unwrap_or(compile_root)
}

fn build_state(args: Args) -> Result<Arc<AppState>> {
    let data_dir = args.data.unwrap_or_else(|| {
        crate::state::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".atrium")
            .join("control")
    });
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("create control data dir {}", data_dir.display()))?;
    let rqlite_url = args
        .rqlite_url
        .unwrap_or_else(|| env_trim("RQLITE_URL", "http://127.0.0.1:4001"));
    let rqlite_auth = env_trim("RQLITE_AUTH", "");
    let db = db::Db::connect(&rqlite_url, &rqlite_auth)
        .with_context(|| format!("connect to rqlite at {rqlite_url} (is rqlited running?)"))?;
    let coordinator = {
        let explicit = args.coordinator.unwrap_or_default();
        if !explicit.trim().is_empty() {
            trim_slash(&explicit)
        } else {
            let internal = env_trim("INTERNAL_COORDINATOR_URL", "");
            if !internal.is_empty() {
                trim_slash(&internal)
            } else {
                trim_slash(&env_trim("COORDINATOR_URL", "http://127.0.0.1:7362"))
            }
        }
    };
    let control_url = {
        let explicit = args.control_url.unwrap_or_default();
        if !explicit.trim().is_empty() {
            trim_slash(&explicit)
        } else {
            trim_slash(&env_trim("CONTROL_URL", ""))
        }
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let zero_trust = crate::state::parse_bool(args.zero_trust.as_deref(), true);
    Ok(Arc::new(AppState {
        db: Arc::new(db),
        client,
        app_dir: data_dir,
        coordinator_url: coordinator,
        control_url,
        static_dir: args.static_dir.unwrap_or_default(),
        repo_root: resolve_repo_root(),
        unlocked: Mutex::new(std::collections::HashMap::new()),
        unlocked_users: Mutex::new(std::collections::HashMap::new()),
        zero_trust,
    }))
}

pub async fn health_handler(State(state): State<Arc<AppState>>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let rqlite = state.db.status();
    let healthy = rqlite["healthy"].as_bool().unwrap_or(false);
    let status = if healthy {
        axum::http::StatusCode::OK
    } else {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        axum::Json(serde_json::json!({
            "ok": healthy,
            "service": "atrium-control",
            "metadata": {"backend": "rqlite", "rqlite": rqlite},
        })),
    )
        .into_response()
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(health_handler))
        .route("/api/version", get(version::version_handler))
        .route("/api/version/check", get(version::version_check_handler))
        .route("/api/auth/providers", get(auth::auth_providers_handler))
        .route("/api/auth/me", get(auth::auth_me_handler))
        .route("/api/auth/setup", post(auth::auth_setup_handler))
        .route("/api/auth/login", post(auth::auth_login_handler))
        .route("/api/auth/register", post(invites::register_handler))
        .route(
            "/api/enrollment-tokens",
            get(enrollment::list_enrollment_tokens_handler)
                .post(enrollment::create_enrollment_token_handler),
        )
        .route(
            "/api/enrollment-tokens/:token",
            delete(enrollment::revoke_enrollment_token_handler),
        )
        .route("/api/auth/logout", post(auth::auth_logout_handler))
        .route(
            "/api/invites",
            get(invites::list_invites_handler).post(invites::create_invite_handler),
        )
        .route("/api/invites/:token", delete(invites::revoke_invite_handler))
        .route("/api/auth/oidc/login", get(oidc::oidc_login_handler))
        .route("/api/auth/oidc/callback", get(oidc::oidc_callback_handler))
        .route("/api/setup/status", get(mesh::setup_status_handler))
        .route("/api/mesh/config", get(mesh::mesh_config_handler))
        .route("/api/mesh/bootstrap", post(mesh::mesh_bootstrap_handler))
        .route("/api/mesh/join", post(mesh::mesh_join_handler))
        .route(
            "/api/mesh",
            get(mesh::mesh_get_handler).put(mesh::mesh_put_handler),
        )
        .route("/api/mesh/status", get(mesh::mesh_status_handler))
        .route("/api/repos", get(repos::list_repos_handler))
        .route(
            "/api/repos/:owner/snapshots",
            get(repos::repo_snapshots_handler),
        )
        .route("/api/repos/:owner/tree", get(repos::repo_tree_handler))
        .route(
            "/api/repos/:owner/tree/all",
            get(repos::repo_tree_all_handler),
        )
        .route(
            "/api/repos/:owner/tree/upload",
            post(repos::repo_tree_upload_handler),
        )
        .route(
            "/api/repos/:owner/tree/file",
            get(repos::repo_tree_file_handler),
        )
        .route(
            "/api/repos/:owner/snapshots/:snapshot/ls",
            get(repos::repo_ls_handler),
        )
        .route(
            "/api/repos/:owner/snapshots/:snapshot/file",
            get(repos::repo_file_handler),
        )
        .route(
            "/api/mesh/nodes",
            get(mesh::list_mesh_nodes_handler).post(mesh::register_mesh_node_handler),
        )
        .route(
            "/api/mesh/nodes/:node_id",
            delete(mesh::delete_mesh_node_handler),
        )
        .route("/api/users", get(auth::list_users_handler))
        .route(
            "/api/users/:username",
            delete(auth::delete_user_handler).put(auth::update_user_role_handler),
        )
        .route("/api/nodes/register", post(nodes::node_register))
        .route("/api/map", get(map::map_handler))
        .route(
            "/api/nodes/:node_id/desired",
            post(nodes::node_set_desired),
        )
        .route(
            "/api/nodes/:node_id/storage-volumes",
            post(nodes::node_set_storage_volumes),
        )
        .route("/api/nodes/:node_id/status", post(nodes::node_status))
        .route("/api/nodes/:node_id/manifest", post(nodes::node_manifest))
        .route("/api/nodes/:node_id/peers", get(map::node_peers))
        .route("/api/nodes/:node_id/latency", post(map::node_latency))
        .route("/api/nodes", get(nodes::list_nodes))
        .route("/api/nodes/upgrade", post(nodes::upgrade_nodes))
        .route(
            "/api/nodes/:node_id",
            axum::routing::put(nodes::update_node).delete(nodes::delete_node),
        )
        .route(
            "/api/nodes/:node_id/upgrade",
            post(nodes::upgrade_node),
        )
        .route(
            "/api/nodes/:node_id/command",
            post(nodes::command_node),
        )
        .route(
            "/api/nodes/:node_id/edge",
            post(nodes::set_node_edge),
        )
        .route("/api/admin/rqlite", get(nodes::admin_rqlite))
        .route(
            "/api/admin/rqlite/:node_id/role",
            post(nodes::set_admin_rqlite_role),
        )
        .route(
            "/api/client/vault",
            get(client::get_vault_handler).put(client::put_vault_handler),
        )
        .route("/api/client/config", get(client::client_config_handler))
        .route("/api/components", get(components::list_components_handler))
        .route(
            "/api/components/heartbeat",
            post(components::heartbeat_handler),
        )
        .route(
            "/api/components/:node_id/:component/command",
            post(components::queue_command_handler),
        )
        .route("/api/keys", get(keys::status_handler))
        .route("/api/keys/node-key", get(keys::node_key_handler))
        .route("/api/auth/password", post(keys::change_password_handler))
        .route(
            "/api/storage/summary",
            get(storage::storage_summary_handler),
        )
        .route("/api/quota", get(storage::quota_handler))
        .route("/api/quota/self", get(storage::quota_self_handler))
        .route(
            "/api/quota/node/:node_id",
            get(storage::quota_node_handler),
        )
        .route("/api/notifications", get(storage::notifications_handler))
        .route(
            "/api/downloads/versions",
            get(assets::download_versions_handler),
        )
        .route("/downloads/:name", get(assets::download_handler))
        .route("/assets/:name", get(assets::serve_asset))
        .fallback(assets::spa_fallback)
        .layer(DefaultBodyLimit::max(repos::MAX_UPLOAD_BYTES))
        .with_state(state)
}

/// Build mesh (control-plane) state from environment defaults.
///
/// Used when another role embeds the control-plane router in-process instead of
/// proxying over HTTP. Requires `ATRIUM_RQLITE_URL` to be reachable.
pub fn state_from_env(data_dir: PathBuf, coordinator_url: String) -> Result<Arc<AppState>> {
    let rqlite_url = env_trim("RQLITE_URL", "http://127.0.0.1:4001");
    let rqlite_auth = env_trim("RQLITE_AUTH", "");
    let db = db::Db::connect(&rqlite_url, &rqlite_auth)
        .with_context(|| format!("connect to rqlite at {rqlite_url}"))?;
    std::fs::create_dir_all(&data_dir).ok();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let zero_trust = crate::state::parse_bool(
        std::env::var("ATRIUM_ZERO_TRUST").ok().as_deref(),
        true,
    );
    Ok(Arc::new(AppState {
        db: Arc::new(db),
        client,
        app_dir: data_dir,
        coordinator_url: trim_slash(&coordinator_url),
        control_url: trim_slash(&env_trim("CONTROL_URL", "")),
        static_dir: PathBuf::new(),
        repo_root: resolve_repo_root(),
        unlocked: Mutex::new(std::collections::HashMap::new()),
        unlocked_users: Mutex::new(std::collections::HashMap::new()),
        zero_trust,
    }))
}

pub async fn serve(state: Arc<AppState>, bind: SocketAddr) -> Result<()> {
    mesh::register_control_node(&state);
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind control plane on {bind}"))?;
    println!(
        "atrium control listening on http://{} (data: {}, coordinator: {})",
        bind,
        state.app_dir.display(),
        state.coordinator_url
    );
    axum::serve(listener, app).await?;
    Ok(())
}

pub async fn run_inner<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let parsed = Args::parse_from(args);
    let bind = resolve_bind(parsed.bind);
    let state = build_state(parsed)?;
    serve(state, bind).await
}

pub async fn run_with_args<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    run_inner(args).await
}

#[cfg(test)]
mod tests;
