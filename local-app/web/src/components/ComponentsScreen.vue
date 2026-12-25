<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api } from '../api'
import { loadProfiles, currentOriginUrl } from '../connections'

const props = defineProps({
  user: { type: String, required: true },
  isAdmin: { type: Boolean, default: false },
})

const loading = ref(true)
const error = ref('')
const notice = ref('')
const busy = ref('')
const local = ref<any>(null)
const localError = ref('')
const components = ref<any[]>([])
const nodes = ref<any[]>([])
const rqlite = ref<any>(null)
const profiles = ref(loadProfiles())
const currentUrl = currentOriginUrl()

const COMPONENT_NAMES = [
  'client',
  'storage',
  'server',
  'gui',
  'client-dev',
  'storage-dev',
  'server-dev',
]

const COMPONENT_LABELS: Record<string, string> = {
  client: 'Client',
  storage: 'Storage',
  server: 'Server',
  gui: 'GUI app',
  'client-dev': 'Client (dev)',
  'storage-dev': 'Storage (dev)',
  'server-dev': 'Server (dev)',
}

function componentLabel(name: string): string {
  return COMPONENT_LABELS[name] || name
}

function statusSummary(comp: any): string {
  const s = comp?.status || {}
  const parts: string[] = []
  if (Array.isArray(s.volumes) && s.volumes.length) {
    parts.push(`${s.volumes.length} volume${s.volumes.length === 1 ? '' : 's'}`)
  }
  if (s.listen) parts.push(`listen ${s.listen}`)
  if (s.server_url) parts.push(s.server_url)
  if (s.control_url) parts.push(s.control_url)
  else if (s.coordinator_url) parts.push(s.coordinator_url)
  if (Array.isArray(s.volume_sync) && s.volume_sync.length) {
    const errors = s.volume_sync.filter((v: any) => v.state === 'error').length
    parts.push(errors ? `${errors} sync error(s)` : 'sync ok')
  }
  return parts.join(' · ')
}

function formatSeen(ts: number): string {
  if (!ts) return 'never'
  const age = Math.max(0, Math.round(Date.now() / 1000 - ts))
  if (age < 2) return 'just now'
  if (age < 60) return `${age}s ago`
  if (age < 3600) return `${Math.round(age / 60)}m ago`
  return new Date(ts * 1000).toLocaleString()
}

async function refresh() {
  loading.value = true
  error.value = ''
  local.value = null
  localError.value = ''
  const results = await Promise.allSettled([
    api.clientComponents(),
    api.components(),
    api.nodes(),
    props.isAdmin ? api.adminRqlite() : Promise.reject(new Error('not admin')),
  ])
  const [localRes, componentsRes, nodesRes, rqliteRes] = results
  if (localRes.status === 'fulfilled') {
    local.value = localRes.value
  } else {
    localError.value =
      localRes.reason?.message || 'Local component API is not available on this connection.'
  }
  if (componentsRes.status === 'fulfilled') {
    components.value = componentsRes.value?.components || []
  } else {
    components.value = []
    error.value =
      componentsRes.reason?.message || 'Could not load the component heartbeat registry.'
  }
  if (nodesRes.status === 'fulfilled') {
    nodes.value = nodesRes.value?.nodes || []
  } else if (!error.value) {
    error.value = nodesRes.reason?.message || 'Could not load mesh nodes.'
  }
  if (rqliteRes.status === 'fulfilled') {
    rqlite.value = rqliteRes.value
  }
  loading.value = false
}

