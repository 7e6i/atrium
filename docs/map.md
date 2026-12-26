# Map page, 3D globe, map positions and node latency monitoring

The client portal **Map** page (`/map`) shows a 3D globe with the mesh's nodes, their
rough position, and how reachable they are from each other. It is a normal
authenticated page in the navbar between Atrium and Map.

## Location / failure domain vs. map position

Two separate values are stored on each node's desired config:

- **`location` (Location / failure domain)** — a stable, human/admin-managed
  label used for replica placement and failure-domain grouping, usually a ZIP
  or postal code (`10001`). Owners edit it as **Location / failure domain** on
  the Mesh page. It does not move when a laptop travels.
- **`map_position` (Map position)** — the optional, owner-managed ZIP code
  where the node's marker is drawn on the Map page. It may differ from the
  location label and can be updated when a laptop moves. It accepts validated
  ZIP codes (`10001`) and ZIP+4 codes (`10001-1234`) — the additional four-digit
  suffix is preserved as part of the position. Lat/lon entry and browser
  geolocation are not supported.

```json
"map_position": {
  "postal_code": "10001-1234",
  "source": "postal",
  "updated_at": 1798140482.8
}
```

- `postal_code` must be a valid ZIP/postal code; US ZIP+4 values are stored as
  `10001-1234`. Invalid values are rejected with `422`, so a typo never
  silently places a node somewhere else.
- `source` is `postal` for an explicit map position. The old `manual`/`browser`/
  `ip` coordinate sources are removed.
- `updated_at` is stamped by the control plane when the position is set or
  changed; re-saving an unchanged position keeps its original timestamp.
- `map_position: null` clears an explicit position. Omitting the field from a
  `PUT /api/nodes/:id` keeps the stored position.
- The node agent round-trips `map_position` in its local config struct but
  cannot change it: `POST /api/nodes/:id/desired` (node-token authenticated)
  always preserves the control plane's stored value, and re-registration keeps
  the existing desired config.
- Only the node's **owner** can set or clear the map position, through the same
  owner-only `PUT /api/nodes/:id` path as other node settings (`require_node_owner`).
  Administrators do not get a special override for another user's node.

### Node edit UI

The **Edit node settings** modal has two distinct controls:

- **Location / failure domain** — ZIP/postal code (or legacy label) used for
  placement and grouping.
- **Map position ZIP** — a single validated ZIP or ZIP+4 field (with
  `Clear map position` and datalist suggestions), plus the current source and
  updated time. No latitude/longitude fields or browser geolocation button are
  shown.

## Map page: precedence, markers and clustering

`GET /api/map` builds markers per node:

1. **Explicit map position** — the stored ZIP / ZIP+4 is geocoded through
   Nominatim. Markers carry `source: "postal"` and `approximate: true`. A node
   with an explicit map position is always shown, even if its `location` label
   is a legacy value such as `laptop` or `default`.
2. **Fallback geocoding** — only when no explicit map position exists, the
   location label (ZIP/postal code) is resolved through Nominatim. Fallback
   markers carry `source: "geocode"` and `approximate: true`.
3. **Unlocated** — nodes with neither an explicit position nor a resolvable
   location stay in the side panel's **Unlocated nodes** list with a reason.

Markers are clustered by proximity, not by ZIP:

- Points merge into one count bubble when they are within **60 m**
  (`cluster_radius_m`) of the cluster anchor and have the same source/confidence.
  Fallback nodes for the same ZIP resolve to the same centroid and merge
  naturally.
- Approximate markers use a dashed pin with a `≈` badge, an `≈ approx` pill and
  `(approximate)` in the sidebar, plus `approximate: true` on the JSON entry.
  Popups show the postal source and node latency.
- Markers keep the zoom/pan of the globe across 15 s polls unless the set of
  marker keys changes; a moving node simply slides to its new point. Clicking a
  marker opens its popup; clicking a sidebar entry flies to it and opens the
  popup. Latency pills/medians are unchanged.

ZIP / postal normalization is shared by the backend and `postal.ts` in the
the client UI:

