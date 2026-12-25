<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch } from 'vue'
import { api } from '../api'
import { formatBytes } from '../format'
import { normalizeMapPostalCode, normalizePostalCode } from '../postal'
import { describeMapSource, validateMapPosition } from '../mapPosition'
import CodeBlock from './CodeBlock.vue'
import StorageMeter from './StorageMeter.vue'
import { loadMeshCache, saveMeshCache } from '../meshCache'

const props = defineProps({
  user: { type: String, required: true },
  isAdmin: { type: Boolean, default: false },
})
const emit = defineEmits(['logout', 'navigate'])

const GIB = 1024 ** 3
const cachedMesh = loadMeshCache(props.user)
const nodes = ref<any[]>(cachedMesh?.nodes || [])
const storage = ref<any>(cachedMesh?.storage || null)
const users = ref<string[]>(cachedMesh?.users || [])
const mesh = ref<any>(null)
const meshStatus = ref<any>(cachedMesh?.meshStatus || null)
const loading = ref(!cachedMesh)
const error = ref('')
const notice = ref('')
const latestRelease = ref<any>(cachedMesh?.latestRelease || null)
const upgradeBusy = ref('')
const upgradeNotice = ref('')
const volumeBusy = ref('')
const editingId = ref<string | null>(null)
const busyId = ref('')
const userRoles = ref<Record<string, string>>({})
const userSettings = reactive({
  open: false,
  username: '',
  role: 'member',
  busy: false,
  error: '',
})
const logNodeId = ref<string | null>(null)
const OVER_QUOTA_WARNING =
  'You are over your data allowance. Backups pause until usage drops or your allowance grows; nothing is deleted.'
const toastOrder = reactive({ error: 0, notice: 0, upgrade: 0 })
const warningOrder = reactive<Record<string, number>>({})
const dismissedWarnings = reactive<Record<string, boolean>>({})
let toastSeq = 0
let pollTimer: ReturnType<typeof setInterval> | null = null

const openUsers = reactive<Record<string, boolean>>({})
const openNodes = reactive<Record<string, boolean>>({})
const openVolumes = reactive<Record<string, boolean>>({})

const latestVersion = computed(() => {
  const raw = latestRelease.value?.latest || ''
  // Dev builds may report `version (commit)`; compare the version part.
  return raw.split(' ')[0]
})

const quota = computed(() => storage.value?.quota || null)
const poolCapacity = computed(() => Number(quota.value?.pool_capacity || 0))
const poolUsed = computed(() => Number(quota.value?.used_bytes || 0))
const poolPercent = computed(() => {
  if (poolCapacity.value <= 0) return 0
  return Math.min(100, (poolUsed.value / poolCapacity.value) * 100)
})
const accountDetails = computed(() => {
  const map = new Map<string, any>()
  const baseline = Number(quota.value?.baseline || 0)
  for (const acct of (quota.value?.accounts || []) as any[]) {
    map.set(acct.user, {
      usage: Number(acct.usage || 0),
      baseline: Number(acct.baseline ?? baseline),
      over: !!acct.over,
    })
  }
  return map
})

const selfAccount = computed(() => accountDetails.value.get(props.user) || null)
const nodesOnline = computed(() => nodes.value.filter((node) => node.online).length)

const ownerSections = computed(() => {
  const byOwner = new Map<string, any[]>()
  for (const node of nodes.value as any[]) {
    const owner = node.desired?.owner || 'default'
    if (!byOwner.has(owner)) byOwner.set(owner, [])
    byOwner.get(owner)!.push(node)
  }
  // The signed-in user always gets a section, even before they own a node.
  if (!byOwner.has(props.user)) byOwner.set(props.user, [])
  const baseline = Number(quota.value?.baseline || 0)
  return Array.from(byOwner.entries())
    .map(([owner, list]) => {
      const acct = accountDetails.value.get(owner)
      return {
        owner,
        isSelf: owner === props.user,
        nodes: list
          .slice()
          .sort(
            (a, b) =>
              nodeLabel(a).localeCompare(nodeLabel(b)) || String(a.id).localeCompare(String(b.id)),
          ),
        online: list.filter((node) => node.online).length,
        outdated: list.filter((node) => isNodeOutdated(node)).length,
        usage: Number(acct?.usage || 0),
        baseline: Number(acct?.baseline ?? baseline),
        over: !!acct?.over,
        volumeUsed: list.reduce((sum, node) => sum + nodeUsedBytes(node), 0),
        volumeCapacity: list.reduce((sum, node) => sum + nodeVolumeQuota(node), 0),
      }
    })
    .sort((a, b) => (a.isSelf ? -1 : b.isSelf ? 1 : a.owner.localeCompare(b.owner)))
})

const outdatedNodes = computed(() => {
  const latest = latestVersion.value
  if (!latest) return []
  // A batch upgrade can only include nodes that are actually online; this
  // keeps the count consistent with the per-node Upgrade button.
  return nodes.value.filter((d) => isNodeOutdated(d) && canManageNode(d) && d.online)
})

const meshWarnings = computed(() => {
  const warnings = [
    ...((storage.value?.warnings || []) as any[]),
    ...((meshStatus.value?.warnings || []) as any[]),
  ]
    .map((warning) => String(warning || '').trim())
    .filter(Boolean)
  return Array.from(new Set(warnings))
})

const allWarnings = computed(() => {
  const warnings = [...meshWarnings.value]
  if (selfAccount.value?.over) warnings.push(OVER_QUOTA_WARNING)
  return warnings
})


const editingNode = computed(
  () => (nodes.value as any[]).find((node) => node.id === editingId.value) || null,
)
const logNode = computed(
  () => (nodes.value as any[]).find((node) => node.id === logNodeId.value) || null,
)

function nodeLabel(node: any): string {
  return String(node?.name || node?.id || '')
}

function nodeVersion(node: any): string {
  return String(node?.version || '').split(' ')[0]
}

function isNodeOutdated(node: any): boolean {
  const latest = latestVersion.value
  return !!(latest && nodeVersion(node) && nodeVersion(node) !== latest)
}

function versionPillClass(node: any): string {
  if (!nodeVersion(node)) return ''
  if (!latestVersion.value) return ''
  return isNodeOutdated(node) ? 'warn' : 'good'
}

function versionPillTitle(node: any): string {
  const latest = latestVersion.value
  if (!nodeVersion(node)) return 'Installed version unknown'
  if (!latest) return `Installed version ${nodeVersion(node)}`
  return isNodeOutdated(node)
    ? `Out of date — latest is ${latest}`
    : `Up to date (${latest})`
}

function upgradeDisabled(node: any): boolean {
  return upgradeBusy.value !== '' || !node.online || !isNodeOutdated(node)
}

function upgradeButtonTitle(node: any): string {
  if (upgradeBusy.value === node.id) return 'Upgrade requested; waiting for the node'
  if (upgradeBusy.value) return 'Another upgrade request is in progress'
  if (!node.online) return 'Node is offline'
  if (!latestVersion.value) return 'Latest version is not known yet'
  if (!isNodeOutdated(node)) return 'This node is already up to date'
  return `Upgrade to ${latestVersion.value}`
}

const form = reactive({
  name: '',
  node_id: '',
  owner: 'default',
  location: 'default',
  map_postal_code: '',
  map_updated_at: null as number | null,
  map_explicit: false,
  storage_dir: '',
  bind_host: '0.0.0.0',
  bind_port: 7363,
  coordinator_url: '',
  advertise_url: '',
  atrium_root: '',
  enabled: true,
  ingress_kbps: 0,
  egress_kbps: 0,
})

const zipSuggestions = computed(() => {
  const zips = new Set<string>()
  for (const node of nodes.value as any[]) {
    const zip = normalizePostalCode(String(node?.desired?.location || ''))
    if (zip) zips.add(zip)
    const mapZip = String(node?.desired?.map_position?.postal_code || '').trim()
    if (mapZip) zips.add(mapZip)
  }
  return Array.from(zips).sort((a, b) => a.localeCompare(b))
})

const locationHint = computed(() => {
  if (!editingId.value) return ''
  const value = String(form.location || '').trim()
  if (!value || normalizePostalCode(value)) return ''
  const hasMapPosition = !!String(form.map_postal_code || '').trim()
  return hasMapPosition
    ? 'Not a recognized ZIP or postal code. The location label is still used for grouping, but the map position ZIP places this node on the Map page.'
    : 'Not a recognized ZIP or postal code — this node will stay in the unlocated list on the Map page unless you set a map position ZIP.'
})

const mapPositionError = computed(() => validateMapPosition(form.map_postal_code))
const hasMapPositionInput = computed(() => !!String(form.map_postal_code || '').trim())

function normalizeLocationInput() {
  const normalized = normalizePostalCode(form.location)
  if (normalized) form.location = normalized
}

