//! Mesh Map endpoint, node latency reporting and probe peer discovery.
//!
//! Nodes run a small background latency loop every ~30s and report successful
//! RTT samples to the control plane. The Map page reads the aggregated,
//! owner/redaction-aware view from `/api/map`.
//!
//! Two concepts are kept separate here:
//!
//! * `desired.location` is the human-managed **location / failure domain**
//!   label (usually a ZIP / postal code). It drives placement, grouping and the
//!   unlocated/fallback behaviour.
//! * `desired.map_position` is an optional, owner-managed **map position**
//!   (`postal_code`, `source`, `updated_at`) — a validated ZIP / ZIP+4 code
//!   that places the node's marker independently of its failure domain. It can
//!   change when a laptop travels and is never derived from the node's
//!   LAN/Tailscale IP.
//!
//! `/api/map` geocodes explicit map-position ZIP codes (and falls back to the
//! location/ZIP only when no map position is set), marks both approximate, and
//! clusters nodes only when their points are genuinely close.

use crate::auth::require_user;
use crate::db::{now_secs, row_f64, row_str};
use crate::error::{ApiError, ApiResult};
use crate::state::{valid_identifier, AppState};
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Latency samples older than this are ignored by the Map page.
const LATENCY_FRESH_SECS: f64 = 120.0;
/// Only mesh nodes that heartbeat within this window are probe targets.
const PEER_ACTIVE_WINDOW_SECS: f64 = 60.0;
/// Default control-plane health port used by nodes when probing a peer.
const DEFAULT_CONTROL_PORT: u16 = 7361;
/// Points closer than this are merged into one marker bubble. Two distinct
/// places that merely share a ZIP+4 are usually farther apart and stay separate.
const CLUSTER_RADIUS_M: f64 = 60.0;
const EARTH_RADIUS_M: f64 = 6_371_008.8;

#[derive(Clone, Debug)]
struct LatencySummary {
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
    samples: usize,
    measured_at: f64,
}

