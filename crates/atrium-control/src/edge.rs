//! Atrium edge/load-balancer: one entrypoint in front of the mesh.
//!
//! Two backend pools are routed by path:
//!
//! * **control** (`/api/health`) serves the UI and everything else;
//! * **coordinator** (`/health`) serves node registration, repository
//!   placement, repair, leases and `/api/status`.
//!
//! Clients only need one URL: the installer, the UI and nodes all talk to the
//! edge. Backends can be static (`--backend`, `--coordinator-backend`) or
//! discovered from rqlite's `mesh_nodes` registry.

use crate::error::ApiError;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderName, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clap::Parser;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

#[derive(Parser, Debug)]
#[command(about = "Atrium edge/load-balancer (single entrypoint for a mesh)")]
pub struct EdgeArgs {
    /// Listen address for the public or tailnet-facing edge.
    #[arg(long, env = "ATRIUM_EDGE_BIND", default_value = "0.0.0.0:8080")]
    pub bind: SocketAddr,
    /// Static control-plane URLs (comma-separated or repeated).
    #[arg(long = "backend", env = "ATRIUM_EDGE_BACKENDS", value_delimiter = ',')]
    pub backends: Vec<String>,
    /// Static coordinator URLs (comma-separated or repeated).
    #[arg(
        long = "coordinator-backend",
        env = "ATRIUM_EDGE_COORDINATOR_BACKENDS",
        value_delimiter = ','
    )]
    pub coordinator_backends: Vec<String>,
    /// Optional rqlite URL to discover control and coordinator nodes.
    #[arg(long, env = "ATRIUM_RQLITE_URL")]
    pub rqlite_url: Option<String>,
    /// How often to refresh the node directory from rqlite (seconds).
    #[arg(long, default_value_t = 15)]
    pub discover_interval: u64,
    /// How often to health-check backends (seconds).
    #[arg(long, default_value_t = 5)]
    pub health_interval: u64,
}

#[derive(Clone, Debug)]
struct Backend {
    url: String,
    healthy: bool,
    last_error: Option<String>,
    /// Consecutive failed probes. One blip (a slow /api/health while rqlite is
    /// busy) must not take the only backend out of rotation for 5 seconds.
    failures: u32,
}

/// One pool of interchangeable backends, round-robined with health preference.
struct Pool {
    backends: RwLock<Vec<Backend>>,
    rr: AtomicUsize,
    health_path: &'static str,
}

impl Pool {
    fn new(urls: Vec<String>, health_path: &'static str) -> Self {
        let mut list: Vec<Backend> = Vec::new();
        for url in urls {
            let normalized = url.trim().trim_end_matches('/').to_string();
            if normalized.is_empty() || list.iter().any(|b| b.url == normalized) {
                continue;
            }
            list.push(Backend {
                url: normalized,
                healthy: true,
                last_error: None,
                failures: 0,
            });
        }
        Self {
            backends: RwLock::new(list),
            rr: AtomicUsize::new(0),
            health_path,
        }
    }

    async fn replace(&self, urls: Vec<String>) {
        let mut guard = self.backends.write().await;
        let mut next: Vec<Backend> = Vec::new();
        for url in urls {
            let normalized = url.trim().trim_end_matches('/').to_string();
            if normalized.is_empty() || next.iter().any(|b| b.url == normalized) {
                continue;
            }
            if let Some(existing) = guard.iter().find(|b| b.url == normalized) {
                next.push(existing.clone());
            } else {
                next.push(Backend {
                    url: normalized,
                    healthy: true,
                    last_error: None,
                    failures: 0,
                });
            }
        }
        *guard = next;
    }

    async fn snapshot(&self) -> Vec<(String, bool, Option<String>)> {
        self.backends
            .read()
            .await
            .iter()
            .map(|b| (b.url.clone(), b.healthy, b.last_error.clone()))
            .collect()
    }

