//! Background latency probes between mesh nodes.
//!
//! Each node agent asks the control plane for active Tailscale peers, sends a
//! short-timeout `GET /api/health` to each peer's tailnet address, and reports
//! successful round-trip times back. Offline or unresolvable peers are omitted,
//! and the payload is replaced each cycle so stale values age out quickly.

use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

pub const LATENCY_INTERVAL: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PEERS: usize = 32;
const DEFAULT_HEALTH_PORT: u16 = 7361;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerTarget {
    pub id: String,
    pub tailnet_ip: String,
    pub health_port: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LatencySample {
    pub to_node: String,
    pub rtt_ms: f64,
    pub measured_at: f64,
}

/// Parse the safe peer list returned by `GET /api/nodes/:id/peers`, dropping
/// duplicates, non-Tailscale addresses and unreasonable ports.
pub fn parse_peers(value: &Value) -> Vec<PeerTarget> {
    let mut out: Vec<PeerTarget> = Vec::new();
    let Some(list) = value["peers"].as_array() else {
        return out;
    };
    for peer in list {
        let id = peer["id"].as_str().unwrap_or("").trim().to_string();
        if id.is_empty() || out.iter().any(|existing| existing.id == id) {
            continue;
        }
        let Some(ip) = peer["tailnet_ip"]
            .as_str()
            .and_then(atrium_control::resolver::tailscale_ip)
        else {
            continue;
        };
        let port = peer["health_port"]
            .as_u64()
            .filter(|port| (1..=65535).contains(port))
            .unwrap_or(DEFAULT_HEALTH_PORT as u64) as u16;
        out.push(PeerTarget {
            id,
            tailnet_ip: ip,
            health_port: port,
        });
        if out.len() >= MAX_PEERS {
            break;
        }
    }
    out
}

pub async fn fetch_peers(
    client: &Client,
    control: &str,
    node_id: &str,
    token: Option<&str>,
) -> Result<Vec<PeerTarget>> {
    let url = format!(
        "{}/api/nodes/{node_id}/peers",
        control.trim_end_matches('/')
    );
    let mut req = client.get(&url).timeout(Duration::from_secs(5));
    if let Some(token) = token {
        req = req.header("x-node-token", token);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("control plane returned {status}: {body}");
    }
    let value: Value = resp.json().await.context("decode peers response")?;
    Ok(parse_peers(&value))
}

async fn probe_peer(client: Client, target: PeerTarget) -> Option<LatencySample> {
    let url = format!(
        "http://{}:{}/api/health",
        target.tailnet_ip, target.health_port
    );
    let started = Instant::now();
    let reachable = match client
        .get(&url)
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    };
    if !reachable {
        return None;
    }
    let rtt_ms = (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let measured_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    Some(LatencySample {
        to_node: target.id,
        rtt_ms,
        measured_at,
    })
}

/// Probe peers concurrently (bounded by `MAX_PEERS`) with a short timeout so
/// one slow host cannot delay the whole cycle.
pub async fn probe_peers(client: &Client, peers: &[PeerTarget]) -> Vec<LatencySample> {
    let mut tasks = JoinSet::new();
    for target in peers.iter().take(MAX_PEERS).cloned() {
        let client = client.clone();
        tasks.spawn(async move { probe_peer(client, target).await });
    }
    let mut samples = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Ok(Some(sample)) = result {
            samples.push(sample);
        }
    }
    samples.sort_by(|a, b| a.to_node.cmp(&b.to_node));
    samples
}

pub async fn report_samples(
    client: &Client,
    control: &str,
    node_id: &str,
    token: Option<&str>,
    samples: &[LatencySample],
) -> Result<()> {
    let url = format!(
        "{}/api/nodes/{node_id}/latency",
        control.trim_end_matches('/')
    );
    let payload: Vec<Value> = samples
        .iter()
        .map(|sample| {
            json!({
                "to_node": sample.to_node,
                "rtt_ms": sample.rtt_ms,
                "measured_at": sample.measured_at,
            })
        })
        .collect();
    let mut req = client
        .post(&url)
        .timeout(Duration::from_secs(5))
        .json(&json!({"samples": payload}));
    if let Some(token) = token {
        req = req.header("x-node-token", token);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("control plane returned {status}: {body}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_tailscale_peers_with_ports() {
        let value = json!({
            "peers": [
                {"id": "node-a", "tailnet_ip": "100.64.1.10", "health_port": 7361},
                {"id": "node-a", "tailnet_ip": "100.64.1.11", "health_port": 7361},
                {"id": "bad-lan", "tailnet_ip": "192.168.1.5", "health_port": 7361},
                {"id": "bad-ip", "tailnet_ip": "not-an-ip", "health_port": 7361},
                {"id": "node-b", "tailnet_ip": "fd7a:115c:a1e0::2", "health_port": 0},
            ]
        });
        let peers = parse_peers(&value);
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].id, "node-a");
        assert_eq!(peers[0].tailnet_ip, "100.64.1.10");
        assert_eq!(peers[0].health_port, 7361);
        assert_eq!(peers[1].id, "node-b");
        assert_eq!(peers[1].health_port, DEFAULT_HEALTH_PORT);
        assert!(parse_peers(&json!({})).is_empty());
    }

    #[tokio::test]
    async fn probes_local_health_endpoint_and_omits_failures() {
        use axum::routing::get;
        use axum::Router;

        let app = Router::new().route("/api/health", get(|| async { "{\"ok\":true}" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);

        let peers = vec![
            PeerTarget {
                id: "live".into(),
                tailnet_ip: "127.0.0.1".into(),
                health_port: addr.port(),
            },
            PeerTarget {
                id: "dead".into(),
                tailnet_ip: "127.0.0.1".into(),
                health_port: closed_port,
            },
        ];
        let client = Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let samples = probe_peers(&client, &peers).await;
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].to_node, "live");
        assert!(samples[0].rtt_ms >= 0.0);
        handle.abort();
    }
}