fn median_sorted(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

fn summarize_latency_rows(rows: &[(String, f64, f64)]) -> BTreeMap<String, LatencySummary> {
    let mut grouped: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    for (to_node, rtt_ms, measured_at) in rows {
        if to_node.is_empty() || !rtt_ms.is_finite() || *rtt_ms < 0.0 {
            continue;
        }
        grouped
            .entry(to_node.clone())
            .or_default()
            .push((*rtt_ms, *measured_at));
    }
    let mut out = BTreeMap::new();
    for (node, samples) in grouped {
        let mut rtts: Vec<f64> = samples.iter().map(|(rtt, _)| *rtt).collect();
        rtts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let measured_at = samples
            .iter()
            .map(|(_, at)| *at)
            .fold(0.0_f64, f64::max);
        out.insert(
            node,
            LatencySummary {
                median_ms: median_sorted(&rtts),
                min_ms: rtts[0],
                max_ms: *rtts.last().unwrap_or(&rtts[0]),
                samples: rtts.len(),
                measured_at,
            },
        );
    }
    out
}

fn latency_by_node(state: &AppState) -> BTreeMap<String, LatencySummary> {
    let cutoff = now_secs() - LATENCY_FRESH_SECS;
    let rows = state
        .db
        .query(
            "SELECT to_node, rtt_ms, measured_at FROM node_latencies WHERE measured_at >= ?1 ORDER BY to_node, rtt_ms",
            &[json!(cutoff)],
        )
        .unwrap_or_default();
    let samples: Vec<(String, f64, f64)> = rows
        .iter()
        .map(|row| {
            (
                row_str(row, "to_node"),
                row_f64(row, "rtt_ms"),
                row_f64(row, "measured_at"),
            )
        })
        .collect();
    summarize_latency_rows(&samples)
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

pub fn valid_coordinates(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

#[derive(Clone, Debug, PartialEq)]
struct MapPosition {
    lat: f64,
    lon: f64,
    /// `postal` (explicit map position ZIP) or `geocode` (location fallback).
    source: String,
    accuracy_m: Option<f64>,
    updated_at: Option<f64>,
    postal_code: Option<String>,
}

#[derive(Clone, Debug)]
struct StoredMapPosition {
    postal_code: String,
    updated_at: Option<f64>,
}

/// Parse an owner-managed map position from a node's desired config. Values are
/// re-validated defensively (old/invalid data falls back to geocoding location).
fn parse_stored_position(desired: &Value) -> Option<StoredMapPosition> {
    let value = desired.get("map_position")?;
    if !value.is_object() {
        return None;
    }
    let raw = value.get("postal_code").and_then(Value::as_str)?;
    let postal_code = crate::geocode::normalize_map_postal_code(raw)?;
    let updated_at = value
        .get("updated_at")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0);
    Some(StoredMapPosition {
        postal_code,
        updated_at,
    })
}

/// True when a source is geocoded and must be labelled approximate on the map.
fn source_is_approximate(source: &str) -> bool {
    matches!(source, "geocode" | "postal")
}

fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dphi = (lat2 - lat1).to_radians();
    let dlambda = (lon2 - lon1).to_radians();
    let a = (dphi / 2.0).sin().powi(2)
        + phi1.cos() * phi2.cos() * (dlambda / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_M * a.sqrt().atan2((1.0 - a).sqrt())
}

/// Group nearby points into marker clusters.
///
/// Each input is `(approximate, lat, lon)`. Only points of the same
/// confidence class merge: two exact positions within [`CLUSTER_RADIUS_M`]
/// become one bubble (for example two laptops on the same desk), while a ZIP
/// fallback centroid never swallows a precise marker nearby. Grouping is
/// anchored on the first point of a cluster so long chains do not drift.
fn assign_clusters(points: &[(bool, f64, f64)]) -> Vec<Vec<usize>> {
    let mut clusters: Vec<(bool, f64, f64, Vec<usize>)> = Vec::new();
    for (index, (approximate, lat, lon)) in points.iter().enumerate() {
        if let Some(cluster) = clusters.iter_mut().find(|(c_approx, anchor_lat, anchor_lon, _)| {
            c_approx == approximate
                && haversine_m(*anchor_lat, *anchor_lon, *lat, *lon) <= CLUSTER_RADIUS_M
        }) {
            cluster.3.push(index);
        } else {
            clusters.push((*approximate, *lat, *lon, vec![index]));
        }
    }
    clusters.into_iter().map(|(_, _, _, members)| members).collect()
}

fn build_node_entry(
    real_id: &str,
    view: &Value,
    owner: &str,
    username: &str,
    raw_tag: &str,
    latency: &BTreeMap<String, LatencySummary>,
    position: Option<&MapPosition>,
    approximate: bool,
    has_explicit_position: bool,
) -> Value {
    let summary = latency.get(real_id);
    json!({
        "id": view["id"],
        "name": view["name"],
        "owner": owner,
        "is_owner": owner == username,
        "online": view["online"].as_bool().unwrap_or(false),
        "last_seen": view["last_seen"],
        "location": raw_tag,
        "map_position": position.map(|p| json!({
            "lat": p.lat,
            "lon": p.lon,
            "postal_code": p.postal_code,
            "source": p.source,
            "accuracy_m": p.accuracy_m,
            "updated_at": p.updated_at,
        })),
        "map_source": position.map(|p| p.source.clone()),
        "map_approximate": approximate,
        "map_accuracy_m": position.and_then(|p| p.accuracy_m),
        "map_updated_at": position.and_then(|p| p.updated_at),
        "has_map_position": has_explicit_position,
        "latency_ms": summary.map(|s| round1(s.median_ms)),
        "latency_min_ms": summary.map(|s| round1(s.min_ms)),
        "latency_max_ms": summary.map(|s| round1(s.max_ms)),
        "latency_samples": summary.map(|s| s.samples),
        "latency_measured_at": summary.map(|s| s.measured_at),
    })
}

struct UnlocatedGroup {
    tag: String,
    reason: String,
    nodes: Vec<Value>,
}

struct LocatedNode {
    node: Value,
    position: MapPosition,
    approximate: bool,
    label: String,
    zip: Option<String>,
    place_name: String,
    tag: String,
}

struct Record {
    real_id: String,
    view: Value,
    owner: String,
    location: String,
    zip: Option<String>,
    tag_key: String,
    explicit: Option<StoredMapPosition>,
}

fn sort_node_entries(nodes: &mut [Value]) {
    nodes.sort_by(|a, b| {
        let a_own = a["is_owner"].as_bool().unwrap_or(false);
        let b_own = b["is_owner"].as_bool().unwrap_or(false);
        let a_online = a["online"].as_bool().unwrap_or(false);
        let b_online = b["online"].as_bool().unwrap_or(false);
        let a_name = a["name"].as_str().unwrap_or("").to_lowercase();
        let b_name = b["name"].as_str().unwrap_or("").to_lowercase();
        b_own
            .cmp(&a_own)
            .then_with(|| b_online.cmp(&a_online))
            .then_with(|| a_name.cmp(&b_name))
    });
}

fn build_location_group(members: &[&LocatedNode]) -> Value {
    let first = members[0];
    let mut nodes: Vec<Value> = members.iter().map(|m| m.node.clone()).collect();
    sort_node_entries(&mut nodes);

    let count = members.len() as f64;
    let lat = members.iter().map(|m| m.position.lat).sum::<f64>() / count;
    let lon = members.iter().map(|m| m.position.lon).sum::<f64>() / count;
    let zip = first
        .zip
        .clone()
        .filter(|z| members.iter().all(|m| m.zip.as_deref() == Some(z.as_str())));
    let label = zip.clone().unwrap_or_else(|| first.label.clone());
    let place_name = members
        .iter()
        .map(|m| m.place_name.clone())
        .find(|p| !p.is_empty())
        .unwrap_or_default();
    let all_same_source = members
        .iter()
        .all(|m| m.position.source == first.position.source);
    let source = if all_same_source {
        first.position.source.clone()
    } else {
        "mixed".to_string()
    };
    let accuracy_m = members
        .iter()
        .filter_map(|m| m.position.accuracy_m)
        .fold(None::<f64>, |acc, value| {
            Some(acc.map_or(value, |current: f64| current.max(value)))
        });
    let updated_at = members
        .iter()
        .filter_map(|m| m.position.updated_at)
        .fold(None::<f64>, |acc, value| {
            Some(acc.map_or(value, |current: f64| current.max(value)))
        });
    let mut tags: Vec<String> = Vec::new();
    for member in members {
        if !tags.iter().any(|tag| tag == &member.tag) {
            tags.push(member.tag.clone());
        }
    }
    let online_count = nodes
        .iter()
        .filter(|node| node["online"].as_bool().unwrap_or(false))
        .count();
    let mut node_latencies: Vec<f64> = nodes
        .iter()
        .filter_map(|node| node["latency_ms"].as_f64())
        .collect();
    node_latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let latency_ms = if node_latencies.is_empty() {
        None
    } else {
        Some(round1(median_sorted(&node_latencies)))
    };
    // Keyed by the already-redacted display id of the first member (owner's
    // real id, or `hidden-node-N` for others), so it never leaks another
    // user's real node id and stays stable while a node moves.
    let first_id = nodes[0]["id"].as_str().unwrap_or("").to_string();
    let key = format!("at:{first_id}+{}", nodes.len());
    json!({
        "key": key,
        "zip": zip,
        "label": label,
        "place_name": place_name,
        "lat": lat,
        "lon": lon,
        "source": source,
        "approximate": first.approximate,
        "accuracy_m": accuracy_m,
        "updated_at": updated_at,
        "tags": tags,
        "nodes": nodes,
        "node_count": nodes.len(),
        "online_count": online_count,
        "latency_ms": latency_ms,
    })
}

pub async fn map_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state, &headers)?;
    let views = crate::nodes::list_node_views_for_user(&state, &user)?;
    let latency = latency_by_node(&state);

    let mut records: Vec<Record> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    let mut map_codes: Vec<String> = Vec::new();
    for (real_id, view) in views {
        let owner = view["desired"]["owner"]
            .as_str()
            .unwrap_or("default")
            .to_string();
        let raw_tag = view["desired"]["location"]
            .as_str()
            .unwrap_or("default")
            .trim()
            .to_string();
        let location = crate::geocode::canonical_location(&raw_tag);
        let zip = crate::geocode::normalize_postal_code(&location);
        let tag_key = crate::geocode::normalize_tag(&location);
        let explicit = parse_stored_position(&view["desired"]);
        match &explicit {
            Some(position) => map_codes.push(position.postal_code.clone()),
            None => tags.push(location.clone()),
        }
        records.push(Record {
            real_id,
            view,
            owner,
            location,
            zip,
            tag_key,
            explicit,
        });
    }

    let resolved = crate::geocode::resolve_tags(&state, &tags).await;
    let resolved_map = crate::geocode::resolve_postal_codes(&state, &map_codes).await;
    let mut located: Vec<LocatedNode> = Vec::new();
    let mut unlocated: BTreeMap<String, UnlocatedGroup> = BTreeMap::new();

    for record in records {
        let Record {
            real_id,
            view,
            owner,
            location,
            zip,
            tag_key,
            explicit,
        } = record;
        let has_explicit = explicit.is_some();
        let resolved_position: Result<(MapPosition, String, Option<String>), String> = match explicit {
            Some(stored) => {
                let key = crate::geocode::normalize_tag(&stored.postal_code);
                match resolved_map.get(&key) {
                    Some(res) if res.status == "located" && res.lat.is_some() && res.lon.is_some() => {
                        Ok((
                            MapPosition {
                                lat: res.lat.unwrap_or(0.0),
                                lon: res.lon.unwrap_or(0.0),
                                source: "postal".into(),
                                accuracy_m: None,
                                updated_at: stored.updated_at,
                                postal_code: Some(stored.postal_code.clone()),
                            },
                            res.display_name.clone(),
                            Some(stored.postal_code.clone()),
                        ))
                    }
                    other => Err(other
                        .map(|res| {
                            if res.reason.is_empty() {
                                "map position ZIP code not located".to_string()
                            } else {
                                res.reason.clone()
                            }
                        })
                        .unwrap_or_else(|| "map position ZIP code not located".to_string())),
                }
            }
            None => match resolved.get(&tag_key) {
                Some(res)
                    if res.status == "located"
                        && res.lat.is_some()
                        && res.lon.is_some()
                        && valid_coordinates(res.lat.unwrap_or(0.0), res.lon.unwrap_or(0.0)) =>
                {
                    Ok((
                        MapPosition {
                            lat: res.lat.unwrap_or(0.0),
                            lon: res.lon.unwrap_or(0.0),
                            source: "geocode".into(),
                            accuracy_m: None,
                            updated_at: None,
                            postal_code: zip.clone(),
                        },
                        res.display_name.clone(),
                        zip.clone(),
                    ))
                }
                other => Err(other
                    .map(|res| {
                        if res.reason.is_empty() {
                            "not located".to_string()
                        } else {
                            res.reason.clone()
                        }
                    })
                    .unwrap_or_else(|| "not located".to_string())),
            },
        };
        let (position, source_place, label_zip) = match resolved_position {
            Ok(value) => value,
            Err(reason) => {
                let group_key = if has_explicit {
                    crate::geocode::normalize_tag(&location)
                } else {
                    tag_key.clone()
                };
                let node = build_node_entry(
                    &real_id,
                    &view,
                    &owner,
                    &user.username,
                    &location,
                    &latency,
                    None,
                    false,
                    has_explicit,
                );
                let group = unlocated.entry(group_key).or_insert_with(|| UnlocatedGroup {
                    tag: location.clone(),
                    reason,
                    nodes: Vec::new(),
                });
                group.nodes.push(node);
                continue;
            }
        };
        let approximate = source_is_approximate(&position.source);
        let node = build_node_entry(
            &real_id,
            &view,
            &owner,
            &user.username,
            &location,
            &latency,
            Some(&position),
            approximate,
            has_explicit,
        );
        let label = label_zip.clone().unwrap_or_else(|| {
            if !source_place.is_empty() {
                source_place.clone()
            } else {
                location.clone()
            }
        });
        located.push(LocatedNode {
            node,
            position,
            approximate,
            label,
            zip: label_zip,
            place_name: source_place,
            tag: location,
        });
    }

    let points: Vec<(bool, f64, f64)> = located
        .iter()
        .map(|item| {
            (
                item.approximate,
                item.position.lat,
                item.position.lon,
            )
        })
        .collect();
    let mut locations: Vec<Value> = assign_clusters(&points)
        .into_iter()
        .map(|indices| {
            let members: Vec<&LocatedNode> = indices.iter().map(|i| &located[*i]).collect();
            build_location_group(&members)
        })
        .collect();
    locations.sort_by(|a, b| {
        let a_label = a["label"].as_str().unwrap_or("").to_lowercase();
        let b_label = b["label"].as_str().unwrap_or("").to_lowercase();
        a_label.cmp(&b_label).then_with(|| {
            a["key"]
                .as_str()
                .unwrap_or("")
                .cmp(b["key"].as_str().unwrap_or(""))
        })
    });

    let mut unlocated_list: Vec<Value> = unlocated
        .into_iter()
        .map(|(_, mut group)| {
            sort_node_entries(&mut group.nodes);
            json!({
                "tag": group.tag,
                "reason": group.reason,
                "nodes": group.nodes,
                "node_count": group.nodes.len(),
            })
        })
        .collect();
    unlocated_list.sort_by(|a, b| {
        let a_tag = a["tag"].as_str().unwrap_or("").to_lowercase();
        let b_tag = b["tag"].as_str().unwrap_or("").to_lowercase();
        a_tag.cmp(&b_tag)
    });

    Ok(Json(json!({
        "locations": locations,
        "unlocated": unlocated_list,
        "updated_at": now_secs(),
        "latency_window_secs": LATENCY_FRESH_SECS,
        "cluster_radius_m": CLUSTER_RADIUS_M,
        "attribution": {
            "tiles": "© OpenStreetMap contributors",
            "geocoding": "OpenStreetMap Nominatim",
        },
    })))
}

