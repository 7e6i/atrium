<script setup lang="ts">
import { onMounted, onUnmounted, ref } from 'vue'
import maplibregl, { type WebGLContextAttributesWithType } from 'maplibre-gl'
import 'maplibre-gl/dist/maplibre-gl.css'
import L from 'leaflet'
import 'leaflet/dist/leaflet.css'
import { api } from '../api'
import { describeMapSource } from '../mapPosition'

const mapEl = ref<HTMLElement | null>(null)
const data = ref<any>({ locations: [], unlocated: [] })
const loading = ref(true)
const error = ref('')
const mapError = ref('')
const mapNotice = ref('')

let map: maplibregl.Map | null = null
let mapReady = false
let leafletMap: L.Map | null = null
let leafletReady = false
let mapMode: 'globe' | 'leaflet' | 'none' = 'globe'
let pollTimer: ReturnType<typeof setInterval> | null = null
let resizeObserver: ResizeObserver | null = null
let lastFitKey = ''
let lastLeafletFitKey = ''
let openPopupKey: string | null = null
let openLeafletPopupKey: string | null = null
const markerEntries = new Map<string, { marker: maplibregl.Marker; signature: string }>()
const leafletMarkerEntries = new Map<string, { marker: L.Marker; signature: string }>()

// Whole-globe overview is the zoom-out limit; never let the user zoom out into
// an empty view or a tiny dot. The exact minimum is derived from the panel
// size so the globe always fills the panel when fully zoomed out.
const MAX_ZOOM = 16
const SINGLE_MARKER_ZOOM = 5
const FIT_MAX_ZOOM = 7

const locations = () => (data.value?.locations || []) as any[]
const unlocated = () => (data.value?.unlocated || []) as any[]

function formatLatency(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(Number(ms))) return 'No sample'
  const value = Number(ms)
  if (value < 10) return `${value.toFixed(1)} ms`
  return `${Math.round(value)} ms`
}

function latencyTone(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(Number(ms))) return 'neutral'
  if (Number(ms) <= 60) return 'good'
  if (Number(ms) <= 150) return 'warn'
  return 'bad'
}

function latencyClass(ms: number | null | undefined): string {
  return ms == null ? '' : latencyTone(ms)
}

function latencyTitle(node: any): string {
  if (node.latency_ms == null) return 'No recent latency sample reported for this node'
  const parts = [
    `Median ${formatLatency(node.latency_ms)} from ${node.latency_samples ?? 0} probe(s)`,
  ]
  if (node.latency_min_ms != null && node.latency_max_ms != null) {
    parts.push(
      `range ${formatLatency(node.latency_min_ms)}–${formatLatency(node.latency_max_ms)}`,
    )
  }
  if (node.latency_measured_at) {
    parts.push(
      `measured ${new Date(Number(node.latency_measured_at) * 1000).toLocaleString()}`,
    )
  }
  return parts.join(' · ')
}

function markerLabel(location: any): string {
  const count = Number(location.node_count || 0)
  const name = String(location.zip || location.label || 'Location')
  const approx = location.approximate ? ' (approximate)' : ''
  return `${name}${approx} · ${count} node(s)`
}

function markerElement(location: any): HTMLElement {
  const hasOwn = (location.nodes || []).some((node: any) => node.is_owner)
  const online = Number(location.online_count || 0) > 0
  const tone = online ? latencyTone(location.latency_ms) : 'offline'
  const count = Number(location.node_count || 0)
  const el = document.createElement('div')
  el.className = `mesh-map-marker ${tone}${hasOwn ? ' own' : ''}${
    location.approximate ? ' approx' : ''
  }`
  el.title = markerLabel(location)
  el.textContent = String(count)
  if (location.approximate) {
    const badge = document.createElement('span')
    badge.className = 'mesh-map-approx-badge'
    badge.textContent = '≈'
    badge.title = 'Approximate position (geocoded fallback or low-confidence source)'
    el.appendChild(badge)
  }
  return el
}