- Location `10001` -> `10001`
- Location `10001-1234`, `10001 1234`, `10001 - 1234` -> `10001`
- Location `10001, US` / `10001, us` -> `10001`
- Map position `10001-1234` / `10001 1234` -> `10001-1234` (ZIP+4 preserved)
- `K1A0B1` -> `K1A 0B1`, `SW1A1AA` -> `SW1A 1AA`, `1011AB` -> `1011 AB`
- country-qualified non-US codes such as `10115, DE` keep the qualifier

Legacy values such as `laptop`, `server` and `default` remain valid stored
location values and never crash; they appear as unlocated unless a map position
ZIP is set. The node edit form shows a validation hint for non-ZIP values and
offers datalist suggestions from ZIP codes already used on the mesh.

## 3D globe renderer

The map panel uses **MapLibre GL JS** (`maplibre-gl`, v5) with its native
`globe` projection and OpenStreetMap raster tiles
(`https://tile.openstreetmap.org/{z}/{x}/{y}.png`). Alternatives considered:

- `globe.gl`/`three-globe` can render a textured globe but needs custom globe
  texture/tile handling, HTML marker overlays and popup wiring; it pulls in
  Three.js and is a larger, more bespoke bundle.
- CesiumJS has a full 3D globe and imagery stack, but is multi-megabyte with
  separate static worker/assets and typically an ion token, which is heavy for
  the client single-page UI.

MapLibre provides true 3D globe projection with proportional distances while
rotating/panning, smooth zoom-in, custom HTML markers, popups, attribution and
OpenStreetMap raster tiles with no API token, and builds cleanly with Vite
(one CSS + JS import). Requirements and limits:

- The browser needs **WebGL** for MapLibre GL JS. Initialization tries several
  context-attribute profiles (default/low-power, then WebGL1) because Firefox
  GPU/driver states can reject MapLibre's default high-performance context. If
  all WebGL attempts fail, the page shows a **2D Leaflet/OpenStreetMap fallback**
  using the same markers, popups, and data (with a small notice), rather than a
  blank map or a fatal error.
- Tiles come from `tile.openstreetmap.org`; the browser needs outbound HTTPS to
  that host. OpenStreetMap attribution is shown via MapLibre's
  `AttributionControl` (compact, bottom-right) plus the sidebar note.
- **Zoom is clamped.** `minZoom` is computed from the panel's smaller dimension
  so the user can zoom out to a whole-globe view that fills the panel, and no
  further (`computeMinZoom`, roughly zoom 1.1–1.6 depending on panel size);
  `maxZoom` is 16. The minimum is recomputed on resize and the current zoom is
  raised if needed, so the globe never shrinks to an unusable dot.
- Pitch/tilt is disabled (`maxPitch: 0`) so the globe stays upright; dragging
  rotates/pans around the globe and right-drag/touch rotates the bearing. Double
  click, scroll wheel and pinch zoom work; MapLibre's navigation and compact
  attribution controls are shown in the corners.
- **Bundle-size implications:** MapLibre GL JS adds roughly 930 KB minified /
  ~250 KB gzipped of JavaScript plus ~55 KB minified (~3.7 KB gzipped) of CSS.
  The client UI bundle grows from ~341 KB min / ~108 KB gz to ~1.27 MB min /
  ~356 KB gz. Vite warns about chunks over 500 kB; this is expected for a
  WebGL renderer and could later be split with a dynamic import if the Map page
  is lazy-loaded.

## Map-position strategy and limitations

The node itself generally cannot know its physical location:

- LAN and Tailscale addresses (`100.x.y.z`, `192.168.x.y`, etc.) are assigned
  independently of geography and are not geolocatable. The Tailscale IP is a
  random identity address, not a location hint.
- Public egress IP geolocation is often wrong (VPNs, CGNAT, ISP hubs, cloud
  egress), can be off by hundreds of kilometres, and changes unexpectedly.

Therefore the reliable path is an **explicit map-position ZIP**: edit it on the
device and save (the Map page moves the marker on the next poll) without
touching the stable location / failure domain label. ZIP+4 is accepted for an
additional specifying suffix. IP geolocation and browser geolocation are not
used, and no coordinates are derived from node IPs by the control plane.

## Data and privacy

`GET /api/map` requires a signed-in session and builds its node list through
the same owner/redaction path as `GET /api/nodes`:

- The viewer's own nodes keep their name, id, location label and independent
  `map_position` ZIP.
