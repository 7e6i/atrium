//! Read-only edge resolver.
//!
//! This is deliberately separate from the control plane and from the reverse
//! proxy in `edge.rs`: it has no fallback proxy, no auth, no cookies and no
//! route to the control-plane API. The only thing it does is return a JSON
//! array of currently active nodes' Tailscale IP addresses.
//!
//! Nodes are ordered with the newest running Atrium version first (so clients
//! don't get an outdated web server while the mesh rolls out an upgrade), then
//! by most recent heartbeat and address as a deterministic tie-breaker. Future
//! work can add client-side latency probing or node geo hints; the resolver
//! never returns node names, owners, paths or versions.

use atrium_rqlite::{now_secs, row_f64, row_opt_str, row_str, Db};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::json;
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Nodes that have not heartbeated for longer than this are considered down.
const ACTIVE_WINDOW_SECS: f64 = 30.0;
/// Short cache so public traffic cannot hammer rqlite.
const CACHE_TTL: Duration = Duration::from_secs(2);

pub struct ResolverState {
    db: Db,
    cache: Mutex<Option<(Instant, Arc<Vec<String>>)>>,
}

impl ResolverState {
    pub fn new(db: Db) -> Arc<Self> {
        Arc::new(Self {
            db,
            cache: Mutex::new(None),
        })
    }

    fn active_ips(&self) -> Vec<String> {
        let cached = {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|(at, list)| {
                if at.elapsed() < CACHE_TTL {
                    Some(Arc::clone(list))
                } else {
                    None
                }
            })
        };
        if let Some(list) = cached {
            return list.as_ref().clone();
        }
        let cutoff = now_secs() - ACTIVE_WINDOW_SECS;
        let rows = match self.db.query(
            "SELECT m.tailnet_ip AS tailnet_ip, n.version AS version, m.last_seen AS last_seen \
             FROM mesh_nodes m LEFT JOIN nodes n ON n.id = m.id \
             WHERE m.healthy = 1 AND m.last_seen >= ?1 AND m.tailnet_ip != ''",
            &[json!(cutoff)],
        ) {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("warning: edge resolver rqlite query failed: {err:#}");
                return Vec::new();
            }
        };
        let entries: Vec<(String, String, f64)> = rows
            .iter()
            .filter_map(|row| {
                let ip = tailscale_ip(&row_str(row, "tailnet_ip"))?;
                let version = row_opt_str(row, "version").unwrap_or_default();
                let last_seen = row_f64(row, "last_seen");
                Some((ip, version, last_seen))
            })
            .collect();
        let list = Arc::new(order_active_ips(entries));
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some((Instant::now(), Arc::clone(&list)));
        }
        list.as_ref().clone()
    }
}

/// Accept only addresses in Tailscale's CGNAT IPv4 range or ULA IPv6 prefix.
/// Anything else (LAN addresses, public IPs, garbage) is never handed out.
pub fn tailscale_ip(raw: &str) -> Option<String> {
    let ip: IpAddr = raw.trim().parse().ok()?;
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            if octets[0] == 100 && (64..=127).contains(&octets[1]) {
                Some(v4.to_string())
            } else {
                None
            }
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            if segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0 {
                Some(v6.to_string())
            } else {
                None
            }
        }
    }
}

/// Newest version first; within the same version, most recent heartbeat first,
/// then IP for deterministic output. Duplicate IPs are collapsed.
fn order_active_ips(mut entries: Vec<(String, String, f64)>) -> Vec<String> {
    entries.sort_by(|a, b| {
        let va = atrium_server::version::parse_version(&a.1);
        let vb = atrium_server::version::parse_version(&b.1);
        vb.cmp(&va)
            .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (ip, _, _) in entries {
        if seen.insert(ip.clone()) {
            out.push(ip);
        }
    }
    out
}

async fn list_handler(State(state): State<Arc<ResolverState>>) -> Response {
    let body = serde_json::to_vec(&state.active_ips()).unwrap_or_else(|_| b"[]".to_vec());
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// Minimal router: only `/` and `/resolve` return the IP list; every other
/// path is a 404. There is intentionally no proxy fallback here.
pub fn resolver_router(state: Arc<ResolverState>) -> Router {
    Router::new()
        .route("/", get(list_handler))
        .route("/resolve", get(list_handler))
        .fallback(not_found)
        .with_state(state)
}

pub async fn serve_resolver(state: Arc<ResolverState>, bind: std::net::SocketAddr) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| anyhow::anyhow!("bind edge resolver on {bind}: {e}"))?;
    println!("atrium edge resolver listening on http://{bind}");
    axum::serve(listener, resolver_router(state)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tailscale_addresses_are_returned() {
        assert_eq!(
            tailscale_ip("100.64.0.2").as_deref(),
            Some("100.64.0.2")
        );
        assert_eq!(
            tailscale_ip("100.64.0.1").as_deref(),
            Some("100.64.0.1")
        );
        assert_eq!(
            tailscale_ip("100.127.255.254").as_deref(),
            Some("100.127.255.254")
        );
        assert_eq!(
            tailscale_ip("fd7a:115c:a1e0::1").as_deref(),
            Some("fd7a:115c:a1e0::1")
        );
        assert_eq!(tailscale_ip("100.63.255.255"), None);
        assert_eq!(tailscale_ip("100.128.0.1"), None);
        assert_eq!(tailscale_ip("192.168.1.10"), None);
        assert_eq!(tailscale_ip("8.8.8.8"), None);
        assert_eq!(tailscale_ip(""), None);
        assert_eq!(tailscale_ip("not-an-ip"), None);
    }

    #[test]
    fn newest_version_comes_first_then_recent_then_ip() {
        let entries = vec![
            ("100.64.0.3".into(), "2026.12.24.9".into(), 100.0),
            ("100.64.0.2".into(), "2026.12.24.10".into(), 90.0),
            ("100.64.0.1".into(), "2026.12.24.10".into(), 110.0),
            ("100.64.0.1".into(), "2026.12.24.10".into(), 105.0),
        ];
        assert_eq!(
            order_active_ips(entries),
            vec!["100.64.0.1", "100.64.0.2", "100.64.0.3"]
        );
    }
}