/// Node-authenticated: receive the latest successful latency probes from a
/// node agent. The report replaces that node's previous samples so an omitted
/// (offline/unresolvable) peer does not keep stale latency.
pub async fn node_latency(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    crate::nodes::check_node_token(&state, &headers, &node_id)?;
    let nodes = crate::nodes::load_nodes_checked(&state)?;
    if !nodes.contains_key(&node_id) {
        return Err(ApiError::not_found("Node is not registered with this mesh."));
    }
    let samples = body["samples"].as_array().cloned().unwrap_or_default();
    if samples.len() > 256 {
        return Err(ApiError::bad_request("Too many latency samples."));
    }
    let now = now_secs();
    let mut statements: Vec<(&str, Vec<Value>)> = Vec::new();
    statements.push((
        "DELETE FROM node_latencies WHERE from_node = ?1",
        vec![json!(node_id.as_str())],
    ));
    let mut reported = 0usize;
    for sample in samples {
        let to_node = sample["to_node"].as_str().unwrap_or("").trim().to_string();
        if to_node.is_empty() || !valid_identifier(&to_node) || to_node == node_id {
            continue;
        }
        let Some(rtt_ms) = sample["rtt_ms"].as_f64() else {
            continue;
        };
        if !rtt_ms.is_finite() || !(0.0..=60_000.0).contains(&rtt_ms) {
            continue;
        }
        let measured_at = sample["measured_at"]
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(now);
        statements.push((
            "INSERT OR REPLACE INTO node_latencies(from_node, to_node, rtt_ms, measured_at) VALUES(?1,?2,?3,?4)",
            vec![
                json!(node_id.as_str()),
                json!(to_node.as_str()),
                json!(rtt_ms),
                json!(measured_at),
            ],
        ));
        reported += 1;
    }
    statements.push((
        "DELETE FROM node_latencies WHERE measured_at < ?1",
        vec![json!(now - 24.0 * 3600.0)],
    ));
    state
        .db
        .execute_batch(&statements)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({"ok": true, "reported": reported})))
}