function normalizeMapPostalInput() {
  const normalized = normalizeMapPostalCode(form.map_postal_code)
  if (normalized) {
    form.map_postal_code = normalized
    form.map_explicit = true
  } else if (!String(form.map_postal_code || '').trim()) {
    form.map_explicit = false
  }
}

function mapPositionInputChanged() {
  form.map_updated_at = null
  form.map_explicit = hasMapPositionInput.value
}

function clearMapPosition() {
  form.map_postal_code = ''
  form.map_updated_at = null
  form.map_explicit = false
}

function mapPositionOf(node: any): any | null {
  const position = node?.desired?.map_position
  return position && typeof position === 'object' && typeof position.postal_code === 'string' && position.postal_code
    ? position
    : null
}

function mapPositionLabel(node: any): string {
  const position = mapPositionOf(node)
  if (!position) return 'fallback from location'
  return `${position.postal_code} (${describeMapSource(position.source)})`
}

function volumeName(path: string): string {
  const clean = String(path || '').replace(/\/+$/, '')
  const parts = clean.split('/')
  return parts[parts.length - 1] || clean || 'volume'
}

function volumePercent(row: any): number {
  const quotaBytes = Number(row.quota_bytes || 0)
  if (quotaBytes <= 0) return 0
  return (Number(row.used_bytes || 0) / quotaBytes) * 100
}

function volumesFor(node: any) {
  const desired = node.desired || {}
  const statsVols = node.status?.stats?.volumes || []
  return (desired.storage_volumes || []).map((vol: any) => ({
    name: volumeName(vol.path),
    path: vol.path,
    quota_bytes: vol.quota_bytes,
    used_bytes: statsVols.find((v: any) => v.path === vol.path)?.used_bytes ?? 0,
    owner: vol.owner || desired.owner || 'default',
    location: desired.location || 'default',
  }))
}

function defaultStoragePath(node: any): string {
  return String(node?.desired?.storage_dir || '').trim() || '~/atrium-data'
}

function ownsNode(node: any): boolean {
  return (node.desired?.owner || 'default') === props.user
}

function canManageNode(node: any): boolean {
  return props.isAdmin || ownsNode(node)
}

const ownedVolumeNodes = computed(() =>
  (nodes.value as any[]).filter(
    (node) => node.desired?.enabled !== false && ownsNode(node),
  ),
)

function nodeVolumeQuota(node: any): number {
  return volumesFor(node).reduce((sum, vol) => sum + Number(vol.quota_bytes || 0), 0)
}

function nodeUsedBytes(node: any): number {
  const statsUsed = Number(node?.status?.stats?.used_bytes)
  if (Number.isFinite(statsUsed)) return statsUsed
  return volumesFor(node).reduce((sum, vol) => sum + Number(vol.used_bytes || 0), 0)
}

function nodeVolumeUsed(node: any): number {
  return volumesFor(node).reduce((sum, vol) => sum + Number(vol.used_bytes || 0), 0)
}

function usedPercent(node: any): number {
  const quotaBytes = nodeVolumeQuota(node)
  const used = Number(node.status?.stats?.used_bytes || 0)
  if (quotaBytes <= 0) return 0
  return Math.min(100, (used / quotaBytes) * 100)
}

function lastSeen(node: any): string {
  if (!node.last_seen) return '—'
  return new Date(node.last_seen * 1000).toLocaleString()
}

function relativeFromNow(epochSecs: number): string {
  const delta = Math.round(Number(epochSecs) - Date.now() / 1000)
  if (!Number.isFinite(delta)) return ''
  if (delta <= 0) return 'soon'
  if (delta < 60) return `in ${delta}s`
  if (delta < 3600) return `in ${Math.ceil(delta / 60)}m`
  return `in ${Math.ceil(delta / 3600)}h`
}

function relativeAgo(epochSecs: number): string {
  const delta = Math.round(Date.now() / 1000 - Number(epochSecs))
  if (!Number.isFinite(delta)) return ''
  if (delta < 5) return 'just now'
  if (delta < 60) return `${delta}s ago`
  if (delta < 3600) return `${Math.round(delta / 60)}m ago`
  return `${Math.round(delta / 3600)}h ago`
}

function autoUpgradeLabel(node: any): string {
  const info = node.status?.auto_upgrade
  if (!info || typeof info !== 'object') return 'status not reported yet'
  if (info.enabled === false) {
    return info.reason ? `disabled (${info.reason})` : 'disabled'
  }
  if (info.state === 'skipped') return info.reason || 'skipped for this build'
  const latest = info.latest ? `latest v${info.latest}` : ''
  const next = info.next_check_at ? `next check ${relativeFromNow(info.next_check_at)}` : ''
  if (info.state === 'checking') {
    return `checking GitHub for a newer release${latest ? ` · ${latest}` : ''}…`
  }
  if (info.state === 'updating') {
    return `updating to ${latest || 'latest'}…`
  }
  if (info.state === 'cooldown') {
    const reason = info.reason || 'previous upgrade failed'
    return `${reason}${next ? ` · ${next}` : ''}${latest ? ` · ${latest}` : ''}`
  }
  if (info.state === 'update_failed') {
    const err = info.error || 'download failed'
    return `update failed: ${err}${next ? ` · retry ${next}` : ''}`
  }
  if (info.state === 'check_error') {
    const err = info.error || 'GitHub unreachable'
    return `check failed: ${err}${next ? ` · retry ${next}` : ''}`
  }
  const parts = ['on']
  if (latest) parts.push(latest)
  if (info.last_check_at) parts.push(`last checked ${relativeAgo(info.last_check_at)}`)
  if (next) parts.push(next)
  return parts.join(' · ')
}

function upgradeStatus(node: any): { text: string; tone: 'ok' | 'warn' | 'bad' } | null {
  const desired = node.desired?.upgrade
  const status = node.status?.upgrade
  const matching =
    desired && status && Number(status.requested_at) === Number(desired.requested_at)
      ? status
      : null
  const target =
    (matching?.to || (desired ? latestVersion.value : status?.to)) || ''
  if (desired) {
    if (matching?.phase === 'downloading') {
      return {
        tone: 'warn',
        text: `Downloading and installing${target ? ` v${target}` : ''}… This can take a few seconds; the node restarts automatically.`,
      }
    }
    if (matching?.phase === 'restarting') {
      return {
        tone: 'warn',
        text: `Installed${target ? ` v${target}` : ''}; restarting the node…`,
      }
    }
    if (matching && (matching.phase === 'failed' || matching.ok === false)) {
      return { tone: 'bad', text: `Upgrade failed: ${matching.error || 'unknown error'}` }
    }
    if (!node.online) {
      return { tone: 'warn', text: 'Upgrade requested; waiting for the node to come online.' }
    }
    return {
      tone: 'warn',
      text: `Upgrade requested${target ? ` to v${target}` : ''}; waiting for the node to pick it up (~2s heartbeat)…`,
    }
  }
  if (status) {
    if (status.phase === 'restarting') {
      return {
        tone: 'warn',
        text: node.online
          ? `Restarting after upgrade${status.to ? ` to v${status.to}` : ''}…`
          : `Restarting after upgrade${status.to ? ` to v${status.to}` : ''} — waiting for the next heartbeat.`,
      }
    }
    if (status.phase === 'downloading') {
      return { tone: 'warn', text: 'Downloading and installing an update…' }
    }
    if (status.phase === 'failed' || status.ok === false) {
      return { tone: 'bad', text: `Last upgrade failed: ${status.error || 'unknown error'}` }
    }
    if (status.ok) {
      return { tone: 'ok', text: `Last upgrade succeeded${status.to ? ` (v${status.to})` : ''}.` }
    }
  }
  return null
}

function upgradePill(node: any): string {
  const status = node.status?.upgrade
  if (node.desired?.upgrade) {
    return status?.phase === 'restarting' ? 'Restarting' : 'Upgrading'
  }
  if (status?.phase === 'downloading') return 'Upgrading'
  if (status?.phase === 'restarting') return 'Restarting'
  return ''
}

function syncWarnings(node: any): string[] {
  return (node.status?.sync?.warnings || []) as string[]
}

function userAnchor(owner: string): string {
  return `mesh-user-${encodeURIComponent(owner)}`
}

function nodeAnchor(nodeId: string): string {
  return `mesh-node-${encodeURIComponent(nodeId)}`
}

function volumeAnchor(nodeId: string, path: string): string {
  return `mesh-volume-${encodeURIComponent(nodeId)}-${encodeURIComponent(path)}`
}

function volumeStateKey(nodeId: string, path: string): string {
  return `${nodeId}\u0000${path}`
}

function isUserOpen(owner: string): boolean {
  return !!openUsers[owner]
}

function isNodeOpen(nodeId: string): boolean {
  return !!openNodes[nodeId]
}