function popupElement(location: any): HTMLElement {
  const root = document.createElement('div')
  root.className = 'mesh-map-popup'

  const title = document.createElement('strong')
  title.textContent = location.label || location.zip || 'Location'
  root.appendChild(title)

  if (location.place_name && location.place_name !== location.label) {
    const place = document.createElement('div')
    place.className = 'mesh-map-popup-meta'
    place.textContent = location.place_name
    root.appendChild(place)
  }

  const source = document.createElement('div')
  source.className = 'mesh-map-popup-meta'
  const sourceBits = [describeMapSource(location.source)]
  if (location.approximate) sourceBits.push('approximate')
  source.textContent = sourceBits.join(' · ')
  root.appendChild(source)

  const meta = document.createElement('div')
  meta.className = 'mesh-map-popup-meta'
  const nodes = (location.nodes || []) as any[]
  const online = Number(location.online_count || 0)
  meta.textContent = `${nodes.length} node(s) · ${online} online${
    location.latency_ms != null ? ` · ${formatLatency(location.latency_ms)} median` : ''
  }`
  root.appendChild(meta)

  for (const node of nodes) {
    const row = document.createElement('div')
    row.className = 'mesh-map-popup-node'
    const name = document.createElement('span')
    name.textContent = node.name || node.id || 'Node'
    row.appendChild(name)
    const status = document.createElement('span')
    status.className = 'hint'
    status.textContent = `${node.online ? 'online' : 'offline'} · ${
      node.latency_ms != null ? formatLatency(node.latency_ms) : 'no latency'
    }`
    row.appendChild(status)
    root.appendChild(row)
  }
  return root
}

function markerSignature(location: any): string {
  return JSON.stringify([
    location.key,
    location.lat,
    location.lon,
    location.label,
    location.zip,
    location.place_name,
    location.source,
    location.approximate,
    location.accuracy_m,
    location.node_count,
    location.online_count,
    location.latency_ms,
    (location.nodes || []).map((node: any) => [
      node.id,
      node.name,
      node.online,
      node.latency_ms,
      node.location,
      node.map_source,
      node.map_approximate,
    ]),
  ])
}

function buildPopup(location: any): maplibregl.Popup {
  const key = location.key
  const popup = new maplibregl.Popup({
    offset: 36,
    maxWidth: '340px',
    className: 'mesh-map-popup-wrap',
  }).setDOMContent(popupElement(location))
  popup.on('open', () => {
    openPopupKey = key
  })
  popup.on('close', () => {
    if (openPopupKey === key) openPopupKey = null
  })
  return popup
}

function renderMarkers() {
  if (mapMode === 'leaflet') {
    renderLeafletMarkers()
    return
  }
  if (!map) return
  const seen = new Set<string>()
  for (const location of locations()) {
    if (typeof location.lat !== 'number' || typeof location.lon !== 'number') continue
    if (!Number.isFinite(location.lat) || !Number.isFinite(location.lon)) continue
    const key = String(location.key)
    seen.add(key)
    const signature = markerSignature(location)
    const existing = markerEntries.get(key)
    if (existing && existing.signature === signature) continue
    const reopen = openPopupKey === key
    if (existing) {
      existing.marker.remove()
      markerEntries.delete(key)
    }
    const marker = new maplibregl.Marker({
      element: markerElement(location),
      anchor: 'bottom',
      offset: [0, 8],
    })
      .setLngLat([location.lon, location.lat])
      .setPopup(buildPopup(location))
      .addTo(map)
    markerEntries.set(key, { marker, signature })
    if (reopen) {
      marker.togglePopup()
    }
  }
  for (const [key, entry] of Array.from(markerEntries.entries())) {
    if (!seen.has(key)) {
      entry.marker.remove()
      markerEntries.delete(key)
      if (openPopupKey === key) openPopupKey = null
    }
  }
  fitToMarkers()
}

function fitToMarkers() {
  if (!map || !mapReady) return
  const points: [number, number][] = []
  const keys: string[] = []
  for (const location of locations()) {
    if (typeof location.lat !== 'number' || typeof location.lon !== 'number') continue
    points.push([location.lon, location.lat])
    keys.push(String(location.key))
  }
  if (!points.length) return
  // Refit only when the set of markers changes, not when a node moves, so a
  // traveling laptop slides to its new point without yanking the camera.
  const fitKey = keys.sort().join('|')
  if (fitKey === lastFitKey) return
  lastFitKey = fitKey
  if (points.length === 1) {
    map.jumpTo({
      center: points[0],
      zoom: Math.min(Math.max(map.getZoom(), SINGLE_MARKER_ZOOM), FIT_MAX_ZOOM),
    })
    return
  }
  const bounds = new maplibregl.LngLatBounds()
  for (const point of points) bounds.extend(point)
  map.fitBounds(bounds, {
    padding: 64,
    maxZoom: FIT_MAX_ZOOM,
    duration: 600,
  })
}