fn health_port(control_url: &str) -> u16 {
    url::Url::parse(control_url.trim())
        .ok()
        .and_then(|url| url.port())
        .unwrap_or(DEFAULT_CONTROL_PORT)
}

/// Node-authenticated discovery for the background latency loop. Only active
/// peers with a valid Tailscale address are returned; no user/owner details,
/// hostnames, paths or logs leave the control plane here.
pub async fn node_peers(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(node_id): Path<String>,
) -> ApiResult<Json<Value>> {
    crate::nodes::check_node_token(&state, &headers, &node_id)?;
    let nodes = crate::nodes::load_nodes_checked(&state)?;
    if !nodes.contains_key(&node_id) {
        return Err(ApiError::not_found("Node is not registered with this mesh."));
    }
    let cutoff = now_secs() - PEER_ACTIVE_WINDOW_SECS;
    let rows = state
        .db
        .query(
            "SELECT id, tailnet_ip, control_url, last_seen FROM mesh_nodes WHERE healthy = 1 AND last_seen >= ?1 AND id != ?2 ORDER BY id",
            &[json!(cutoff), json!(node_id.as_str())],
        )
        .map_err(|e| ApiError::new(503, format!("mesh database unavailable: {e}")))?;
    let mut peers = Vec::new();
    for row in rows {
        let id = row_str(&row, "id");
        if id.is_empty() {
            continue;
        }
        let Some(ip) = crate::resolver::tailscale_ip(&row_str(&row, "tailnet_ip")) else {
            continue;
        };
        let control_url = row_str(&row, "control_url");
        peers.push(json!({
            "id": id,
            "tailnet_ip": ip,
            "health_port": health_port(&control_url),
            "last_seen": row_f64(&row, "last_seen"),
        }));
    }
    Ok(Json(json!({"peers": peers})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_summary_is_median_and_sorted_by_node() {
        let rows = vec![
            ("node-b".to_string(), 30.0, 100.0),
            ("node-a".to_string(), 10.0, 90.0),
            ("node-a".to_string(), 20.0, 110.0),
            ("node-a".to_string(), 60.0, 105.0),
        ];
        let summary = summarize_latency_rows(&rows);
        let keys: Vec<&String> = summary.keys().collect();
        assert_eq!(keys, vec!["node-a", "node-b"]);
        let a = &summary["node-a"];
        assert_eq!(a.median_ms, 20.0);
        assert_eq!(a.min_ms, 10.0);
        assert_eq!(a.max_ms, 60.0);
        assert_eq!(a.samples, 3);
        assert_eq!(a.measured_at, 110.0);
        let b = &summary["node-b"];
        assert_eq!(b.median_ms, 30.0);
        assert_eq!(b.samples, 1);
    }

    #[test]
    fn even_sample_count_averages_middle_values() {
        let rows = vec![
            ("node-a".to_string(), 10.0, 1.0),
            ("node-a".to_string(), 20.0, 2.0),
        ];
        let summary = summarize_latency_rows(&rows);
        assert_eq!(summary["node-a"].median_ms, 15.0);
    }

    #[test]
    fn peer_health_port_uses_control_url_port_or_default() {
        assert_eq!(health_port("http://node-a.tailnet.ts.net:7361"), 7361);
        assert_eq!(health_port("http://node-a.tailnet.ts.net:8080"), 8080);
        assert_eq!(health_port("http://node-a.tailnet.ts.net"), 7361);
        assert_eq!(health_port(""), 7361);
    }

    #[test]
    fn node_entries_order_owner_then_online_then_name() {
        let mut nodes = vec![
            json!({"name": "Zed", "is_owner": false, "online": true}),
            json!({"name": "Amy", "is_owner": false, "online": false}),
            json!({"name": "Bob", "is_owner": true, "online": false}),
        ];
        sort_node_entries(&mut nodes);
        assert_eq!(nodes[0]["name"], "Bob");
        assert_eq!(nodes[1]["name"], "Zed");
        assert_eq!(nodes[2]["name"], "Amy");
    }

    #[test]
    fn stored_position_requires_valid_postal_and_keeps_zip_plus() {
        let desired = json!({
            "map_position": {
                "postal_code": "10001-1234",
                "source": "postal",
                "updated_at": 1234.0,
            }
        });
        let position = parse_stored_position(&desired).expect("valid");
        assert_eq!(position.postal_code, "10001-1234");
        assert_eq!(position.updated_at, Some(1234.0));

        assert!(parse_stored_position(&json!({"map_position": null})).is_none());
        assert!(parse_stored_position(&json!({})).is_none());
        assert!(parse_stored_position(&json!({"map_position": {"lat": 40.0, "lon": -73.0}})).is_none());
        assert!(parse_stored_position(&json!({"map_position": {"postal_code": "laptop"}})).is_none());
    }

    #[test]
    fn haversine_distance_is_in_metres() {
        let one_degree_lat = haversine_m(40.0, -73.0, 41.0, -73.0);
        assert!((one_degree_lat - 111_195.0).abs() < 50.0, "{one_degree_lat}");
        assert!(haversine_m(40.75, -73.99, 40.75, -73.99) < 0.001);
    }

    #[test]
    fn clusters_merge_only_genuinely_close_same_confidence_points() {
        // Two precise points ~30 m apart (same building/home) merge.
        let close = assign_clusters(&[
            (false, 40.75060, -73.99720),
            (false, 40.75087, -73.99720),
        ]);
        assert_eq!(close, vec![vec![0, 1]]);

        // Two nearby places sharing a ZIP+4 (~220 m apart) stay distinct.
        let distinct = assign_clusters(&[
            (false, 40.75060, -73.99720),
            (false, 40.75260, -73.99720),
        ]);
        assert_eq!(distinct, vec![vec![0], vec![1]]);

        // Fallback ZIP centroids for the same ZIP have identical coordinates
        // and therefore merge, while a precise marker at the same spot does
        // not swallow (or get swallowed by) the approximate one.
        let fallback = assign_clusters(&[
            (true, 40.75060, -73.99720),
            (true, 40.75060, -73.99720),
        ]);
        assert_eq!(fallback, vec![vec![0, 1]]);

        let mixed = assign_clusters(&[
            (false, 40.75060, -73.99720),
            (true, 40.75060, -73.99720),
        ]);
        assert_eq!(mixed, vec![vec![0], vec![1]]);
    }

    #[test]
    fn approximate_flag_tracks_geocoded_sources() {
        assert!(source_is_approximate("geocode"));
        assert!(source_is_approximate("postal"));
        assert!(!source_is_approximate("mixed"));
    }

    #[test]
    fn cluster_group_aggregates_latency_and_shared_zip() {
        let mk = |id: &str, name: &str, lat: f64, lon: f64, latency: Option<f64>| LocatedNode {
            node: json!({
                "id": id,
                "name": name,
                "is_owner": true,
                "online": true,
                "location": "10001",
                "latency_ms": latency,
            }),
            position: MapPosition {
                lat,
                lon,
                source: "postal".to_string(),
                accuracy_m: None,
                updated_at: Some(50.0),
                postal_code: Some("10001".to_string()),
            },
            approximate: true,
            label: "10001".to_string(),
            zip: Some("10001".to_string()),
            place_name: String::new(),
            tag: "10001".to_string(),
        };
        let a = mk("node-a", "A", 40.75060, -73.99720, Some(10.0));
        let b = mk("node-b", "B", 40.75070, -73.99720, Some(20.0));
        let group = build_location_group(&[&a, &b]);
        assert_eq!(group["node_count"], 2);
        assert_eq!(group["zip"], "10001");
        assert_eq!(group["label"], "10001");
        assert_eq!(group["source"], "postal");
        assert_eq!(group["approximate"], true);
        assert_eq!(group["latency_ms"], 15.0);
        assert_eq!(group["key"], "at:node-a+2");

        // Different ZIP labels at the same spot keep a generic label.
        let mut c = mk("node-c", "C", 40.75065, -73.99720, None);
        c.zip = Some("10002".to_string());
        c.label = "10002".to_string();
        let mixed_group = build_location_group(&[&a, &c]);
        assert!(mixed_group["zip"].is_null());
        assert_eq!(mixed_group["label"], "10001");
    }
}