function isVolumeOpen(nodeId: string, path: string): boolean {
  return !!openVolumes[volumeStateKey(nodeId, path)]
}

function toggleUser(owner: string) {
  openUsers[owner] = !openUsers[owner]
}

function toggleNode(nodeId: string) {
  openNodes[nodeId] = !openNodes[nodeId]
}

function toggleVolume(nodeId: string, path: string) {
  const key = volumeStateKey(nodeId, path)
  openVolumes[key] = !openVolumes[key]
}

function ensureExpansion() {
  for (const section of ownerSections.value) {
    if (!(section.owner in openUsers)) openUsers[section.owner] = section.isSelf
    for (const node of section.nodes) {
      if (!(node.id in openNodes)) openNodes[node.id] = ownsNode(node)
      for (const row of volumesFor(node)) {
        const key = volumeStateKey(node.id, row.path)
        if (!(key in openVolumes)) openVolumes[key] = ownsNode(node)
      }
    }
  }
}

// Expand the hydrated outline before the first paint when we have cached data.
if (cachedMesh) ensureExpansion()

function scrollToId(id: string, block: ScrollLogicalPosition = 'start') {
  nextTick(() => {
    window.setTimeout(() => {
      document.getElementById(id)?.scrollIntoView({ behavior: 'smooth', block })
    }, 80)
  })
}