    /// Healthy first, starting at the round-robin position.
    async fn ordered(&self) -> Vec<String> {
        let snapshot = self.snapshot().await;
        if snapshot.is_empty() {
            return Vec::new();
        }
        let start = self.rr.fetch_add(1, Ordering::Relaxed) % snapshot.len();
        let mut candidates: Vec<(String, bool)> = snapshot
            .into_iter()
            .map(|(url, healthy, _)| (url, healthy))
            .collect();
        candidates.sort_by_key(|(_, healthy)| if *healthy { 0 } else { 1 });
        (0..candidates.len())
            .map(|offset| candidates[(start + offset) % candidates.len()].0.clone())
            .collect()
    }

    async fn mark(&self, url: &str, healthy: bool, err: Option<String>) {
        let mut guard = self.backends.write().await;
        if let Some(backend) = guard.iter_mut().find(|b| b.url == url) {
            if healthy {
                backend.healthy = true;
                backend.failures = 0;
                backend.last_error = None;
            } else {
                backend.failures = backend.failures.saturating_add(1);
                backend.last_error = err;
                if backend.failures >= 2 {
                    backend.healthy = false;
                }
            }
        }
    }

    async fn check(&self, client: &reqwest::Client) {
        let urls: Vec<String> = self
            .snapshot()
            .await
            .into_iter()
            .map(|(url, _, _)| url)
            .collect();
        for url in urls {
            let health_url = format!("{url}{}", self.health_path);
            let result = client
                .get(&health_url)
                .timeout(Duration::from_secs(3))
                .send()
                .await;
            match result {
                Ok(resp) if resp.status().is_success() => self.mark(&url, true, None).await,
                Ok(resp) => {
                    self.mark(
                        &url,
                        false,
                        Some(format!("health returned {}", resp.status().as_u16())),
                    )
                    .await;
                }
                Err(e) => self.mark(&url, false, Some(e.to_string())).await,
            }
        }
    }
}

pub struct EdgeState {
    control: Pool,
    coordinator: Pool,
    client: reqwest::Client,
}

impl EdgeState {
    pub fn with_coordinators(
        backends: Vec<String>,
        coordinator_backends: Vec<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            control: Pool::new(backends, "/api/health"),
            coordinator: Pool::new(coordinator_backends, "/health"),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
        })
    }

    pub async fn snapshot(&self) -> Vec<(String, bool, Option<String>)> {
        self.control.snapshot().await
    }

    pub async fn coordinator_snapshot(&self) -> Vec<(String, bool, Option<String>)> {
        self.coordinator.snapshot().await
    }

    /// Run one health pass over both backend pools (used by in-process hosts).
    pub async fn check_backends_public(&self) {
        self.check_backends().await;
    }

    async fn check_backends(&self) {
        self.control.check(&self.client).await;
        self.coordinator.check(&self.client).await;
    }

    pub async fn refresh_from_rqlite(&self, db: &atrium_rqlite::Db) {
        let rows = match db.query(
            "SELECT control_url, coordinator_url FROM mesh_nodes WHERE healthy = 1 ORDER BY id",
            &[],
        ) {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("warning: edge rqlite discovery failed: {e:#}");
                return;
            }
        };
        let controls: Vec<String> = rows
            .iter()
            .map(|row| atrium_rqlite::row_str(row, "control_url"))
            .filter(|url| !url.is_empty())
            .collect();
        let coordinators: Vec<String> = rows
            .iter()
            .map(|row| atrium_rqlite::row_str(row, "coordinator_url"))
            .filter(|url| !url.is_empty())
            .collect();
        if !controls.is_empty() {
            self.control.replace(controls).await;
        }
        if !coordinators.is_empty() {
            self.coordinator.replace(coordinators).await;
        }
    }
}

/// Coordinator-owned routes. Everything else goes to the control plane.
///
/// `GET /api/repos` is the control plane's catalog (owner-scoped); the
/// coordinator's own catalog is reached directly by the control plane, not
/// through the edge, so there is no ambiguity.
fn is_coordinator_request(method: &Method, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    if path == "/api/storage/nodes" || path == "/api/status" {
        return true;
    }
    let Some(rest) = path.strip_prefix("/api/repos/") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.len() {
        // POST /api/repos/<repo> registers the repository owner.
        1 => *method != Method::GET,
        _ => matches!(
            segments[1],
            "nodes" | "placement" | "objects" | "repair" | "lease"
        ),
    }
}