- Other users' nodes are shown as `Node N` with a synthetic `hidden-node-N`
  id. Their hostnames, storage paths, volume names, logs, errors, real node ids
  and **independent map-position ZIP** are never included: `map_position` is
  redacted to `null` for other viewers, administrators included. The Map page
  then falls back to geocoding their location/ZIP, which is the same granularity
  already exposed by the location label. Marker cluster keys use the
  already-redacted display id, never the real id.
- For other nodes the map never reveals `has_map_position` or source.

Explicit map-position ZIPs and fallback location ZIPs share the same geocoding
cache; ZIP+4 lookups try the full code first and fall back to the five-digit
ZIP centroid when Nominatim has no exact entry.

## Geocoding and caching

ZIP codes are geocoded through OpenStreetMap Nominatim
(`GET /search?q=<zip>&format=jsonv2&limit=1`). The request sends a descriptive
`User-Agent`, uses a 5 second timeout, and is rate limited to at most one
request per 1.1 seconds across the process.

- Distinct normalized ZIP codes are deduplicated across location and map
  position lookups.
- Successful/failed lookups are cached in the rqlite `settings` table under
  `geocode_cache` (30 days for hits, 24 hours for not found, 5 minutes for
  errors).
- A single map request performs at most eight uncached lookups within a
  roughly 12 second budget; any remainder is reported as pending and filled in
  on the next page poll.
- Invalid or unresolved locations appear in the compact **Unlocated nodes**
  panel with a reason instead of guessing a point.
- `ATRIUM_NOMINATIM_URL` can override the Nominatim endpoint for a private
  mirror or local testing. Tests use seeded cache entries so they never depend
  on the internet.

## Background latency probes

Each node runs a background latency loop in its node agent:

1. Every ~30 seconds (after a 5 second startup delay) it calls the
   node-authenticated `GET /api/nodes/:id/peers` endpoint. That endpoint returns
   only active mesh peers (`healthy = 1`, recent heartbeat) that have a valid
   Tailscale address, with their control health port (`control_url` port or
   default `7361`). No hostnames, paths or logs are returned.
2. It sends a short-timeout (`2s`) `GET http://<tailnet_ip>:<port>/api/health`
   to each peer, concurrently, capped at 32 peers per cycle. Peers that are
   offline, unresolvable or unhealthy are omitted.
3. Successful RTT samples are posted to the node-authenticated
   `POST /api/nodes/:id/latency` endpoint. The report replaces that reporter's
   previous samples, so a peer that goes offline ages out immediately; old rows
   are also pruned. Samples are stored in the rqlite `node_latencies` table.
4. `GET /api/map` aggregates fresh samples (last 120 seconds) per target node
   into median/min/max/sample-count and a measurement timestamp. Each marker
   shows the median of its nodes' medians, and each node row shows its own
   latency pill.

Limitations: the probe assumes the peer's control plane listens on its tailnet
interface (the standard full-node install on port 7361); a node behind a
different port or unreachable health endpoint simply has no latency sample.
Latency is per-node (not a full link matrix or routed path measurement).
Nominatim matching for a bare postal code can be ambiguous across countries;
use the optional `, XX` country qualifier when needed.

## Tests

- `crates/atrium-control/src/geocode.rs`: ZIP/postal normalization (including
  map-position ZIP+4 preservation), legacy preservation, Nominatim response
  parsing and cache expiry.
- `crates/atrium-control/src/nodes.rs`: map-position ZIP/ZIP+4 validation,
  rejection of coordinate objects, timestamp-preserving equality, separation
  from `location`, and redaction of other nodes' positions.
- `crates/atrium-control/src/map.rs`: median latency ordering, sample
  aggregation, peer health port derivation, node ordering, stored-position
  parsing, haversine distance, proximity clustering and cluster aggregation.
- `crates/atrium-control/src/tests.rs`: `/api/map` grouping, normalization,
  latency reporting, peer discovery, explicit map-position ZIPs vs location
  fallback, movement updates, re-registration/agent-push preservation,
  owner-only permission checks, and redaction from other users.
- `crates/atrium-node/src/latency.rs`: peer parsing and probing a local
  health endpoint while omitting a closed port.
- Frontend: `local-app/web/src/mapPosition.test.ts` (Node test runner) covers
  ZIP/ZIP+4 validation, formatting and source labels; `npm run typecheck`,
  `npm test` and `npm run build` in `local-app/web`.