function renderLeafletMarkers() {
  if (!leafletMap) return
  const seen = new Set<string>()
  for (const location of locations()) {
    if (typeof location.lat !== 'number' || typeof location.lon !== 'number') continue
    if (!Number.isFinite(location.lat) || !Number.isFinite(location.lon)) continue
    const key = String(location.key)
    seen.add(key)
    const signature = markerSignature(location)
    const existing = leafletMarkerEntries.get(key)
    if (existing && existing.signature === signature) continue
    const reopen = openLeafletPopupKey === key
    if (existing) {
      existing.marker.remove()
      leafletMarkerEntries.delete(key)
    }
    const el = markerElement(location)
    const marker = L.marker([location.lat, location.lon], {
      icon: L.divIcon({
        className: 'mesh-map-leaflet-icon',
        html: el,
        iconSize: [44, 44],
        iconAnchor: [22, 44],
        popupAnchor: [0, -38],
      }),
      keyboard: true,
      title: markerLabel(location),
    })
    marker.bindPopup(popupElement(location), { maxWidth: 340, offset: [0, -28] })
    marker.on('popupopen', () => {
      openLeafletPopupKey = key
    })
    marker.on('popupclose', () => {
      if (openLeafletPopupKey === key) openLeafletPopupKey = null
    })
    marker.addTo(leafletMap)
    leafletMarkerEntries.set(key, { marker, signature })
    if (reopen) marker.openPopup()
  }
  for (const [key, entry] of Array.from(leafletMarkerEntries.entries())) {
    if (!seen.has(key)) {
      entry.marker.remove()
      leafletMarkerEntries.delete(key)
      if (openLeafletPopupKey === key) openLeafletPopupKey = null
    }
  }
  fitLeafletMarkers()
}

function fitLeafletMarkers() {
  if (!leafletMap || !leafletReady) return
  const points: L.LatLngTuple[] = []
  const keys: string[] = []
  for (const location of locations()) {
    if (typeof location.lat !== 'number' || typeof location.lon !== 'number') continue
    points.push([location.lat, location.lon])
    keys.push(String(location.key))
  }
  if (!points.length) return
  const fitKey = keys.sort().join('|')
  if (fitKey === lastLeafletFitKey) return
  lastLeafletFitKey = fitKey
  if (points.length === 1) {
    leafletMap.setView(points[0], SINGLE_MARKER_ZOOM)
    return
  }
  leafletMap.fitBounds(L.latLngBounds(points), {
    padding: [48, 48],
    maxZoom: FIT_MAX_ZOOM,
  })
}

function initLeafletFallback(reason: unknown) {
  if (!mapEl.value || leafletMap) return
  console.warn('3D globe unavailable; falling back to 2D map', reason)
  try {
    mapEl.value.replaceChildren()
    leafletMap = L.map(mapEl.value, {
      worldCopyJump: true,
      minZoom: 1,
      maxZoom: MAX_ZOOM,
      zoomControl: true,
      attributionControl: true,
    }).setView([20, 0], 2)
    L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png', {
      maxZoom: 19,
      attribution:
        '&copy; <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener">OpenStreetMap</a> contributors',
    }).addTo(leafletMap)
    leafletReady = true
    mapMode = 'leaflet'
    mapError.value = ''
    mapNotice.value =
      'The 3D globe could not start in this browser (WebGL2 context unavailable). Showing a 2D map fallback instead.'
    renderLeafletMarkers()
  } catch (fallbackErr) {
    mapMode = 'none'
    leafletMap = null
    leafletReady = false
    mapError.value =
      'The map renderer could not start in this browser. WebGL is unavailable and the 2D fallback failed; check browser graphics settings or try another browser.'
    console.error('Leaflet fallback failed', fallbackErr)
  }
}