async fn health_handler(State(state): State<Arc<EdgeState>>) -> Response {
    let control = state.snapshot().await;
    let coordinator = state.coordinator_snapshot().await;
    let healthy = control.iter().filter(|(_, ok, _)| *ok).count();
    let coord_healthy = coordinator.iter().filter(|(_, ok, _)| *ok).count();
    let list = |items: &[(String, bool, Option<String>)]| {
        items
            .iter()
            .map(|(url, healthy, err)| json!({"url": url, "healthy": healthy, "last_error": err}))
            .collect::<Vec<_>>()
    };
    let body = json!({
        "ok": healthy > 0,
        "service": "atrium-edge",
        "healthy_backends": healthy,
        "total_backends": control.len(),
        "backends": list(&control),
        "coordinator": {
            "healthy_backends": coord_healthy,
            "total_backends": coordinator.len(),
            "backends": list(&coordinator),
        },
    });
    // Readiness, not just liveness: a load balancer should not send traffic to
    // an edge that has no control-plane backend.
    if healthy > 0 {
        Json(body).into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
    }
}

async fn proxy_handler(
    State(state): State<Arc<EdgeState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let coordinator = is_coordinator_request(&method, uri.path());
    let pool = if coordinator {
        &state.coordinator
    } else {
        &state.control
    };
    if pool.snapshot().await.is_empty() {
        let what = if coordinator {
            "coordinator"
        } else {
            "control-plane"
        };
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": format!("No {what} backends configured or discovered")})),
        )
            .into_response();
    }

    let path_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());
    let req_method = match reqwest::Method::from_bytes(method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return ApiError::bad_request("Unsupported HTTP method").into_response(),
    };
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or("http").trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "http".to_string());

    let mut last_error = String::new();
    for backend in pool.ordered().await {
        let url = format!("{backend}{path_query}");
        let mut builder = state
            .client
            .request(req_method.clone(), &url)
            .timeout(Duration::from_secs(30));
        for (name, value) in headers.iter() {
            let name_str = name.as_str();
            if matches!(
                name_str,
                "host"
                    | "content-length"
                    | "connection"
                    | "transfer-encoding"
                    | "accept-encoding"
                    | "keep-alive"
                    | "x-atrium-node"
                    | "x-atrium-node-token"
            ) {
                continue;
            }
            if name_str == "x-forwarded-proto" {
                continue;
            }
            if let Ok(v) = value.to_str() {
                builder = builder.header(name_str, v);
            }
        }
        if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
            builder = builder.header("x-forwarded-host", host);
        }
        builder = builder.header("x-forwarded-proto", &proto);
        let response = match builder.body(body.to_vec()).send().await {
            Ok(resp) => resp,
            Err(e) => {
                // A slow/flaky backend request is not proof the backend is down
                // (health checks decide that). Report the real error instead of
                // black-holing the whole pool with "No healthy backend".
                last_error = format!("{backend}: {e}");
                continue;
            }
        };
        let status =
            StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        if matches!(status.as_u16(), 502 | 503 | 504) && pool.snapshot().await.len() > 1 {
            // Another backend may be healthy; with a single backend, pass its
            // answer through so the UI shows the real cause.
            last_error = format!("{backend}: returned {}", status.as_u16());
            continue;
        }
        let mut out_headers = HeaderMap::new();
        for (name, value) in response.headers() {
            let name_str = name.as_str();
            if matches!(
                name_str,
                "content-length"
                    | "content-encoding"
                    | "transfer-encoding"
                    | "connection"
                    | "keep-alive"
            ) {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(name_str.as_bytes()),
                axum::http::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                out_headers.append(hn, hv);
            }
        }
        // Stream the body: restores can be large and the edge should not buffer
        // whole files in memory.
        return (
            status,
            out_headers,
            Body::from_stream(response.bytes_stream()),
        )
            .into_response();
    }
    let (status, detail) = if last_error.is_empty() {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "No healthy backend available".to_string(),
        )
    } else {
        (
            StatusCode::GATEWAY_TIMEOUT,
            format!("Backend did not answer: {last_error}"),
        )
    };
    (status, Json(json!({"detail": detail, "last_error": last_error}))).into_response()
}

pub fn edge_router(state: Arc<EdgeState>) -> Router {
    Router::new()
        .route("/api/edge/status", get(health_handler))
        .fallback(proxy_handler)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state)
}

