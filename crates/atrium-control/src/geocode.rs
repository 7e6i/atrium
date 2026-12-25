//! ZIP / postal-code normalization and OpenStreetMap geocoding for the Map page.
//!
//! Node location values are expected to be postal codes (`10001`,
//! `10001-1234`, optionally `10001, US`). ZIP+4 US codes normalize to the
//! five-digit ZIP for grouping and geocoding. Generic legacy tags such as
//! `laptop`, `server` and `default` are preserved when saving but reported as
//! unlocated on the map. Map positions use the same postal geocoder and retain
//! a US ZIP+4 suffix.
//!
//! Postal codes are geocoded through OpenStreetMap Nominatim with a
//! persistent cache in rqlite settings and a conservative global rate limit.

use crate::db::{now_secs, set_setting_json, setting_json};
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Nominatim usage policy asks for at most one request per second.
const NOMINATIM_MIN_INTERVAL: Duration = Duration::from_millis(1_100);
const MAX_GEOCODE_PER_REQUEST: usize = 8;
const MAX_GEOCODE_TIME: Duration = Duration::from_secs(12);
const CACHE_KEY: &str = "geocode_cache";
const LOCATED_TTL_SECS: f64 = 30.0 * 24.0 * 3600.0;
const NOT_FOUND_TTL_SECS: f64 = 24.0 * 3600.0;
const ERROR_TTL_SECS: f64 = 300.0;
const DEFAULT_NOMINATIM_URL: &str = "https://nominatim.openstreetmap.org/search";
const USER_AGENT: &str = "Atrium/0.1 (+https://github.com/7e6i/atrium; mesh map geocoding)";

static GEOCODE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static LAST_NOMINATIM_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);

fn geocode_lock() -> &'static tokio::sync::Mutex<()> {
    GEOCODE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Canonical cache/grouping key for a location value.
pub fn normalize_tag(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Parse a US ZIP5 or ZIP+4, returning `(five_digit_zip, plus_four)`.
fn us_zip_parts(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if !trimmed.is_ascii() {
        return None;
    }
    if trimmed.len() == 5 && trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Some((trimmed.to_string(), None));
    }
    if trimmed.len() == 10
        && trimmed.as_bytes().get(5) == Some(&b'-')
        && trimmed[..5].chars().all(|c| c.is_ascii_digit())
        && trimmed[6..].chars().all(|c| c.is_ascii_digit())
    {
        return Some((trimmed[..5].to_string(), Some(trimmed[6..].to_string())));
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 2
        && parts[0].len() == 5
        && parts[1].len() == 4
        && parts
            .iter()
            .all(|part| part.chars().all(|c| c.is_ascii_digit()))
    {
        return Some((parts[0].to_string(), Some(parts[1].to_string())));
    }
    None
}

fn us_zip_base(raw: &str) -> Option<String> {
    us_zip_parts(raw).and_then(|(base, plus)| plus.map(|_| base))
}

fn format_alphanumeric_postal(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    // Canadian postal code (K1A 0B1).
    if chars.len() == 6
        && chars[0].is_ascii_alphabetic()
        && chars[1].is_ascii_digit()
        && chars[2].is_ascii_alphabetic()
        && chars[3].is_ascii_digit()
        && chars[4].is_ascii_alphabetic()
        && chars[5].is_ascii_digit()
    {
        return format!(
            "{}{}{} {}{}{}",
            chars[0], chars[1], chars[2], chars[3], chars[4], chars[5]
        );
    }
    // Dutch postal code (1011 AB).
    if chars.len() == 6
        && chars[..4].iter().all(|c| c.is_ascii_digit())
        && chars[4].is_ascii_alphabetic()
        && chars[5].is_ascii_alphabetic()
    {
        return format!(
            "{}{}{}{} {}{}",
            chars[0], chars[1], chars[2], chars[3], chars[4], chars[5]
        );
    }
    // UK-style codes (SW1A 1AA, M1 1AE): space before the final three chars.
    if chars.len() >= 5 && chars[chars.len() - 3].is_ascii_digit() {
        let split = chars.len() - 3;
        let left: String = chars[..split].iter().collect();
        let right: String = chars[split..].iter().collect();
        return format!("{left} {right}");
    }
    code.to_string()
}

/// Recognize and canonicalize ZIP / postal codes. Returns `None` for
/// free-form legacy tags, place names and invalid values.
///
/// Supported examples:
/// - `10001`, `10001-1234`, `10001 1234`, `10001, US` -> `10001`
/// - `K1A0B1` -> `K1A 0B1`
/// - `SW1A1AA` -> `SW1A 1AA`
/// - `1011AB` -> `1011 AB`
/// - country-qualified non-US codes such as `10115, DE` keep the qualifier.
pub fn normalize_postal_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    let parts: Vec<&str> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let code_part = parts[0];
    let country = if parts.len() == 2 {
        let country = parts[1].to_ascii_uppercase();
        if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        Some(country)
    } else {
        None
    };

    let code_no_space: String = code_part
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    if let Some(base) = us_zip_base(code_part).or_else(|| us_zip_base(&code_no_space)) {
        if country.as_deref().map(|c| c == "US").unwrap_or(true) {
            return Some(base);
        }
        return None;
    }

    let compact: String = code_part
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .collect();
    if compact.is_empty() || !compact.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let upper = compact.to_ascii_uppercase();
    if upper.chars().all(|c| c.is_ascii_digit()) {
        if !(3..=6).contains(&upper.len()) {
            return None;
        }
        if let Some(country) = country {
            if country == "US" {
                return if upper.len() == 5 { Some(upper) } else { None };
            }
            return Some(format!("{upper}, {country}"));
        }
        return Some(upper);
    }

    if country.as_deref() == Some("US") {
        return None;
    }
    if !(5..=8).contains(&upper.len()) {
        return None;
    }
    let digits = upper.chars().filter(|c| c.is_ascii_digit()).count();
    let letters = upper.chars().filter(|c| c.is_ascii_alphabetic()).count();
    if digits < 2 || letters < 1 {
        return None;
    }
    let mut letter_run = 0usize;
    for ch in upper.chars() {
        if ch.is_ascii_alphabetic() {
            letter_run += 1;
            if letter_run >= 3 {
                return None;
            }
        } else {
            letter_run = 0;
        }
    }
    let formatted = format_alphanumeric_postal(&upper);
    if let Some(country) = country {
        return Some(format!("{formatted}, {country}"));
    }
    Some(formatted)
}