async function componentAction(comp: any, action: 'restart' | 'update') {
  const key = `${comp.node_id}:${comp.component}`
  busy.value = key
  error.value = ''
  notice.value = ''
  try {
    await api.componentCommand(comp.node_id, comp.component, action)
    notice.value = `Queued ${action} for ${componentLabel(comp.component)} on ${comp.node_id}; it is applied on the next heartbeat.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    busy.value = ''
  }
}

function openConnection(url: string) {
  window.location.href = url
}

onMounted(refresh)
</script>

<template>
  <div class="shell">
    <div class="stack">
      <div class="volumes-head">
        <div>
          <h2 class="card-title">Components</h2>
          <p class="card-desc">
            Servers, storage, clients and GUI installations. Running components report health,
            version, channel and volumes on their heartbeat; administrators can restart or update
            them here.
          </p>
        </div>
        <button class="btn" type="button" :disabled="loading" @click="refresh">
          {{ loading ? 'Refreshing…' : 'Refresh' }}
        </button>
      </div>

      <div v-if="error" class="banner bad">{{ error }}</div>
      <div v-if="notice" class="banner ok">{{ notice }}</div>

      <section class="card">
        <div class="card-head">
          <div>
            <h2 class="card-title">Registered components</h2>
            <p class="card-desc">
              Component heartbeats received by this mesh control plane.
            </p>
          </div>
        </div>
        <div v-if="components.length === 0" class="empty-state">
          No component heartbeats reported yet.
        </div>
        <div v-else class="user-list">
          <div
            v-for="comp in components"
            :key="`${comp.node_id}:${comp.component}`"
            class="user-row"
          >
            <div class="user-name">
              {{ componentLabel(comp.component) }}
              <span class="pill" :class="comp.online ? 'good' : 'bad'">
                {{ comp.online ? 'Online' : 'Offline' }}
              </span>
              <span class="pill">{{ comp.channel || 'stable' }}</span>
            </div>
            <span class="hint">
              {{ comp.node_id }} · {{ comp.hostname || 'unknown host' }} ·
              {{ comp.owner || 'default' }}
              <span v-if="comp.version"> · v{{ comp.version }}</span>
              · seen {{ formatSeen(comp.last_seen) }}
            </span>
            <span v-if="statusSummary(comp)" class="hint">{{ statusSummary(comp) }}</span>
            <div v-if="props.isAdmin" style="display: flex; gap: 6px">
              <button
                class="btn btn-xs"
                type="button"
                :disabled="busy === `${comp.node_id}:${comp.component}`"
                @click="componentAction(comp, 'restart')"
              >
                Restart
              </button>
              <button
                class="btn btn-xs"
                type="button"
                :disabled="busy === `${comp.node_id}:${comp.component}`"
                @click="componentAction(comp, 'update')"
              >
                Update
              </button>
            </div>
          </div>
        </div>
      </section>

      <section class="card">
        <div class="card-head">
          <div>
            <h2 class="card-title">Local installation</h2>
            <p class="card-desc">
              Components enabled on this device ({{ local?.channel || 'unknown channel' }}
              <span v-if="local?.version"> · v{{ local.version }}</span>).
            </p>
          </div>
        </div>
        <div v-if="!local" class="empty-state">
          {{ localError || 'Not connected to a local client daemon.' }}
        </div>
        <div v-else class="user-list">
          <div v-for="name in COMPONENT_NAMES" :key="name" class="user-row">
            <div class="user-name">
              {{ componentLabel(name) }}
              <span class="pill" :class="local.components?.[name] ? 'good' : ''">
                {{ local.components?.[name] ? 'Enabled' : 'Disabled' }}
              </span>
            </div>
            <span class="hint">{{ local.owner }} · {{ local.device_id }}</span>
          </div>
          <div class="hint" style="margin-top: 8px">
            Registry: <code>{{ local.registry_path }}</code>. Use
            <code>atrium components enable|disable &lt;component&gt;</code> on the machine to change
            services (dev instances are controlled by <code>atrium-dev components ...</code>).
          </div>
        </div>
      </section>

      <section class="card">
        <div class="card-head">
          <div>
            <h2 class="card-title">Mesh nodes</h2>
            <p class="card-desc">Registered nodes across this mesh.</p>
          </div>
        </div>
        <div v-if="nodes.length === 0" class="empty-state">No nodes registered.</div>
        <div v-else class="user-list">
          <div v-for="node in nodes" :key="node.id" class="user-row">
            <div class="user-name">
              {{ node.name || node.id }}
              <span class="pill" :class="node.online ? 'good' : 'bad'">{{
                node.online ? 'Online' : 'Offline'
              }}</span>
            </div>
            <span class="hint">
              {{ node.desired?.owner || 'default' }} · {{ node.desired?.location || 'default' }}
              <span v-if="node.version"> · v{{ node.version }}</span>
            </span>
            <span class="pill">{{ (node.desired?.storage_volumes || []).length }} volume(s)</span>
          </div>
        </div>
      </section>

      <section v-if="props.isAdmin && rqlite" class="card">
        <div class="card-head">
          <div>
            <h2 class="card-title">Metadata cluster</h2>
            <p class="card-desc">rqlite membership and quorum roles.</p>
          </div>
        </div>
        <div class="user-list">
          <div v-for="node in rqlite.nodes" :key="node.id" class="user-row">
            <div class="user-name">
              {{ node.id }}
              <span v-if="node.leader" class="pill good">Leader</span>
              <span class="pill" :class="node.voter ? 'good' : ''">{{
                node.voter ? 'Voting member' : 'Non-voting replica'
              }}</span>
            </div>
            <span class="hint">{{ node.addr }}</span>
          </div>
        </div>
        <div v-if="rqlite.warnings?.length" class="banner warn" style="margin-top: 10px">
          <div v-for="(w, i) in rqlite.warnings" :key="i">{{ w }}</div>
        </div>
      </section>

      <section class="card">
        <div class="card-head">
          <div>
            <h2 class="card-title">Connections</h2>
            <p class="card-desc">
              Switch between local production/development installs or remote meshes.
            </p>
          </div>
        </div>
        <div class="user-list">
          <div v-for="profile in profiles" :key="profile.url" class="user-row">
            <div class="user-name">
              {{ profile.name }}
              <span v-if="profile.url === currentUrl" class="pill good">Current</span>
            </div>
            <span class="hint"><code>{{ profile.url }}</code></span>
            <button
              class="btn btn-xs"
              type="button"
              :disabled="profile.url === currentUrl"
              @click="openConnection(profile.url)"
            >
              Open
            </button>
          </div>
        </div>
        <p class="hint" style="margin-top: 8px">Add or remove connections in Preferences.</p>
      </section>
    </div>
  </div>
</template>