pub async fn serve_edge(state: Arc<EdgeState>, bind: SocketAddr) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| anyhow::anyhow!("bind edge on {bind}: {e}"))?;
    let control = state.snapshot().await.len();
    let coordinator = state.coordinator_snapshot().await.len();
    println!(
        "atrium edge listening on http://{} ({control} control, {coordinator} coordinator backend(s))",
        bind
    );
    axum::serve(listener, edge_router(state)).await?;
    Ok(())
}

pub async fn run_inner<I, T>(args: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args = EdgeArgs::parse_from(args);
    let state =
        EdgeState::with_coordinators(args.backends.clone(), args.coordinator_backends.clone());
    let mut db: Option<Arc<atrium_rqlite::Db>> = None;
    if let Some(url) = args.rqlite_url.as_deref().filter(|u| !u.trim().is_empty()) {
        let auth = std::env::var("ATRIUM_RQLITE_AUTH").unwrap_or_default();
        let connected = Arc::new(atrium_rqlite::Db::connect(url, &auth)?);
        state.refresh_from_rqlite(&connected).await;
        db = Some(connected);
    }
    if let Some(db) = db {
        let state = state.clone();
        let interval = Duration::from_secs(args.discover_interval.max(1));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                state.refresh_from_rqlite(&db).await;
            }
        });
    }
    {
        let state = state.clone();
        let interval = Duration::from_secs(args.health_interval.max(1));
        tokio::spawn(async move {
            loop {
                state.check_backends().await;
                tokio::time::sleep(interval).await;
            }
        });
    }
    serve_edge(state, args.bind).await
}

pub async fn run_with_args<I, T>(args: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    run_inner(args).await
}

#[cfg(test)]
mod tests {
    use super::{edge_router, is_coordinator_request, EdgeState};
    use axum::http::Method;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{json, Value};

    #[test]
    fn routes_the_two_planes() {
        for path in [
            "/api/storage/nodes",
            "/api/status",
            "/api/repos/alice/nodes",
            "/api/repos/alice/placement",
            "/api/repos/alice/objects",
            "/api/repos/alice/objects/remove",
            "/api/repos/alice/objects/data/abc",
            "/api/repos/alice/repair",
            "/api/repos/alice/lease",
        ] {
            assert!(is_coordinator_request(&Method::GET, path), "{path}");
        }
        assert!(is_coordinator_request(&Method::POST, "/api/repos/alice"));
        for path in [
            "/api/repos",
            "/api/repos/alice",
            "/api/repos/alice/snapshots",
            "/api/repos/alice/snapshots/latest/ls",
            "/api/health",
            "/api/nodes",
            "/",
        ] {
            assert!(!is_coordinator_request(&Method::GET, path), "{path}");
        }
    }

    async fn spawn_backend(name: &'static str) -> String {
        let app = Router::new()
            .route(
                "/health",
                get(move || async move { Json(json!({"ok": true, "name": name})) }),
            )
            .route(
                "/api/health",
                get(move || async move { Json(json!({"ok": true, "name": name})) }),
            )
            .route(
                "/api/storage/nodes",
                get(move || async move { Json(json!({"plane": name})) }),
            )
            .route(
                "/api/repos/alice/objects",
                post(move || async move { Json(json!({"plane": name})) }),
            )
            .route(
                "/api/repos/alice/snapshots",
                get(move || async move { Json(json!({"plane": name})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn proxies_each_plane_to_its_pool() {
        let control = spawn_backend("control").await;
        let coordinator = spawn_backend("coordinator").await;
        let state = EdgeState::with_coordinators(vec![control], vec![coordinator]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = edge_router(state);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::new();
        let get = |path: &'static str| {
            let client = client.clone();
            async move {
                client
                    .get(format!("http://{addr}{path}"))
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        };
        assert_eq!(get("/api/repos/alice/snapshots").await["plane"], "control");
        assert_eq!(get("/api/storage/nodes").await["plane"], "coordinator");
        let recorded: Value = client
            .post(format!("http://{addr}/api/repos/alice/objects"))
            .json(&json!({"kind": "data"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(recorded["plane"], "coordinator");
    }
}