/// Canonicalize a map-position postal code while keeping a US ZIP+4 suffix
/// (`10001-1234`). Falls back to the shared global postal-code normalizer.
pub fn normalize_map_postal_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    let parts: Vec<&str> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 2 {
        return None;
    }
    let country = if parts.len() == 2 {
        let country = parts[1].to_ascii_uppercase();
        if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        Some(country)
    } else {
        None
    };
    let code_part = parts[0];
    let no_space: String = code_part
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    if country.as_deref().map(|c| c == "US").unwrap_or(true) {
        if let Some((base, plus)) = us_zip_parts(code_part).or_else(|| us_zip_parts(&no_space)) {
            return Some(match plus {
                Some(extra) => format!("{base}-{extra}"),
                None => base,
            });
        }
    }
    normalize_postal_code(raw)
}

/// Normalize a stored location value when saving or reading it: recognized ZIP
/// codes become canonical, while legacy/free-form values are preserved.
pub fn canonical_location(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "default".to_string();
    }
    normalize_postal_code(trimmed).unwrap_or_else(|| trimmed.to_string())
}

/// True for legacy role/device labels that are not postal codes.
pub fn is_generic_tag(normalized: &str) -> bool {
    let tag = normalized.trim().trim_end_matches('.');
    matches!(
        tag,
        "default"
            | "unknown"
            | "none"
            | "local"
            | "laptop"
            | "desktop"
            | "server"
            | "phone"
            | "mobile"
            | "tablet"
            | "workstation"
            | "home"
            | "office"
            | "house"
            | "node"
            | "test"
            | "dev"
    ) || tag.starts_with("loc-")
        || tag.starts_with("loc_")
        || tag.starts_with("location-")
        || tag.starts_with("location_")
        || tag.starts_with("hidden-node-")
}


#[derive(Clone, Debug)]
pub struct GeoHit {
    pub lat: f64,
    pub lon: f64,
    pub display_name: String,
}