function focusLocation(location: any) {
  if (typeof location.lat !== 'number' || typeof location.lon !== 'number') return
  if (mapMode === 'leaflet' && leafletMap) {
    const zoom = Math.min(
      MAX_ZOOM,
      Math.max(leafletMap.getZoom(), location.approximate ? 8 : 11),
    )
    leafletMap.flyTo([location.lat, location.lon], zoom)
    const entry = leafletMarkerEntries.get(String(location.key))
    if (entry && openLeafletPopupKey !== String(location.key)) {
      entry.marker.openPopup()
    }
    return
  }
  if (!map) return
  const zoom = Math.min(
    MAX_ZOOM,
    Math.max(map.getZoom(), location.approximate ? 8 : 11),
  )
  map.flyTo({
    center: [location.lon, location.lat],
    zoom,
    speed: 1.2,
    essential: true,
  })
  const entry = markerEntries.get(String(location.key))
  if (entry && openPopupKey !== String(location.key)) {
    entry.marker.togglePopup()
  }
}

async function load(showError = true) {
  try {
    data.value = await api.map()
    error.value = ''
    renderMarkers()
  } catch (err: any) {
    if (showError) error.value = err.message
  } finally {
    loading.value = false
  }
}

function globeStyle(): maplibregl.StyleSpecification {
  return {
    version: 8,
    projection: { type: 'globe' },
    sources: {
      osm: {
        type: 'raster',
        tiles: ['https://tile.openstreetmap.org/{z}/{x}/{y}.png'],
        tileSize: 256,
        maxzoom: 19,
        attribution:
          '&copy; <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener">OpenStreetMap</a> contributors',
      },
    },
    layers: [
      {
        id: 'osm',
        type: 'raster',
        source: 'osm',
      },
    ],
  }
}

function computeMinZoom(width: number, height: number): number {
  // MapLibre's globe radius in pixels is (512 * 2^zoom) / (2π), so the
  // diameter is 512 * 2^zoom / π. Keep the whole globe inside the panel with
  // a margin, and clamp to a sensible overview range.
  const size = Math.max(Math.min(width || 800, height || 560) * 0.82, 180)
  const zoom = Math.log2((size * Math.PI) / 512)
  return Math.max(0.6, Math.min(1.85, Number(zoom.toFixed(2))))
}

function updateMinZoom() {
  if (!map || !mapEl.value) return
  const minZoom = computeMinZoom(mapEl.value.clientWidth, mapEl.value.clientHeight)
  map.setMinZoom(minZoom)
  if (map.getZoom() < minZoom) {
    map.setZoom(minZoom)
  }
}

function initMap() {
  if (!mapEl.value || map || leafletMap) return
  const contextAttempts: { name: string; attrs: WebGLContextAttributesWithType }[] = [
    {
      name: 'webgl-default',
      attrs: {
        antialias: false,
        preserveDrawingBuffer: false,
        powerPreference: 'default',
        failIfMajorPerformanceCaveat: false,
        desynchronized: false,
      },
    },
    {
      name: 'webgl-low-power',
      attrs: {
        antialias: false,
        preserveDrawingBuffer: false,
        powerPreference: 'low-power',
        failIfMajorPerformanceCaveat: false,
        desynchronized: false,
      },
    },
    {
      name: 'webgl1',
      attrs: {
        antialias: false,
        preserveDrawingBuffer: false,
        powerPreference: 'default',
        failIfMajorPerformanceCaveat: false,
        desynchronized: false,
        contextType: 'webgl',
      },
    },
  ]
  let lastError: unknown = null
  for (const attempt of contextAttempts) {
    try {
      mapEl.value.replaceChildren()
      const minZoom = computeMinZoom(mapEl.value.clientWidth, mapEl.value.clientHeight)
      const candidate = new maplibregl.Map({
        container: mapEl.value,
        style: globeStyle(),
        center: [0, 18],
        zoom: minZoom,
        minZoom,
        maxZoom: MAX_ZOOM,
        renderWorldCopies: false,
        maxPitch: 0,
        pitchWithRotate: false,
        touchPitch: false,
        dragRotate: true,
        attributionControl: false,
        canvasContextAttributes: attempt.attrs,
      })
      map = candidate
      map.setProjection({ type: 'globe' })
      map.addControl(new maplibregl.NavigationControl({ visualizePitch: false }), 'top-right')
      map.addControl(new maplibregl.AttributionControl({ compact: true }), 'bottom-right')
      map.on('load', () => {
        if (!map) return
        mapReady = true
        map.setProjection({ type: 'globe' })
        renderMarkers()
      })
      mapMode = 'globe'
      mapError.value = ''
      mapNotice.value = ''
      return
    } catch (err) {
      lastError = err
      console.warn(`MapLibre init failed (${attempt.name})`, err)
      try {
        map?.remove()
      } catch {
        // ignore partial init cleanup
      }
      map = null
      mapReady = false
    }
  }
  // A browser may expose WebGL1/WebGL2 but still refuse the exact attributes
  // MapLibre requests (notably Firefox GPU/driver states). Fall back to a
  // normal 2D OSM map rather than leaving the Map tab broken.
  initLeafletFallback(lastError)
}
function onResize() {
  if (map) {
    map.resize()
    updateMinZoom()
  } else if (leafletMap) {
    leafletMap.invalidateSize()
  }
}