// Deep links such as /mesh#mesh-node-<id> open the matching user and node
// before scrolling, so links from elsewhere land on an expanded hierarchy.
function focusFromHash() {
  if (typeof window === 'undefined') return
  const hash = window.location.hash.replace(/^#/, '')
  if (!hash) return
  let target: { owner: string; node?: any; volume?: any } | null = null
  outer: for (const section of ownerSections.value) {
    if (hash === userAnchor(section.owner)) {
      target = { owner: section.owner }
      break
    }
    for (const node of section.nodes) {
      if (hash === nodeAnchor(node.id)) {
        target = { owner: section.owner, node }
        break outer
      }
      for (const row of volumesFor(node)) {
        if (hash === volumeAnchor(node.id, row.path)) {
          target = { owner: section.owner, node, volume: row }
          break outer
        }
      }
    }
  }
  if (!target) return
  openUsers[target.owner] = true
  if (target.node) openNodes[target.node.id] = true
  if (target.volume) openVolumes[volumeStateKey(target.node.id, target.volume.path)] = true
  scrollToId(hash, 'center')
}

function persistMeshCache() {
  saveMeshCache(props.user, {
    nodes: nodes.value,
    storage: storage.value,
    users: users.value,
    meshStatus: meshStatus.value,
    latestRelease: latestRelease.value,
  })
}

async function loadUpdates() {
  try {
    latestRelease.value = await api.versionCheck()
  } catch {
    // GitHub may be unreachable; keep the last known release
  }
  persistMeshCache()
}

async function refresh(silent = true) {
  try {
    // Fetch independent sources together so one slow query does not make the
    // Mesh page wait serially for nodes, quota, users and warnings.
    const results = await Promise.allSettled([
      api.nodes(),
      api.users(),
      api.storageSummary(),
      api.mesh(),
      api.meshStatus(),
    ])
    for (const result of results) {
      if (result.status === 'rejected' && result.reason?.status === 401) {
        emit('logout')
        return
      }
    }
    const [nodesResult, usersResult, storageResult, meshResult, statusResult] = results
    if (nodesResult.status === 'fulfilled') {
      nodes.value = nodesResult.value?.nodes || []
    } else if (!silent) {
      error.value = nodesResult.reason?.message || 'Could not load nodes.'
    }
    if (usersResult.status === 'fulfilled') {
      users.value = usersResult.value?.users || []
    }
    if (storageResult.status === 'fulfilled') {
      storage.value = storageResult.value || null
    }
    if (meshResult.status === 'fulfilled') {
      mesh.value = meshResult.value?.mesh || null
    }
    if (statusResult.status === 'fulfilled') {
      meshStatus.value = statusResult.value || null
    }
    loading.value = false
    ensureExpansion()
    persistMeshCache()
    if (!silent) error.value = nodesResult.status === 'fulfilled' ? '' : error.value
    // Version lookup can wait on GitHub; do not block the mesh outline on it.
    void loadUpdates()
  } catch (err: any) {
    if (err.status === 401) {
      emit('logout')
      return
    }
    if (!silent) error.value = err.message
  } finally {
    loading.value = false
    ensureExpansion()
  }
}
async function upgradeOne(node: any) {
  upgradeBusy.value = node.id
  upgradeNotice.value = ''
  try {
    await api.upgradeNode(node.id, 'stable')
    upgradeNotice.value = `Upgrade requested for ${node.name || node.id}. The node restarts when the download finishes.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    upgradeBusy.value = ''
  }
}

async function upgradeOutdated() {
  const ids = outdatedNodes.value.map((d) => d.id)
  if (!ids.length) return
  upgradeBusy.value = 'all'
  upgradeNotice.value = ''
  try {
    const result = await api.upgradeNodes('stable', ids)
    upgradeNotice.value = `Upgrade requested for ${(result.requested || []).length} node(s).`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    upgradeBusy.value = ''
  }
}

const addVolumeOpen = ref(false)
const addVolume = reactive({ node_id: '', path: '', gib: 100, error: '', busy: false })
const editVolumeOpen = ref(false)
const editVolume = reactive({
  node_id: '',
  path: '',
  gib: 10,
  used_bytes: 0,
  error: '',
  busy: false,
})

const addVolumeNode = computed(
  () => ownedVolumeNodes.value.find((d: any) => d.id === addVolume.node_id) || null,
)

function closeAddVolume() {
  if (addVolume.busy) return
  addVolumeOpen.value = false
}

function closeEditVolume() {
  if (editVolume.busy) return
  editVolumeOpen.value = false
}

function openAddVolume(node: any = null) {
  const target =
    node && ownsNode(node) && node.desired?.enabled !== false
      ? node
      : ownedVolumeNodes.value[0]
  addVolume.node_id = target?.id || ''
  addVolume.path =
    target && (target.desired?.storage_volumes || []).length === 0
      ? defaultStoragePath(target)
      : ''
  addVolume.gib = 100
  addVolume.error = ''
  addVolume.busy = false
  addVolumeOpen.value = true
}

function onAddVolumeNodeChange() {
  const node = addVolumeNode.value as any
  if (!node) return
  addVolume.path =
    (node.desired?.storage_volumes || []).length === 0
      ? defaultStoragePath(node)
      : ''
}

function addVolumeDisabled(node: any): boolean {
  return node.desired?.enabled === false
}

function addVolumeTitle(node: any): string {
  if (node.desired?.enabled === false) return 'Enable the node before adding a volume'
  return 'Add a storage volume to this node'
}

async function submitAddVolume() {
  const node = ownedVolumeNodes.value.find((d: any) => d.id === addVolume.node_id)
  const path = addVolume.path.trim()
  const gib = Number(addVolume.gib)
  if (!node) {
    addVolume.error = 'Choose a node.'
    return
  }
  if (!path) {
    addVolume.error = 'Choose a folder.'
    return
  }
  if (!Number.isFinite(gib) || gib <= 0) {
    addVolume.error = 'Capacity must be greater than zero.'
    return
  }
  const existing = node.desired?.storage_volumes || []
  if (existing.some((v: any) => v.path === path)) {
    addVolume.error = 'That folder is already a volume on this node.'
    return
  }
  addVolume.busy = true
  addVolume.error = ''
  try {
    await api.updateNode(node.id, {
      ...node.desired,
      storage_volumes: [
        ...existing,
        { path, quota_bytes: Math.round(gib * GIB), owner: '' },
      ],
    })
    addVolumeOpen.value = false
    notice.value = `Added volume ${path} on ${node.id}.`
    await refresh()
  } catch (err: any) {
    addVolume.error = err.message
  } finally {
    addVolume.busy = false
  }
}

function openEditVolume(node: any, row: any) {
  editVolume.node_id = node.id
  editVolume.path = row.path
  editVolume.gib =
    Number(row.quota_bytes || 0) > 0
      ? Number((Number(row.quota_bytes) / GIB).toFixed(3))
      : 10
  editVolume.used_bytes = Number(row.used_bytes || 0)
  editVolume.error = ''
  editVolume.busy = false
  editVolumeOpen.value = true
}

async function submitEditVolume() {
  const node = nodes.value.find((d: any) => d.id === editVolume.node_id) as any
  const gib = Number(editVolume.gib)
  if (!node) {
    editVolume.error = 'Node no longer exists.'
    return
  }
  if (!Number.isFinite(gib) || gib <= 0) {
    editVolume.error = 'Capacity must be greater than zero.'
    return
  }
  const bytes = Math.round(gib * GIB)
  editVolume.busy = true
  editVolume.error = ''
  try {
    const desired: any = { ...(node.desired || {}) }
    desired.storage_volumes = (desired.storage_volumes || []).map((vol: any) =>
      vol.path === editVolume.path ? { ...vol, quota_bytes: bytes } : vol,
    )
    await api.updateNode(node.id, desired)
    editVolumeOpen.value = false
    notice.value = `Updated capacity for ${editVolume.path} on ${node.id}.`
    await refresh()
  } catch (err: any) {
    editVolume.error = err.message
  } finally {
    editVolume.busy = false
  }
}

async function removeVolumeFor(node: any, row: any) {
  if (!window.confirm(`Remove volume ${row.path} from ${node.id}?`)) return
  volumeBusy.value = `${node.id}:${row.path}`
  error.value = ''
  notice.value = ''
  try {
    const volumes = (node.desired?.storage_volumes || []).filter(
      (v: any) => v.path !== row.path,
    )
    await api.updateNode(node.id, { ...node.desired, storage_volumes: volumes })
    notice.value = `Removed volume ${row.path} from ${node.id}.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    volumeBusy.value = ''
  }
}

async function nodeAction(node: any, action: 'start' | 'stop' | 'restart') {
  error.value = ''
  notice.value = ''
  try {
    await api.nodeCommand(node.id, action)
    notice.value = `Requested ${action} on ${node.id}.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  }
}

function canOpenUserSettings(owner: string): boolean {
  return props.isAdmin || owner === props.user
}

function openUserSettings(owner: string) {
  if (!canOpenUserSettings(owner)) return
  if (!props.isAdmin) {
    emit('navigate', 'preferences')
    return
  }
  userSettings.open = true
  userSettings.username = owner
  userSettings.role = userRoles.value[owner] || 'member'
  userSettings.busy = false
  userSettings.error = ''
}

function closeUserSettings() {
  if (userSettings.busy) return
  userSettings.open = false
  userSettings.error = ''
}

async function saveUserSettings() {
  userSettings.busy = true
  userSettings.error = ''
  try {
    await api.updateUserRole(userSettings.username, userSettings.role)
    userRoles.value = { ...userRoles.value, [userSettings.username]: userSettings.role }
    notice.value = `${userSettings.username} is now ${userSettings.role === 'admin' ? 'Admin' : 'User'}.`
    userSettings.open = false
    await refresh()
  } catch (err: any) {
    userSettings.error = err.message
  } finally {
    userSettings.busy = false
  }
}

async function removeUserFromSettings() {
  const username = userSettings.username
  if (!window.confirm(`Delete user ${username}? Nodes owned by them will keep their owner label.`)) return
  userSettings.busy = true
  userSettings.error = ''
  try {
    await api.deleteUser(username)
    userSettings.open = false
    notice.value = `Deleted user ${username}.`
    await refresh()
  } catch (err: any) {
    userSettings.error = err.message
  } finally {
    userSettings.busy = false
  }
}

function openNodeLog(node: any) {
  logNodeId.value = node.id
}

function closeNodeLog() {
  logNodeId.value = null
}

function startEdit(node: any) {
  const d = node.desired
  editingId.value = node.id
  form.name = node.name || ''
  form.node_id = d.node_id
  form.owner = d.owner || 'default'
  form.location = d.location || 'default'
  const mapPosition = mapPositionOf(node)
  form.map_postal_code = mapPosition ? String(mapPosition.postal_code) : ''
  form.map_updated_at = mapPosition?.updated_at ?? null
  form.map_explicit = !!mapPosition
  form.storage_dir = d.storage_dir
  form.bind_host = d.bind_host
  form.bind_port = d.bind_port
  form.coordinator_url = d.coordinator_url || ''
  form.advertise_url = d.advertise_url || ''
  form.atrium_root = d.atrium_root || ''
  form.enabled = !!d.enabled
  form.ingress_kbps = Number(d.ingress_kbps || 0)
  form.egress_kbps = Number(d.egress_kbps || 0)
  notice.value = ''
  error.value = ''
}

function cancelEdit() {
  editingId.value = null
}

async function saveEdit(node: any) {
  error.value = ''
  notice.value = ''
  const port = Number(form.bind_port)
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    error.value = 'Port must be between 1 and 65535.'
    return
  }
  if (mapPositionError.value) {
    error.value = mapPositionError.value
    return
  }
  let mapPositionPayload: any = null
  if (hasMapPositionInput.value) {
    mapPositionPayload = {
      postal_code: normalizeMapPostalCode(form.map_postal_code) || form.map_postal_code.trim(),
    }
  }
  busyId.value = node.id
  try {
    await api.updateNode(node.id, {
      name: form.name,
      node_id: form.node_id,
      owner: form.owner,
      location: form.location,
      map_position: mapPositionPayload,
      storage_dir: form.storage_dir,
      quota_bytes: 0,
      bind_host: form.bind_host,
      bind_port: port,
      coordinator_url: form.coordinator_url,
      advertise_url: form.advertise_url,
      atrium_root: form.atrium_root,
      default_atrium_root: node.desired?.default_atrium_root || '~/Atrium',
      enabled: !!form.enabled,
      ingress_kbps: Math.max(0, Math.round(Number(form.ingress_kbps || 0))),
      egress_kbps: Math.max(0, Math.round(Number(form.egress_kbps || 0))),
      // Volumes are edited inside each node's Volumes section; preserve them here.
      personal_volumes: node.desired?.personal_volumes || [],
      storage_volumes: node.desired?.storage_volumes || [],
    })
    editingId.value = null
    notice.value = `Saved settings for ${node.id}. The node applies them within a few seconds.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    busyId.value = ''
  }
}

async function removeDevice(node: any) {
  if (!window.confirm(`Remove node ${node.id} from the control plane?`)) return
  busyId.value = node.id
  error.value = ''
  try {
    await api.deleteNode(node.id)
    notice.value = `Removed ${node.id}.`
    if (editingId.value === node.id) editingId.value = null
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    busyId.value = ''
  }
}

const newNodeOpen = ref(false)
const controlUrl =
  typeof window !== 'undefined' ? window.location.origin : 'http://mesh.example.com'
const joinMeshUrl = computed(() => mesh.value?.control_url || controlUrl)
const installScriptUrl = 'https://raw.githubusercontent.com/7e6i/atrium/main/install.sh'
const installScriptUrlWindows = 'https://raw.githubusercontent.com/7e6i/atrium/main/install.ps1'
const joinToken = computed(() => mesh.value?.join_token || '<join-token>')
const newNodeCommand = computed(
  () =>
    `curl -fsSL ${installScriptUrl} | sh -s -- \\\n` +
    `  --mesh-url ${joinMeshUrl.value} --owner ${props.user} \\\n` +
    `  --token ${joinToken.value} --location <location>`,
)
const newNodeCommandWindows = computed(
  () =>
    `# Run in PowerShell as Administrator\n` +
    `$env:ATRIUM_CONTROL_URL = "${joinMeshUrl.value}"\n` +
    `$env:ATRIUM_JOIN_TOKEN = "${joinToken.value}"\n` +
    `$env:ATRIUM_OWNER = "${props.user}"\n` +
    `$env:ATRIUM_LOCATION = "<location>"\n` +
    `irm ${installScriptUrlWindows} | iex`,
)
const coordinatorCommand = `curl -fsSL ${installScriptUrl} | sh -s -- \\\n  --owner ${props.user} --location <location> --entry-port 80`

let errorTimer: number | undefined
let noticeTimer: number | undefined
let upgradeNoticeTimer: number | undefined

function armDismiss(value: string, clear: () => void, timer: 'error' | 'notice' | 'upgrade'): void {
  if (timer === 'error') {
    if (errorTimer) window.clearTimeout(errorTimer)
    errorTimer = value ? window.setTimeout(clear, 8000) : undefined
  } else if (timer === 'notice') {
    if (noticeTimer) window.clearTimeout(noticeTimer)
    noticeTimer = value ? window.setTimeout(clear, 8000) : undefined
  } else {
    if (upgradeNoticeTimer) window.clearTimeout(upgradeNoticeTimer)
    upgradeNoticeTimer = value ? window.setTimeout(clear, 8000) : undefined
  }
}

watch(error, (value) => {
  toastOrder.error = value ? ++toastSeq : 0
  armDismiss(value, () => (error.value = ''), 'error')
})
watch(notice, (value) => {
  toastOrder.notice = value ? ++toastSeq : 0
  armDismiss(value, () => (notice.value = ''), 'notice')
})
watch(upgradeNotice, (value) => {
  toastOrder.upgrade = value ? ++toastSeq : 0
  armDismiss(value, () => (upgradeNotice.value = ''), 'upgrade')
})
watch(
  allWarnings,
  (warnings) => {
    const active = new Set(warnings)
    for (const key of Object.keys(warningOrder)) {
      if (!active.has(key)) {
        delete warningOrder[key]
        delete dismissedWarnings[key]
      }
    }
    for (const warning of warnings) {
      if (!(warning in warningOrder)) {
        warningOrder[warning] = ++toastSeq
        dismissedWarnings[warning] = false
      }
    }
  },
  { immediate: true },
)
type ToastItem = {
  key: string
  kind: 'ok' | 'warn' | 'bad'
  text: string
  order: number
  dismiss: () => void
}

const toastItems = computed<ToastItem[]>(() => {
  const items: ToastItem[] = []
  if (error.value) {
    items.push({
      key: 'error',
      kind: 'bad',
      text: error.value,
      order: toastOrder.error,
      dismiss: () => (error.value = ''),
    })
  }
  if (notice.value) {
    items.push({
      key: 'notice',
      kind: 'ok',
      text: notice.value,
      order: toastOrder.notice,
      dismiss: () => (notice.value = ''),
    })
  }
  if (upgradeNotice.value) {
    items.push({
      key: 'upgrade',
      kind: 'ok',
      text: upgradeNotice.value,
      order: toastOrder.upgrade,
      dismiss: () => (upgradeNotice.value = ''),
    })
  }
  for (const warning of allWarnings.value) {
    if (dismissedWarnings[warning]) continue
    items.push({
      key: `warning:${warning}`,
      kind: 'warn',
      text: warning,
      order: warningOrder[warning] || 0,
      dismiss: () => {
        dismissedWarnings[warning] = true
      },
    })
  }
  // Newest notification first; older ones move down as new ones arrive.
  return items.sort((a, b) => b.order - a.order)
})

watch(nodes, ensureExpansion, { deep: false })
watch(
  () => props.user,
  () => ensureExpansion(),
)

function refreshWhenVisible() {
  if (typeof document !== 'undefined' && document.hidden) return
  if (editingId.value === null && !busyId.value) refresh(true)
}

function onVisibilityChange() {
  if (typeof document !== 'undefined' && !document.hidden) refreshWhenVisible()
}

function onHashChange() {
  focusFromHash()
}

function onModalKeydown(event: KeyboardEvent) {
  if (event.key !== 'Escape') return
  if (userSettings.open) {
    event.preventDefault()
    closeUserSettings()
  } else if (editingId.value !== null) {
    event.preventDefault()
    cancelEdit()
  } else if (editVolumeOpen.value) {
    event.preventDefault()
    closeEditVolume()
  } else if (addVolumeOpen.value) {
    event.preventDefault()
    closeAddVolume()
  } else if (newNodeOpen.value) {
    event.preventDefault()
    newNodeOpen.value = false
  } else if (logNodeId.value !== null) {
    event.preventDefault()
    closeNodeLog()
  }
}

onMounted(async () => {
  ensureExpansion()
  focusFromHash()
  window.addEventListener('keydown', onModalKeydown)
  await refresh(false)
  pollTimer = setInterval(() => {
    if (editingId.value === null && !busyId.value) refresh(true)
  }, 3000)
  document.addEventListener('visibilitychange', onVisibilityChange)
  window.addEventListener('focus', refreshWhenVisible)
  window.addEventListener('hashchange', onHashChange)
})

onUnmounted(() => {
  window.removeEventListener('keydown', onModalKeydown)
  if (pollTimer) clearInterval(pollTimer)
  if (errorTimer) window.clearTimeout(errorTimer)
  if (noticeTimer) window.clearTimeout(noticeTimer)
  if (upgradeNoticeTimer) window.clearTimeout(upgradeNoticeTimer)
  document.removeEventListener('visibilitychange', onVisibilityChange)
  window.removeEventListener('focus', refreshWhenVisible)
  window.removeEventListener('hashchange', onHashChange)
})
</script>

<template>
  <div class="stack mesh-page">
    <TransitionGroup name="toast" tag="div" class="toast-stack" aria-live="polite">
      <div
        v-for="toast in toastItems"
        :key="toast.key"
        class="banner toast-banner"
        :class="toast.kind"
        :role="toast.kind === 'bad' ? 'alert' : 'status'"
      >
        <span class="toast-message">{{ toast.text }}</span>
        <button
          class="toast-close"
          type="button"
          aria-label="Dismiss notification"
          @click="toast.dismiss"
        >
          ×
        </button>
      </div>
    </TransitionGroup>

    <section class="mesh-summary" aria-label="Mesh summary">
      <div class="mesh-summary-facts">
        <span class="mesh-summary-brand">Mesh</span>
        <span><strong>Your data</strong> {{ formatBytes(selfAccount?.usage || 0) }} of {{ formatBytes(selfAccount?.baseline || 0) }} allowance</span>
        <span><strong>Nodes</strong> {{ nodesOnline }} online · {{ nodes.length }} total</span>
        <span v-if="outdatedNodes.length"><strong>Updates</strong> {{ outdatedNodes.length }} outdated</span>
      </div>
      <div class="btn-row">
        <button
          class="btn"
          type="button"
          :disabled="upgradeBusy !== '' || outdatedNodes.length === 0"
          :title="outdatedNodes.length === 0 ? 'All manageable nodes are up to date' : `Upgrade ${outdatedNodes.length} outdated node(s)`"
          @click="upgradeOutdated"
        >
          {{ upgradeBusy === 'all' ? 'Requesting…' : `Upgrade outdated (${outdatedNodes.length})` }}
        </button>
      </div>
      <div class="mesh-summary-meter">
        <StorageMeter
          label="Pool"
          :used="poolUsed"
          :capacity="poolCapacity"
          title="Pool usage of pool allowance"
        />
      </div>
    </section>

    <section v-if="loading" class="card">Loading mesh…</section>
    <section v-else-if="nodes.length === 0" class="card">
      <h2 class="card-title">No nodes registered yet</h2>
      <p class="card-desc">
        Use + New node to install Atrium on a machine. The node appears here with its storage
        volumes and joins the mesh automatically.
      </p>
    </section>

    <template v-else>
      <section
        v-for="section in ownerSections"
        :key="section.owner"
        :id="userAnchor(section.owner)"
        class="mesh-user-section"
      >
        <div
          class="mesh-user-head"
          role="button"
          tabindex="0"
          :aria-expanded="isUserOpen(section.owner)"
          @click="toggleUser(section.owner)"
          @keydown.enter.self.prevent="toggleUser(section.owner)"
          @keydown.space.self.prevent="toggleUser(section.owner)"
        >
          <span class="mesh-chevron" :class="{ open: isUserOpen(section.owner) }" aria-hidden="true">▸</span>
          <span class="mesh-user-title">
            <span class="mesh-user-name">
              <button
                v-if="canOpenUserSettings(section.owner)"
                class="mesh-name-btn mesh-user-name-btn"
                type="button"
                :title="props.isAdmin ? 'User settings' : 'Account preferences'"
                @click.stop="openUserSettings(section.owner)"
              >
                {{ section.owner }}
              </button>
              <span v-else>{{ section.owner }}</span>
              <span v-if="section.isSelf" class="pill">you</span>
            </span>
            <span class="mesh-user-sub">
              {{ section.nodes.length }} node(s) · {{ section.online }} online
              <template v-if="section.outdated"> · {{ section.outdated }} outdated</template>
            </span>
          </span>
          <span class="mesh-user-usage">
            <span>{{ formatBytes(section.usage) }} data of {{ formatBytes(section.baseline) }}</span>
            <span class="pill" :class="section.over ? 'bad' : 'good'">
              {{ section.over ? 'over allowance' : 'within allowance' }}
            </span>
            <button
              v-if="section.isSelf"
              class="btn btn-primary btn-xs"
              type="button"
              title="Add a node to your account"
              @click.stop="newNodeOpen = true"
            >
              + New node
            </button>
          </span>
          <div class="mesh-user-meter">
            <StorageMeter label="Volume" :used="section.volumeUsed" :capacity="section.volumeCapacity" />
          </div>
        </div>

        <div v-if="isUserOpen(section.owner)" class="mesh-user-body">
          <div v-if="section.nodes.length === 0" class="empty-state">
            <template v-if="section.isSelf">
              You don't own any nodes yet. Use + New node to add one.
            </template>
            <template v-else>No nodes owned by this user.</template>
          </div>

          <article
            v-for="node in section.nodes"
            :key="node.id"
            :id="nodeAnchor(node.id)"
            class="mesh-node"
          >
            <div
              class="mesh-node-head"
              role="button"
              tabindex="0"
              :aria-expanded="isNodeOpen(node.id)"
              @click="toggleNode(node.id)"
              @keydown.enter.self.prevent="toggleNode(node.id)"
              @keydown.space.self.prevent="toggleNode(node.id)"
            >
              <div class="mesh-node-toggle">
                <span class="mesh-chevron" :class="{ open: isNodeOpen(node.id) }" aria-hidden="true">▸</span>
                <span class="mesh-node-title">
                  <button
                    v-if="ownsNode(node)"
                    class="mesh-name-btn mesh-node-name"
                    type="button"
                    title="Edit node settings"
                    @click.stop="startEdit(node)"
                  >
                    {{ node.name || node.id }}
                  </button>
                  <span v-else class="mesh-node-name">{{ node.name || node.id }}</span>
                  <span class="mesh-node-sub">
                    {{ node.desired?.location || 'default' }} · last seen {{ lastSeen(node) }}
                  </span>
                </span>
                <span class="mesh-node-pills">
                  <span v-if="upgradePill(node)" class="pill warn" :title="upgradeStatus(node)?.text || 'Upgrade in progress'">
                    {{ upgradePill(node) }}
                  </span>
                  <span class="pill" :class="versionPillClass(node)" :title="versionPillTitle(node)">
                    v{{ nodeVersion(node) || '?' }}
                  </span>
                  <span
                    class="pill"
                    :class="node.online ? 'good' : 'bad'"
                    :title="node.online ? `Node agent heartbeat at ${lastSeen(node)}` : `Node agent last seen ${lastSeen(node)}`"
                  >{{ node.online ? 'Online' : 'Offline' }}</span>
                  <span v-if="volumesFor(node).length === 0" class="pill" title="No storage volumes configured">No storage</span>
                  <span
                    v-else-if="!node.status?.running"
                    class="pill bad"
                    title="The storage role is not running right now; the node agent retries automatically."
                  >Storage stopped</span>
                  <span v-if="!node.desired?.enabled" class="pill warn">Disabled</span>
                </span>
              </div>
              <div class="mesh-node-head-actions" @click.stop>
                <button
                  v-if="canManageNode(node)"
                  class="btn btn-xs"
                  type="button"
                  :disabled="upgradeDisabled(node)"
                  :title="upgradeButtonTitle(node)"
                  @click="upgradeOne(node)"
                >
                  {{ upgradeBusy === node.id ? 'Requesting…' : 'Upgrade' }}
                </button>
                <button
                  v-if="ownsNode(node)"
                  class="btn btn-primary btn-xs"
                  type="button"
                  :disabled="addVolumeDisabled(node)"
                  :title="addVolumeTitle(node)"
                  @click="openAddVolume(node)"
                >
                  + Add volume
                </button>
              </div>
              <div class="mesh-node-meter">
                <StorageMeter label="Volume" :used="nodeUsedBytes(node)" :capacity="nodeVolumeQuota(node)" />
              </div>
            </div>

            <div v-if="isNodeOpen(node.id)" class="mesh-node-body">
              <div v-if="node.status?.error" class="banner warn">{{ node.status.error }}</div>
              <div v-if="syncWarnings(node).length" class="banner warn">
                <div v-for="(warning, idx) in syncWarnings(node).slice(0, 5)" :key="idx">{{ warning }}</div>
              </div>

              <div class="node-meta">
                <span><strong>Location</strong> {{ node.desired?.location || 'default' }}</span>
                <span v-if="ownsNode(node)">
                  <strong>Map position</strong> {{ mapPositionLabel(node) }}
                </span>
                <span><strong>Last seen</strong> {{ lastSeen(node) }}</span>
                <template v-if="ownsNode(node)">
                  <span><strong>Node ID</strong> <code>{{ node.id }}</code></span>
                  <span><strong>Host</strong> <code>{{ node.hostname || 'unknown host' }}</code></span>
                  <span><strong>Storage</strong> <code>{{ node.desired?.storage_dir }}</code></span>
                  <span><strong>Coordinator</strong> <code>{{ node.desired?.coordinator_url }}</code></span>
                  <span><strong>Bind</strong> <code>{{ node.desired?.bind_host }}:{{ node.desired?.bind_port }}</code></span>
                  <span>
                    <strong>Limits</strong>
                    in {{ node.desired?.ingress_kbps || 0 }} · out {{ node.desired?.egress_kbps || 0 }} Kbps
                  </span>
                </template>
                <div v-if="canManageNode(node) || node.status?.log_tail" class="mesh-node-actions">
                  <button
                    v-if="node.status?.log_tail"
                    class="btn btn-xs"
                    type="button"
                    title="View this node's recent log"
                    @click="openNodeLog(node)"
                  >
                    Node log
                  </button>
                  <button
                    v-if="canManageNode(node)"
                    class="btn btn-xs"
                    type="button"
                    :disabled="!node.online"
                    title="Restart the node's storage role. It also restarts automatically after crashes or upgrades."
                    @click="nodeAction(node, 'restart')"
                  >
                    Restart
                  </button>
                  <button
                    v-if="ownsNode(node)"
                    class="btn btn-danger btn-xs"
                    type="button"
                    :disabled="busyId === node.id"
                    title="Remove this node from the mesh"
                    @click="removeDevice(node)"
                  >
                    Remove
                  </button>
                </div>
              </div>

              <div v-if="upgradeStatus(node)" class="progress-meta mesh-node-notice">
                <span :class="{ bad: upgradeStatus(node)?.tone === 'bad' }">
                  {{ upgradeStatus(node)?.text }}
                </span>
              </div>
              <div class="progress-meta mesh-node-notice">
                <span>Auto-upgrade: {{ autoUpgradeLabel(node) }}</span>
              </div>

              <div class="mesh-volumes">
                <div class="mesh-volumes-head">
                  <h4 class="mesh-volumes-title">
                    Volumes
                    <span class="hint">{{ volumesFor(node).length }}</span>
                  </h4>
                </div>

                <div v-if="volumesFor(node).length === 0" class="mesh-empty">
                  No storage volumes on this node.
                  <template v-if="ownsNode(node)"> Add one to contribute storage to the pool.</template>
                </div>
                <div v-else class="mesh-volume-list">
                  <div
                    v-for="row in volumesFor(node)"
                    :key="row.path"
                    :id="volumeAnchor(node.id, row.path)"
                    class="mesh-volume"
                  >
                    <div class="mesh-volume-head">
                      <div class="mesh-volume-title">
                        <button
                          v-if="ownsNode(node)"
                          class="mesh-name-btn mesh-volume-name"
                          type="button"
                          :disabled="volumeBusy !== ''"
                          :title="volumeBusy !== '' ? 'Another volume change is in progress' : 'Edit volume settings'"
                          @click.stop="openEditVolume(node, row)"
                        >
                          {{ row.name }}
                        </button>
                        <span v-else class="mesh-volume-name">{{ row.name }}</span>
                        <span v-if="ownsNode(node)" class="mesh-volume-path"><code>{{ row.path }}</code></span>
                      </div>
                      <div v-if="ownsNode(node)" class="btn-row">
                        <button
                          class="btn btn-danger btn-xs"
                          type="button"
                          :disabled="volumeBusy !== ''"
                          :title="volumeBusy !== '' ? 'Another volume change is in progress' : 'Remove this volume from the node'"
                          @click="removeVolumeFor(node, row)"
                        >
                          Remove
                        </button>
                      </div>
                    </div>
                    <div class="mesh-volume-meter">
                      <StorageMeter
                        label="Volume"
                        :used="Number(row.used_bytes || 0)"
                        :capacity="Number(row.quota_bytes || 0)"
                      />
                    </div>
                  </div>
                </div>
              </div>

            </div>
          </article>
        </div>
      </section>
    </template>

    <div v-if="userSettings.open" class="modal-backdrop">
      <div class="modal">
        <div class="modal-head">
          <h2 class="card-title">User settings — {{ userSettings.username }}</h2>
        </div>
        <form class="modal-form" @submit.prevent="saveUserSettings">
          <div class="modal-body">
            <div v-if="userSettings.error" class="banner bad">{{ userSettings.error }}</div>
            <div class="field">
              <label for="mesh-user-role">Role</label>
              <select id="mesh-user-role" v-model="userSettings.role" class="role-select" :disabled="userSettings.busy">
                <option value="member">User</option>
                <option value="admin">Admin</option>
              </select>
              <span class="hint">Users own nodes and volumes. Administrators can also manage users and mesh settings.</span>
            </div>
          </div>
          <div class="modal-foot">
            <button
              v-if="userSettings.username !== props.user"
              class="btn btn-danger"
              type="button"
              :disabled="userSettings.busy"
              @click="removeUserFromSettings"
            >
              Remove user
            </button>
            <span v-else></span>
            <div class="modal-actions">
              <button class="btn" type="button" :disabled="userSettings.busy" @click="closeUserSettings">
                Cancel
                <span class="dialog-shortcut"><span class="dialog-dot">·</span> ESC</span>
              </button>
              <button class="btn btn-primary" type="submit" :disabled="userSettings.busy">
                {{ userSettings.busy ? 'Saving…' : 'Save' }}
                <span class="dialog-shortcut">
                  <span class="dialog-dot">·</span>
                  <svg class="dialog-return-icon" viewBox="0 0 16 16" aria-hidden="true">
                    <path d="M9 4 4 8l5 4" />
                    <path d="M4 8h6a3 3 0 0 1 3 3v1" />
                  </svg>
                </span>
              </button>
            </div>
          </div>
        </form>
      </div>
    </div>

    <div v-if="logNode" class="modal-backdrop">
      <div class="modal log-modal">
        <div class="modal-head">
          <h2 class="card-title">Node log — {{ logNode.name || logNode.id }}</h2>
        </div>
        <div class="modal-body">
          <pre v-if="logNode.status?.log_tail" class="log-box">{{ logNode.status.log_tail }}</pre>
          <div v-else class="empty-state">No node log is available yet.</div>
        </div>
        <div class="modal-foot">
          <span></span>
          <div class="modal-actions">
            <button class="btn" type="button" @click="closeNodeLog">
              Close
              <span class="dialog-shortcut"><span class="dialog-dot">·</span> ESC</span>
            </button>
          </div>
        </div>
      </div>
    </div>

    <div v-if="editingNode" class="modal-backdrop">
      <div class="modal node-edit-modal">
        <div class="modal-head">
          <h2 class="card-title">Edit node settings — {{ editingNode.name || editingNode.id }}</h2>
        </div>
        <form class="node-edit-form modal-form" @submit.prevent="saveEdit(editingNode)">
          <div class="modal-body">
            <div class="form-grid">
              <div class="field span-2">
                <label :for="`name-${editingNode.id}`">Node name</label>
                <input :id="`name-${editingNode.id}`" v-model.trim="form.name" type="text" placeholder="Friendly name shown in the UI" />
              </div>
              <div class="field">
                <label :for="`node-id-${editingNode.id}`">Node ID (coordinator)</label>
                <input :id="`node-id-${editingNode.id}`" v-model.trim="form.node_id" type="text" required />
              </div>
              <div class="field">
                <label :for="`owner-${editingNode.id}`">Owner</label>
                <input :id="`owner-${editingNode.id}`" v-model.trim="form.owner" type="text" list="owner-users" required />
                <datalist id="owner-users">
                  <option v-for="u in users" :key="u" :value="u"></option>
                </datalist>
              </div>
              <div class="field">
                <label :for="`atrium-root-${editingNode.id}`">Atrium root</label>
                <input :id="`atrium-root-${editingNode.id}`" v-model.trim="form.atrium_root" type="text" placeholder="e.g. ~/Atrium or C:\Users\you\Atrium" spellcheck="false" />
                <span class="hint">Leave empty until set up, or use Set up Atrium on the Atrium page. Additional roots live in atrium_roots.</span>
              </div>
              <div class="field">
                <label :for="`location-${editingNode.id}`">Location / failure domain</label>
                <input
                  :id="`location-${editingNode.id}`"
                  v-model.trim="form.location"
                  type="text"
                  required
                  list="location-zip-suggestions"
                  placeholder="e.g. 10001 or home-apartment"
                  autocomplete="postal-code"
                  spellcheck="false"
                  maxlength="24"
                  @blur="normalizeLocationInput"
                />
                <datalist id="location-zip-suggestions">
                  <option v-for="zip in zipSuggestions" :key="zip" :value="zip"></option>
                </datalist>
                <span class="hint">
                  Stable placement / failure-domain label used for replica placement and
                  grouping (usually a ZIP/postal code). ZIP+4 like
                  <code>10001-1234</code> is normalized to <code>10001</code>, and
                  <code>10001, US</code> is accepted. Legacy values such as <code>laptop</code>
                  or <code>default</code> stay editable; they appear as unlocated on the map
                  unless a map position is set below.
                </span>
                <span v-if="locationHint" class="hint bad">{{ locationHint }}</span>
              </div>
              <div class="field span-2 map-position-field">
                <label :for="`map-postal-${editingNode.id}`">Map position ZIP (separate from location)</label>
                <div class="map-position-inputs">
                  <div class="field">
                    <input
                      :id="`map-postal-${editingNode.id}`"
                      v-model.trim="form.map_postal_code"
                      type="text"
                      list="map-position-zip-suggestions"
                      placeholder="e.g. 10001 or 10001-1234"
                      autocomplete="postal-code"
                      spellcheck="false"
                      maxlength="16"
                      @input="mapPositionInputChanged"
                      @blur="normalizeMapPostalInput"
                    />
                  </div>
                  <datalist id="map-position-zip-suggestions">
                    <option v-for="zip in zipSuggestions" :key="`map-${zip}`" :value="zip"></option>
                  </datalist>
                  <div v-if="hasMapPositionInput" class="btn-row map-position-actions">
                    <button class="btn btn-xs" type="button" @click="clearMapPosition">
                      Clear map position
                    </button>
                  </div>
                </div>
                <span class="hint">
                  Where this node's marker is drawn on the Map page. Independent of the
                  location / failure domain above: a laptop that travels can update this
                  without changing where replicas are placed. Enter a valid ZIP code, or a
                  ZIP+4 such as <code>10001-1234</code> for an additional specifying suffix.
                  The marker is geocoded approximately.
                </span>
                <div v-if="mapPositionError" class="hint bad">{{ mapPositionError }}</div>
                <div v-if="form.map_explicit || hasMapPositionInput" class="hint">
                  Source: {{ describeMapSource('postal') }}
                  <template v-if="form.map_updated_at">
                    · updated {{ new Date(Number(form.map_updated_at) * 1000).toLocaleString() }}
                  </template>
                </div>
                <div v-else class="hint">
                  No explicit map position: the Map page falls back to geocoding the
                  location/ZIP.
                </div>
              </div>
              <div class="field span-2">
                <label :for="`storage-dir-${editingNode.id}`">Default storage path on node</label>
                <input :id="`storage-dir-${editingNode.id}`" v-model.trim="form.storage_dir" type="text" required spellcheck="false" />
                <span class="hint">Suggested path for the node's first volume; volumes are managed in the node's Volumes section on this page.</span>
              </div>
              <div class="field">
                <label :for="`bind-host-${editingNode.id}`">Bind host</label>
                <input :id="`bind-host-${editingNode.id}`" v-model.trim="form.bind_host" type="text" required />
              </div>
              <div class="field">
                <label :for="`bind-port-${editingNode.id}`">Bind port</label>
                <input :id="`bind-port-${editingNode.id}`" v-model.number="form.bind_port" type="number" min="1" max="65535" required />
              </div>
              <div class="field span-2">
                <label :for="`coord-${editingNode.id}`">Coordinator URL</label>
                <input :id="`coord-${editingNode.id}`" v-model.trim="form.coordinator_url" type="text" spellcheck="false" />
              </div>
              <div class="field span-2">
                <label :for="`advertise-${editingNode.id}`">Advertised node URL (optional)</label>
                <input :id="`advertise-${editingNode.id}`" v-model.trim="form.advertise_url" type="text" spellcheck="false" />
              </div>
              <div class="field">
                <label :for="`ingress-${editingNode.id}`">Ingress limit (Kbps, 0 = unlimited)</label>
                <input :id="`ingress-${editingNode.id}`" v-model.number="form.ingress_kbps" type="number" min="0" step="1" />
              </div>
              <div class="field">
                <label :for="`egress-${editingNode.id}`">Egress limit (Kbps, 0 = unlimited)</label>
                <input :id="`egress-${editingNode.id}`" v-model.number="form.egress_kbps" type="number" min="0" step="1" />
              </div>
              <div class="span-2">
                <label class="checkbox-row">
                  <input v-model="form.enabled" type="checkbox" />
                  Node enabled (Atrium runs the node on this machine)
                </label>
              </div>
            </div>

            <p class="hint" style="margin-top: 14px">
              Personal and storage volumes are managed in this node's
              <strong>Volumes</strong> section.
            </p>
          </div>
          <div class="modal-foot">
            <span class="hint">Changes apply on the node's next heartbeat.</span>
            <div class="modal-actions">
              <button class="btn" type="button" @click="cancelEdit">
                Cancel
                <span class="dialog-shortcut"><span class="dialog-dot">·</span> ESC</span>
              </button>
              <button class="btn btn-primary" type="submit" :disabled="busyId === editingNode.id">
                {{ busyId === editingNode.id ? 'Saving…' : 'Save' }}
                <span class="dialog-shortcut">
                  <span class="dialog-dot">·</span>
                  <svg class="dialog-return-icon" viewBox="0 0 16 16" aria-hidden="true">
                    <path d="M9 4 4 8l5 4" />
                    <path d="M4 8h6a3 3 0 0 1 3 3v1" />
                  </svg>
                </span>
              </button>
            </div>
          </div>
        </form>
      </div>
    </div>

    <div v-if="addVolumeOpen" class="modal-backdrop">
      <div class="modal">
        <div class="modal-head">
          <h2 class="card-title">Add Volume</h2>
        </div>
        <form class="modal-form" @submit.prevent="submitAddVolume">
        <div class="modal-body">
          <div v-if="addVolume.error" class="banner bad">{{ addVolume.error }}</div>
          <div class="field">
            <label for="vol-node">Node</label>
            <select id="vol-node" v-model="addVolume.node_id" @change="onAddVolumeNodeChange">
              <option v-for="d in ownedVolumeNodes" :key="d.id" :value="d.id">
                {{ d.name || d.id }}
              </option>
            </select>
          </div>
          <div class="field">
            <label for="vol-path">Folder / path</label>
            <div class="input-row">
              <input
                id="vol-path"
                v-model.trim="addVolume.path"
                type="text"
                spellcheck="false"
                :placeholder="addVolumeNode ? defaultStoragePath(addVolumeNode) : '~/atrium-data'"
              />
            </div>
            <span class="hint" v-if="addVolumeNode">
              Default path for this node: <code>{{ defaultStoragePath(addVolumeNode) }}</code>.
              The first volume starts there; later volumes can use any path.
            </span>
          </div>
          <div class="field">
            <label for="vol-capacity">Capacity (GiB)</label>
            <input id="vol-capacity" v-model.number="addVolume.gib" type="number" min="0.1" step="any" />
            <span class="hint">≈ {{ formatBytes(Math.round(Number(addVolume.gib || 0) * GIB)) }}</span>
          </div>
        </div>
        <div class="modal-foot">
          <span></span>
          <div class="modal-actions">
            <button class="btn" type="button" :disabled="addVolume.busy" @click="closeAddVolume">
              Cancel
              <span class="dialog-shortcut"><span class="dialog-dot">·</span> ESC</span>
            </button>
            <button class="btn btn-primary" type="submit" :disabled="addVolume.busy">
              {{ addVolume.busy ? 'Adding…' : 'Add volume' }}
              <span class="dialog-shortcut">
                <span class="dialog-dot">·</span>
                <svg class="dialog-return-icon" viewBox="0 0 16 16" aria-hidden="true">
                  <path d="M9 4 4 8l5 4" />
                  <path d="M4 8h6a3 3 0 0 1 3 3v1" />
                </svg>
              </span>
            </button>
          </div>
        </div>
        </form>
      </div>
    </div>

    <div v-if="editVolumeOpen" class="modal-backdrop">
      <div class="modal">
        <div class="modal-head">
          <h2 class="card-title">Edit Volume</h2>
        </div>
        <form class="modal-form" @submit.prevent="submitEditVolume">
        <div class="modal-body">
          <div v-if="editVolume.error" class="banner bad">{{ editVolume.error }}</div>
          <div class="field">
            <label>Volume</label>
            <div class="hint" style="margin: 0">
              <code>{{ editVolume.path }}</code> on <strong>{{ editVolume.node_id }}</strong>
            </div>
          </div>
          <div class="field">
            <label for="vol-edit-capacity">Capacity (GiB)</label>
            <input id="vol-edit-capacity" v-model.number="editVolume.gib" type="number" min="0.1" step="any" />
            <span class="hint">
              ≈ {{ formatBytes(Math.round(Number(editVolume.gib || 0) * GIB)) }} ·
              used {{ formatBytes(editVolume.used_bytes) }}
            </span>
            <span v-if="Number(editVolume.gib || 0) * GIB < editVolume.used_bytes" class="hint bad">
              New capacity is below the space already used; backups will pause until usage drops or the capacity is raised.
            </span>
          </div>
        </div>
        <div class="modal-foot">
          <span></span>
          <div class="modal-actions">
            <button class="btn" type="button" :disabled="editVolume.busy" @click="closeEditVolume">
              Cancel
              <span class="dialog-shortcut"><span class="dialog-dot">·</span> ESC</span>
            </button>
            <button class="btn btn-primary" type="submit" :disabled="editVolume.busy">
              {{ editVolume.busy ? 'Saving…' : 'Save' }}
              <span class="dialog-shortcut">
                <span class="dialog-dot">·</span>
                <svg class="dialog-return-icon" viewBox="0 0 16 16" aria-hidden="true">
                  <path d="M9 4 4 8l5 4" />
                  <path d="M4 8h6a3 3 0 0 1 3 3v1" />
                </svg>
              </span>
            </button>
          </div>
        </div>
        </form>
      </div>
    </div>

    <div v-if="newNodeOpen" class="modal-backdrop">
      <div class="modal">
        <div class="modal-head">
          <h2 class="card-title">New node</h2>
        </div>
        <div class="modal-body">
          <p class="card-desc">
            On the new machine (joined to your tailnet), run the installer. It writes the node config, joins the rqlite cluster and starts the full node stack.
            It registers the machine, keeps a local storage node and backs up its Atrium root.
          </p>
          <h3 class="card-title" style="font-size: 13px; margin-bottom: 6px">Linux / macOS</h3>
          <CodeBlock :code="newNodeCommand" />
          <h3 class="card-title" style="font-size: 13px; margin: 14px 0 6px">Windows</h3>
          <CodeBlock :code="newNodeCommandWindows" />
          <p class="hint" style="margin-top: 10px">
            Mesh: <code>{{ joinMeshUrl }}</code> · owner <code>{{ props.user }}</code>.
            Replace <code>&lt;location&gt;</code> with that machine's location / failure
            domain label, usually a ZIP/postal code (for example <code>10001</code>).
            The marker location is set separately as a Map position ZIP on this page.
          </p>
          <p class="hint">
            Flags: <code>--role node</code> joins this mesh and contributes storage;
            <code>--mesh-url</code> is the mesh above; <code>--owner</code> is the account
            that owns the machine; <code>--location</code> groups machines in the same place.
            On Windows the same values are passed as <code>ATRIUM_CONTROL_URL</code>,
            <code>ATRIUM_JOIN_TOKEN</code>, <code>ATRIUM_OWNER</code> and
            <code>ATRIUM_LOCATION</code>.
          </p>
          <p class="hint">
            Encryption is automatic: once the node is owned by your account, its data key
            is delivered automatically when you are signed in. There are no key files to
            copy.
          </p>
          <p class="hint" style="margin-top: 12px">
            To host the mesh itself (rqlite + control plane + coordinator + entrypoint,
            no storage), use the coordinator role instead:
          </p>
          <CodeBlock :code="coordinatorCommand" />
        </div>
        <div class="modal-foot">
          <span></span>
          <div class="modal-actions">
            <button class="btn" type="button" @click="newNodeOpen = false">
              Close
              <span class="dialog-shortcut"><span class="dialog-dot">·</span> ESC</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.toast-stack {
  position: fixed;
  top: 16px;
  left: 50%;
  z-index: 1200;
  display: grid;
  gap: 8px;
  width: min(720px, calc(100vw - 32px));
  transform: translateX(-50%);
  pointer-events: none;
}

.banner.toast-banner {
  align-items: flex-start;
  justify-content: space-between;
  margin: 0;
  padding: 10px 12px 10px 14px;
  background-color: var(--panel-strong);
  box-shadow: var(--shadow);
  pointer-events: auto;
}

.banner.toast-banner.ok {
  background-color: var(--panel-strong);
  border-color: rgba(52, 211, 153, 0.45);
}

.banner.toast-banner.bad {
  background-color: var(--panel-strong);
  border-color: rgba(248, 113, 113, 0.45);
}

.banner.toast-banner.warn {
  background-color: var(--panel-strong);
  border-color: rgba(251, 191, 36, 0.5);
}

.toast-enter-active,
.toast-leave-active {
  transition: opacity 0.18s ease, transform 0.18s ease;
}

.toast-enter-from,
.toast-leave-to {
  opacity: 0;
  transform: translateY(-8px);
}

.toast-move {
  transition: transform 0.2s ease;
}

.toast-message {
  flex: 1 1 auto;
  min-width: 0;
}

.toast-close {
  flex: 0 0 auto;
  display: inline-grid;
  place-items: center;
  width: 22px;
  height: 22px;
  padding: 0;
  border: 0;
  border-radius: 6px;
  background: transparent;
  color: inherit;
  font-size: 18px;
  line-height: 1;
  cursor: pointer;
  opacity: 0.75;
}

.toast-close:hover,
.toast-close:focus-visible {
  opacity: 1;
  background: rgba(255, 255, 255, 0.08);
}

.toast-close:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 1px;
}
</style>