/// Parse the small subset of a Nominatim search response we use.
pub fn parse_nominatim_results(value: &Value) -> Option<GeoHit> {
    let first = value.as_array()?.first()?;
    let lat = first
        .get("lat")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .or_else(|| first.get("lat").and_then(|v| v.as_f64()))?;
    let lon = first
        .get("lon")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .or_else(|| first.get("lon").and_then(|v| v.as_f64()))?;
    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
    {
        return None;
    }
    let display_name = first
        .get("display_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    Some(GeoHit {
        lat,
        lon,
        display_name,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CacheEntry {
    /// `located`, `not_found` or `error`.
    status: String,
    #[serde(default)]
    lat: Option<f64>,
    #[serde(default)]
    lon: Option<f64>,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    checked_at: f64,
}

impl CacheEntry {
    fn fresh(&self, now: f64) -> bool {
        let ttl = match self.status.as_str() {
            "located" => LOCATED_TTL_SECS,
            "not_found" => NOT_FOUND_TTL_SECS,
            _ => ERROR_TTL_SECS,
        };
        now - self.checked_at < ttl
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedLocation {
    /// `located`, `unlocated` or `pending`.
    pub status: String,
    pub reason: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub display_name: String,
    /// Always `nominatim` for located postal codes.
    pub source: String,
}

impl ResolvedLocation {
    fn unlocated(reason: &str) -> Self {
        Self {
            status: "unlocated".into(),
            reason: reason.into(),
            lat: None,
            lon: None,
            display_name: String::new(),
            source: String::new(),
        }
    }
}

fn cache_from_entry(key: &str, entry: &CacheEntry) -> ResolvedLocation {
    match entry.status.as_str() {
        "located" => ResolvedLocation {
            status: "located".into(),
            reason: String::new(),
            lat: entry.lat,
            lon: entry.lon,
            display_name: if entry.display_name.is_empty() {
                key.to_string()
            } else {
                entry.display_name.clone()
            },
            source: "nominatim".into(),
        },
        "not_found" => ResolvedLocation::unlocated(&if entry.reason.is_empty() {
            "ZIP/postal code not found in OpenStreetMap".to_string()
        } else {
            entry.reason.clone()
        }),
        _ => ResolvedLocation::unlocated(&if entry.reason.is_empty() {
            "geocoding unavailable".to_string()
        } else {
            entry.reason.clone()
        }),
    }
}

fn nominatim_url() -> String {
    std::env::var("ATRIUM_NOMINATIM_URL")
        .ok()
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| DEFAULT_NOMINATIM_URL.to_string())
}

async fn rate_limit_nominatim() {
    let wait = {
        let guard = LAST_NOMINATIM_REQUEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .map(|last| NOMINATIM_MIN_INTERVAL.saturating_sub(last.elapsed()))
            .unwrap_or(Duration::ZERO)
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    let mut guard = LAST_NOMINATIM_REQUEST
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some(Instant::now());
}

/// Resolve a postal code through Nominatim. `Ok(None)` means the service
/// answered with no match; `Err` means the lookup itself failed.
async fn fetch_nominatim(
    client: &reqwest::Client,
    query: &str,
) -> Result<Option<GeoHit>, String> {
    rate_limit_nominatim().await;
    let resp = client
        .get(nominatim_url())
        .query(&[
            ("q", query),
            ("format", "jsonv2"),
            ("limit", "1"),
            ("addressdetails", "0"),
        ])
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("geocoding request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("geocoding service returned {}", resp.status()));
    }
    let value: Value = resp
        .json()
        .await
        .map_err(|e| format!("geocoding response was not JSON: {e}"))?;
    Ok(parse_nominatim_results(&value))
}

fn load_cache(state: &AppState) -> BTreeMap<String, CacheEntry> {
    setting_json(&state.db, CACHE_KEY)
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_value::<BTreeMap<String, CacheEntry>>(value).ok())
        .unwrap_or_default()
}

fn save_cache(state: &AppState, cache: &BTreeMap<String, CacheEntry>) {
    if let Ok(value) = serde_json::to_value(cache) {
        let _ = set_setting_json(&state.db, CACHE_KEY, &value);
    }
}

/// Resolve a set of node location values. Results are keyed by
/// [`normalize_tag`] of the canonical location. Network lookups are cached and
/// bounded per request so a page poll cannot hammer Nominatim or stall on many
/// uncached postal codes.
pub async fn resolve_tags(
    state: &AppState,
    tags: &[String],
) -> BTreeMap<String, ResolvedLocation> {
    resolve_codes(state, tags, false).await
}

/// Resolve owner-supplied map-position postal codes. ZIP+4 codes preserve the
/// full suffix (for distinct markers) and fall back to the 5-digit ZIP if
/// Nominatim has no exact entry for the full code.
pub async fn resolve_postal_codes(
    state: &AppState,
    codes: &[String],
) -> BTreeMap<String, ResolvedLocation> {
    resolve_codes(state, codes, true).await
}

async fn resolve_codes(
    state: &AppState,
    tags: &[String],
    preserve_zip_plus: bool,
) -> BTreeMap<String, ResolvedLocation> {
    let distinct: BTreeSet<String> = tags
        .iter()
        .map(|tag| {
            if preserve_zip_plus {
                normalize_map_postal_code(tag).unwrap_or_else(|| tag.trim().to_string())
            } else {
                canonical_location(tag)
            }
        })
        .filter(|tag| !tag.is_empty())
        .collect();
    let mut out = BTreeMap::new();
    if distinct.is_empty() {
        return out;
    }

    let _guard = geocode_lock().lock().await;
    let now = now_secs();
    let request_started = Instant::now();
    let mut cache = load_cache(state);
    let mut dirty = false;
    let mut network_attempts = 0usize;

    for canonical in distinct {
        let key = normalize_tag(&canonical);
        let zip = if preserve_zip_plus {
            normalize_map_postal_code(&canonical)
        } else {
            normalize_postal_code(&canonical)
        };
        let Some(zip) = zip else {
            let reason = if is_generic_tag(&key) {
                "legacy location tag; add a ZIP or postal code, or set a map position"
            } else {
                "not a ZIP or postal code; set a map position or use a postal code"
            };
            out.insert(key, ResolvedLocation::unlocated(reason));
            continue;
        };

        if let Some(entry) = cache.get(&key) {
            if entry.fresh(now) {
                out.insert(key.clone(), cache_from_entry(&zip, entry));
                continue;
            }
        }
        if network_attempts >= MAX_GEOCODE_PER_REQUEST
            || request_started.elapsed() >= MAX_GEOCODE_TIME
        {
            out.insert(
                key,
                ResolvedLocation {
                    status: "pending".into(),
                    reason: "waiting for geocoder".into(),
                    lat: None,
                    lon: None,
                    display_name: String::new(),
                    source: String::new(),
                },
            );
            continue;
        }
        network_attempts += 1;
        let mut lookup = fetch_nominatim(&state.client, &zip).await;
        if matches!(lookup, Ok(None)) && preserve_zip_plus {
            if let Some(base) = us_zip_base(&zip) {
                if base != zip && request_started.elapsed() < MAX_GEOCODE_TIME {
                    lookup = fetch_nominatim(&state.client, &base).await;
                }
            }
        }
        let entry = match lookup {
            Ok(Some(hit)) => CacheEntry {
                status: "located".into(),
                lat: Some(hit.lat),
                lon: Some(hit.lon),
                display_name: if hit.display_name.is_empty() {
                    zip.clone()
                } else {
                    hit.display_name
                },
                reason: String::new(),
                checked_at: now,
            },
            Ok(None) => CacheEntry {
                status: "not_found".into(),
                lat: None,
                lon: None,
                display_name: String::new(),
                reason: "ZIP/postal code not found in OpenStreetMap".into(),
                checked_at: now,
            },
            Err(err) => CacheEntry {
                status: "error".into(),
                lat: None,
                lon: None,
                display_name: String::new(),
                reason: err,
                checked_at: now,
            },
        };
        dirty = true;
        out.insert(key.clone(), cache_from_entry(&zip, &entry));
        cache.insert(key, entry);
    }
    if dirty {
        save_cache(state, &cache);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_us_zip_and_common_postal_formats() {
        assert_eq!(normalize_postal_code("10001").as_deref(), Some("10001"));
        assert_eq!(normalize_postal_code("10001-1234").as_deref(), Some("10001"));
        assert_eq!(normalize_postal_code("10001 1234").as_deref(), Some("10001"));
        assert_eq!(normalize_postal_code("10001 - 1234").as_deref(), Some("10001"));
        assert_eq!(normalize_postal_code("10001, US").as_deref(), Some("10001"));
        assert_eq!(normalize_postal_code("10001, us").as_deref(), Some("10001"));
        assert_eq!(normalize_postal_code("10115, DE").as_deref(), Some("10115, DE"));
        assert_eq!(normalize_postal_code("k1a0b1").as_deref(), Some("K1A 0B1"));
        assert_eq!(normalize_postal_code("SW1A1AA").as_deref(), Some("SW1A 1AA"));
        assert_eq!(normalize_postal_code("1011AB").as_deref(), Some("1011 AB"));
        assert_eq!(normalize_postal_code("1234").as_deref(), Some("1234"));
    }

    #[test]
    fn rejects_freeform_legacy_tags_and_invalid_postal_codes() {
        for invalid in [
            "",
            "laptop",
            "server",
            "default",
            "home",
            "Berlin, Germany",
            "loc-1",
            "1234567",
            "10001, USA",
            "10001-123",
            "10001-1234, DE",
            "12",
            "ABCDEF",
            "server12",
            "node12",
        ] {
            assert_eq!(normalize_postal_code(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn canonical_location_preserves_legacy_values_but_normalizes_zips() {
        assert_eq!(canonical_location("10001-1234"), "10001");
        assert_eq!(canonical_location(" 10001, US "), "10001");
        assert_eq!(canonical_location("k1a0b1"), "K1A 0B1");
        assert_eq!(canonical_location("laptop"), "laptop");
        assert_eq!(canonical_location("server"), "server");
        assert_eq!(canonical_location("default"), "default");
        assert_eq!(canonical_location("   "), "default");
        assert_eq!(canonical_location("loc-a"), "loc-a");
    }

    #[test]
    fn normalizes_map_position_zips_and_keeps_zip_plus() {
        assert_eq!(normalize_map_postal_code("10001").as_deref(), Some("10001"));
        assert_eq!(
            normalize_map_postal_code("10001-1234").as_deref(),
            Some("10001-1234")
        );
        assert_eq!(
            normalize_map_postal_code("10001 1234").as_deref(),
            Some("10001-1234")
        );
        assert_eq!(
            normalize_map_postal_code("10001-1234, US").as_deref(),
            Some("10001-1234")
        );
        assert_eq!(normalize_map_postal_code("k1a0b1").as_deref(), Some("K1A 0B1"));
        for invalid in ["", "laptop", "10001-123", "10001-1234, DE", "40.7, -73.9"] {
            assert_eq!(normalize_map_postal_code(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn classifies_generic_tags() {
        for tag in ["default", "Laptop", " server ", "home", "loc-a", "unknown"] {
            let key = normalize_tag(tag);
            assert!(is_generic_tag(&key), "{tag:?}");
        }
        assert!(!is_generic_tag(&normalize_tag("10001")));
        assert_eq!(normalize_tag("  10001 "), "10001");
    }

    #[test]
    fn parses_nominatim_search_response() {
        let value = json!([
            {"lat": "40.7506381", "lon": "-73.9971364", "display_name": "New York, United States"}
        ]);
        let hit = parse_nominatim_results(&value).expect("hit");
        assert_eq!(hit.lat, 40.7506381);
        assert_eq!(hit.lon, -73.9971364);
        assert_eq!(hit.display_name, "New York, United States");
        assert!(parse_nominatim_results(&json!([])).is_none());
        assert!(parse_nominatim_results(&json!([{"lat": "x", "lon": "y"}])).is_none());
        assert!(parse_nominatim_results(&json!([{"lat": "91", "lon": "0"}])).is_none());
    }

    #[test]
    fn cache_entries_expire_by_status() {
        let now = 1_000_000.0;
        let located = CacheEntry {
            status: "located".into(),
            lat: Some(1.0),
            lon: Some(2.0),
            display_name: "Somewhere".into(),
            reason: String::new(),
            checked_at: now - 100.0,
        };
        assert!(located.fresh(now));
        let missing = CacheEntry {
            status: "not_found".into(),
            checked_at: now - (NOT_FOUND_TTL_SECS + 1.0),
            ..located.clone()
        };
        assert!(!missing.fresh(now));
    }
}