function onVisibilityChange() {
  if (typeof document !== 'undefined' && !document.hidden) load(false)
}

onMounted(async () => {
  initMap()
  await load(true)
  window.addEventListener('resize', onResize)
  document.addEventListener('visibilitychange', onVisibilityChange)
  if (typeof ResizeObserver !== 'undefined' && mapEl.value) {
    resizeObserver = new ResizeObserver(() => onResize())
    resizeObserver.observe(mapEl.value)
  }
  pollTimer = setInterval(() => {
    if (typeof document !== 'undefined' && document.hidden) return
    load(false)
  }, 15000)
})

onUnmounted(() => {
  if (pollTimer) clearInterval(pollTimer)
  if (resizeObserver) resizeObserver.disconnect()
  window.removeEventListener('resize', onResize)
  document.removeEventListener('visibilitychange', onVisibilityChange)
  for (const entry of markerEntries.values()) entry.marker.remove()
  markerEntries.clear()
  for (const entry of leafletMarkerEntries.values()) entry.marker.remove()
  leafletMarkerEntries.clear()
  openPopupKey = null
  openLeafletPopupKey = null
  mapReady = false
  leafletReady = false
  if (map) {
    map.remove()
    map = null
  }
  if (leafletMap) {
    leafletMap.remove()
    leafletMap = null
  }
})
</script>

<template>
  <div class="stack">
    <div class="mesh-map-head">
      <div>
        <h2 class="card-title">Map</h2>
        <p class="card-desc">
          A 3D globe of mesh nodes. Each node's marker uses its explicit
          <strong>map position</strong> (a ZIP or ZIP+4 code, geocoded approximately) and
          falls back to geocoding the <strong>location / failure domain</strong> ZIP only
          when no map position is set. Markers are shown as
          <span class="mesh-map-approx-inline">≈</span> approximate and nearby markers merge
          into one bubble whose number is the node count. Latency is measured between nodes
          over Tailscale about every 30 seconds.
        </p>
      </div>
    </div>
    <div v-if="error" class="banner bad">{{ error }}</div>
    <div v-if="mapError" class="banner bad">{{ mapError }}</div>
    <div v-if="mapNotice" class="banner warn">{{ mapNotice }}</div>

    <div class="mesh-map-layout">
      <section class="card mesh-map-card">
        <div v-if="loading" class="empty-state">Loading map…</div>
        <div ref="mapEl" class="mesh-map-canvas" aria-label="Mesh node 3D globe"></div>
      </section>

      <aside class="mesh-map-side">
        <section class="card">
          <h3 class="card-title">Locations &amp; map markers</h3>
          <p class="card-desc">
            Markers use the explicit map-position ZIP when set; otherwise the location/ZIP
            is geocoded approximately. Click a marker or an entry to focus it on the globe.
          </p>
          <div v-if="!locations().length" class="empty-state">
            No locatable nodes yet. Set a map position or a ZIP/postal location / failure
            domain on the Mesh page.
          </div>
          <div v-for="location in locations()" :key="location.key" class="mesh-map-location">
            <button
              class="mesh-map-location-head"
              type="button"
              :title="`Focus ${location.label} on the globe`"
              @click="focusLocation(location)"
            >
              <span class="mesh-map-location-name">
                <strong>{{ location.label }}</strong>
                <span
                  v-if="location.place_name && location.place_name !== location.label"
                  class="hint"
                >
                  {{ location.place_name }}
                </span>
                <span class="hint">
                  {{ location.node_count }} node(s) · {{ location.online_count }} online ·
                  {{ describeMapSource(location.source) }}
                </span>
              </span>
              <span class="mesh-map-location-pills">
                <span
                  v-if="location.approximate"
                  class="pill warn"
                  title="Position derived from geocoding the location/ZIP or a low-confidence source; not an exact map position"
                >
                  ≈ approx
                </span>
                <span
                  v-if="location.latency_ms != null"
                  class="pill"
                  :class="latencyClass(location.latency_ms)"
                  title="Median reported latency for nodes in this marker"
                >
                  {{ formatLatency(location.latency_ms) }}
                </span>
              </span>
            </button>
            <div v-for="node in location.nodes" :key="node.id" class="mesh-map-node">
              <div class="mesh-map-node-name">
                <strong>{{ node.name || node.id }}</strong>
                <span class="hint">
                  owner {{ node.owner }} · location {{ node.location }}
                  <template v-if="node.has_map_position">
                    · map position {{ node.map_position?.postal_code || describeMapSource(node.map_source) }}
                  </template>
                </span>
              </div>
              <div class="mesh-map-node-pills">
                <span class="pill" :class="node.online ? 'good' : 'bad'">
                  {{ node.online ? 'Online' : 'Offline' }}
                </span>
                <span class="pill" :class="latencyClass(node.latency_ms)" :title="latencyTitle(node)">
                  {{ node.latency_ms != null ? formatLatency(node.latency_ms) : 'No latency' }}
                </span>
              </div>
            </div>
          </div>
        </section>

        <section class="card">
          <h3 class="card-title">Unlocated nodes</h3>
          <p class="card-desc">
            Nodes with no map position and a missing, invalid or unresolved location/ZIP stay
            here instead of guessing a point. Set a <strong>Map position</strong> ZIP or ZIP+4
            (for example <code>10001</code> or <code>10001-1234</code>) or a ZIP/postal
            <strong>Location / failure domain</strong> in node settings.
          </p>
          <div v-if="!unlocated().length" class="empty-state">
            All nodes are on the globe.
          </div>
          <div v-for="group in unlocated()" :key="group.tag" class="mesh-map-location">
            <div class="mesh-map-location-head static">
              <span class="mesh-map-location-name">
                <strong>{{ group.tag }}</strong>
                <span class="hint">{{ group.reason }} · {{ group.node_count }} node(s)</span>
              </span>
            </div>
            <div v-for="node in group.nodes" :key="node.id" class="mesh-map-node">
              <div class="mesh-map-node-name">
                <strong>{{ node.name || node.id }}</strong>
                <span class="hint">owner {{ node.owner }}</span>
              </div>
              <div class="mesh-map-node-pills">
                <span class="pill" :class="node.online ? 'good' : 'bad'">
                  {{ node.online ? 'Online' : 'Offline' }}
                </span>
                <span class="pill" :class="latencyClass(node.latency_ms)" :title="latencyTitle(node)">
                  {{ node.latency_ms != null ? formatLatency(node.latency_ms) : 'No latency' }}
                </span>
              </div>
            </div>
          </div>
        </section>

        <p class="hint">
          Globe renderer: MapLibre GL JS (globe projection). Map data © OpenStreetMap
          contributors; ZIP geocoding by OpenStreetMap Nominatim.
        </p>
      </aside>
    </div>
  </div>
</template>

<style scoped>
.mesh-map-layout {
  display: grid;
  grid-template-columns: minmax(0, 1.65fr) minmax(300px, 1fr);
  gap: 16px;
  align-items: start;
}

.mesh-map-card {
  padding: 10px;
}

.mesh-map-canvas {
  width: 100%;
  height: 560px;
  min-height: 360px;
  border-radius: 12px;
  background: #060b18;
  overflow: hidden;
  z-index: 0;
}

.mesh-map-side {
  display: grid;
  gap: 16px;
}

.mesh-map-location {
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 12px;
  background: var(--bg-soft);
  margin-top: 10px;
}

.mesh-map-location-head {
  appearance: none;
  width: 100%;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 0;
  border: none;
  background: transparent;
  color: inherit;
  font: inherit;
  text-align: left;
}

button.mesh-map-location-head {
  cursor: pointer;
}

button.mesh-map-location-head:hover .mesh-map-location-name strong {
  color: var(--accent-strong);
  text-decoration: underline;
}

.mesh-map-location-head.static {
  cursor: default;
}

.mesh-map-location-name {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.mesh-map-location-name strong {
  overflow-wrap: anywhere;
}

.mesh-map-location-pills {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
  justify-content: flex-end;
}

.mesh-map-node {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  flex-wrap: wrap;
  margin-top: 10px;
  padding-top: 10px;
  border-top: 1px solid var(--border);
}

.mesh-map-node-name {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.mesh-map-node-name strong {
  overflow-wrap: anywhere;
}

.mesh-map-node-pills {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
}

@media (max-width: 900px) {
  .mesh-map-layout {
    grid-template-columns: 1fr;
  }

  .mesh-map-canvas {
    height: 420px;
  }
}
</style>

<style>
.mesh-map-approx-inline {
  font-weight: 700;
}

.maplibregl-marker {
  cursor: pointer;
}

.mesh-map-marker {
  --marker-bg: #94a3b8;
  position: relative;
  width: 34px;
  height: 34px;
  border-radius: 50%;
  display: grid;
  place-items: center;
  color: #0b1020;
  font-weight: 800;
  font-size: 13px;
  border: 2px solid rgba(255, 255, 255, 0.85);
  background: var(--marker-bg);
  box-shadow: 0 8px 18px rgba(2, 6, 23, 0.5);
}

.mesh-map-marker::after {
  content: '';
  position: absolute;
  left: 50%;
  bottom: -8px;
  transform: translateX(-50%);
  border-left: 6px solid transparent;
  border-right: 6px solid transparent;
  border-top: 8px solid var(--marker-bg);
}

.mesh-map-marker.good {
  --marker-bg: #34d399;
}

.mesh-map-marker.warn {
  --marker-bg: #fbbf24;
}

.mesh-map-marker.bad,
.mesh-map-marker.offline {
  --marker-bg: #f87171;
}

.mesh-map-marker.own {
  box-shadow: 0 0 0 4px rgba(99, 102, 241, 0.45), 0 8px 18px rgba(2, 6, 23, 0.5);
}

.mesh-map-marker.approx {
  border-style: dashed;
  border-color: rgba(255, 255, 255, 0.65);
  opacity: 0.92;
}

.mesh-map-approx-badge {
  position: absolute;
  top: -8px;
  right: -8px;
  width: 16px;
  height: 16px;
  border-radius: 50%;
  display: grid;
  place-items: center;
  font-size: 10px;
  font-weight: 800;
  color: #0b1020;
  background: #e2e8f0;
  border: 1px solid rgba(15, 23, 42, 0.35);
  box-shadow: 0 2px 6px rgba(2, 6, 23, 0.4);
}

.mesh-map-popup {
  display: grid;
  gap: 6px;
  min-width: 190px;
  color: #1e293b;
  font-family: var(--sans);
}

.mesh-map-popup-meta {
  font-size: 12px;
  color: #475569;
}

.mesh-map-popup-node {
  display: flex;
  justify-content: space-between;
  gap: 10px;
  font-size: 12px;
  border-top: 1px solid rgba(148, 163, 184, 0.35);
  padding-top: 5px;
}

.mesh-map-popup .hint {
  color: #64748b;
}

.maplibregl-popup-content {
  font-family: var(--sans);
  border-radius: 10px;
  padding: 10px 12px;
}

.maplibregl-popup-close-button {
  font-size: 16px;
  color: #475569;
}

.maplibregl-ctrl-attrib {
  font-size: 10px;
}

.maplibregl-ctrl-group button {
  width: 28px;
  height: 28px;
}

.mesh-map-leaflet-icon {
  background: transparent;
  border: 0;
}

.leaflet-container {
  background: #0b1020;
  font-family: inherit;
}

.leaflet-popup-content-wrapper,
.leaflet-popup-tip {
  background: var(--panel-strong);
  color: var(--text);
  border: 1px solid var(--border-strong);
}

.leaflet-popup-content-wrapper {
  border-radius: 12px;
}

.leaflet-popup-content {
  margin: 12px 14px;
  font-size: 12.5px;
  line-height: 1.45;
}

.leaflet-control-attribution {
  background: rgba(11, 16, 32, 0.8) !important;
  color: var(--muted);
}

.leaflet-control-attribution a {
  color: var(--accent-strong);
}
</style>
