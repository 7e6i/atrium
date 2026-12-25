<script setup lang="ts">
import { computed, onMounted, reactive, ref, watch } from 'vue'
import { api } from '../api'
import CodeBlock from './CodeBlock.vue'

const props = defineProps({
  user: { type: String, required: true },
})
const emit = defineEmits(['logout'])

const users = ref<string[]>([])
const userRoles = ref<Record<string, string>>({})
const invites = ref<any[]>([])
const inviteRole = ref('member')
const inviteBusy = ref(false)
const mesh = ref<any>(null)
const meshStatus = ref<any>(null)
const loading = ref(true)
const error = ref('')
const notice = ref('')
const userBusy = ref(false)
const meshBusy = ref(false)
const rqlite = ref<any>(null)
const rqliteError = ref('')
const rqliteBusy = ref('')
const edgeNodes = ref<any[]>([])
const edgeBusy = ref('')
const addServerOpen = ref(false)
const serverEnrollment = ref<any>(null)
const serverEnrollmentBusy = ref(false)
const serverEnrollmentError = ref('')
const ingress = reactive({
  mode: 'none',
  hostname: '',
  public: false,
  backendsText: '',
})

let errorTimer: number | undefined
let noticeTimer: number | undefined

function armDismiss(value: string, clear: () => void, timer: 'error' | 'notice') {
  if (timer === 'error') {
    if (errorTimer) window.clearTimeout(errorTimer)
    errorTimer = value ? window.setTimeout(clear, 8000) : undefined
  } else {
    if (noticeTimer) window.clearTimeout(noticeTimer)
    noticeTimer = value ? window.setTimeout(clear, 8000) : undefined
  }
}

watch(error, (value) => armDismiss(value, () => (error.value = ''), 'error'))
watch(notice, (value) => armDismiss(value, () => (notice.value = ''), 'notice'))

async function refresh(silent = true) {
  try {
    const userResult = await api.users()
    users.value = userResult.users || []
    userRoles.value = userResult.roles || {}
    try {
      const inviteResult = await api.invites()
      invites.value = inviteResult.invites || []
    } catch {
      // invites are optional on older control planes
    }
    const meshResult = await api.mesh()
    mesh.value = meshResult.mesh || null
    const ing = mesh.value?.ingress || {}
    ingress.mode = ing.mode || 'none'
    ingress.hostname = ing.hostname || ''
    ingress.public = !!ing.public
    ingress.backendsText = Array.isArray(ing.backends) ? ing.backends.join('\n') : ''
    try {
      meshStatus.value = await api.meshStatus()
    } catch {
      // optional
    }
    try {
      const nodesResult = await api.nodes()
      edgeNodes.value = nodesResult.nodes || []
    } catch {
      // optional
    }
    try {
      rqlite.value = await api.adminRqlite()
      rqliteError.value = ''
    } catch (err: any) {
      if (err.status !== 401) rqliteError.value = err.message
    }
    if (!silent) error.value = ''
  } catch (err: any) {
    if (err.status === 401) {
      emit('logout')
      return
    }
    if (!silent) error.value = err.message
  } finally {
    loading.value = false
  }
}

async function createInvite() {
  error.value = ''
  notice.value = ''
  inviteBusy.value = true
  try {
    const result = await api.createInvite({ role: inviteRole.value })
    const inv = result.invite
    if (inv) {
      invites.value = [...invites.value, inv]
      notice.value = `Created ${inv.role} invite: ${inv.token}`
    }
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    inviteBusy.value = false
  }
}

async function revokeInvite(token: string) {
  if (!window.confirm('Revoke this invite code?')) return
  error.value = ''
  notice.value = ''
  try {
    await api.deleteInvite(token)
    invites.value = invites.value.filter((inv) => inv.token !== token)
    notice.value = 'Invite revoked.'
  } catch (err: any) {
    error.value = err.message
  }
}

function formatExpiry(ts: number): string {
  if (!ts) return 'unknown'
  return new Date(ts * 1000).toLocaleString()
}

const installScriptUrl = 'https://raw.githubusercontent.com/7e6i/atrium/main/install.sh'
const installScriptUrlWindows = 'https://raw.githubusercontent.com/7e6i/atrium/main/install.ps1'
const localOrigin = typeof window !== 'undefined' ? window.location.origin : 'http://mesh.example.com'
const addServerMeshUrl = computed(() => (mesh.value?.control_url || localOrigin).trim().replace(/\/+$/, ''))
const addServerJoinToken = computed(() => serverEnrollment.value?.token || '<enrollment-token>')
const addServerOwner = computed(() => serverEnrollment.value?.owner || '')
const addServerExpiry = computed(() =>
  serverEnrollment.value?.expires_at ? new Date(serverEnrollment.value.expires_at * 1000).toLocaleString() : '',
)
const addServerInstallCommand = `curl -fsSL ${installScriptUrl} | ATRIUM_SKIP_SETUP=1 sh`
const addServerCommand = computed(
  () =>
    `sudo ~/.local/bin/atrium setup --preset server \\\n` +
    `  --mesh-url ${addServerMeshUrl.value} --join-token ${addServerJoinToken.value}`,
)
const addServerInstallWindows = `$env:ATRIUM_SKIP_SETUP="1"; irm ${installScriptUrlWindows} | iex`
const addServerCommandWindows = computed(
  () =>
    `& "$env:LOCALAPPDATA\\atrium\\bin\\atrium.exe" setup --preset server ` +
    `--mesh-url ${addServerMeshUrl.value} --join-token ${addServerJoinToken.value}`,
)

async function openAddServer() {
  addServerOpen.value = true
  serverEnrollment.value = null
  serverEnrollmentError.value = ''
  serverEnrollmentBusy.value = true
  try {
    serverEnrollment.value = await api.createEnrollmentToken({})
  } catch (err: any) {
    serverEnrollmentError.value = err.message || 'Could not create an enrollment token.'
  } finally {
    serverEnrollmentBusy.value = false
  }
}

function roleName(role: string): string {
  return role === 'admin' ? 'Admin' : 'User'
}

async function changeRole(username: string, event: Event) {
  const select = event.target as HTMLSelectElement
  const role = select.value
  userBusy.value = true
  error.value = ''
  notice.value = ''
  try {
    await api.updateUserRole(username, role)
    userRoles.value = { ...userRoles.value, [username]: role }
    notice.value = `${username} is now ${roleName(role)}.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
    await refresh()
  } finally {
    userBusy.value = false
  }
}

async function removeUser(username: string) {
  if (!window.confirm(`Delete user ${username}? Nodes owned by them will keep their owner label.`)) return
  try {
    await api.deleteUser(username)
    notice.value = `Deleted user ${username}.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  }
}

async function saveIngress(rotateToken = false) {
  if (!mesh.value) return
  meshBusy.value = true
  error.value = ''
  notice.value = ''
  try {
    const backends = ingress.backendsText
      .split(/[\n,]+/)
      .map((s) => s.trim())
      .filter(Boolean)
    const body = {
      name: mesh.value.name || 'atrium',
      network_mode: mesh.value.network_mode || 'tailscale',
      control_url: mesh.value.control_url || '',
      coordinator_url: mesh.value.coordinator_url || '',
      services: mesh.value.services || {},
      peers: mesh.value.peers || {},
      auth_provider: mesh.value.auth_provider || 'local',
      public_url: mesh.value.public_url || '',
      tunnel: mesh.value.tunnel || {},
      rotate_token: rotateToken,
      ingress: {
        mode: ingress.mode,
        hostname: ingress.hostname,
        public: ingress.public,
        backends,
      },
    }
    const result = await api.saveMesh(body)
    mesh.value = result.mesh || mesh.value
    notice.value = rotateToken ? 'Mesh join token rotated.' : 'Mesh ingress saved.'
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    meshBusy.value = false
  }
}

async function setRqliteVoting(node: any) {
  const voter = !node.voter
  if (!voter && !window.confirm(`Make ${node.id} a non-voting rqlite replica?`)) return
  rqliteBusy.value = node.id
  rqliteError.value = ''
  notice.value = ''
  try {
    const result = await api.setRqliteRole(node.id, voter)
    rqlite.value = result.rqlite || rqlite.value
    notice.value = `${node.id} is now a ${voter ? 'voting member' : 'non-voting replica'}.`
    await refresh()
  } catch (err: any) {
    rqliteError.value = err.message
  } finally {
    rqliteBusy.value = ''
  }
}

function edgeEnabled(node: any): boolean {
  return !!node.desired?.edge_enabled
}

function edgeLabel(node: any): string {
  if (!edgeEnabled(node)) return 'Edge off'
  if (node.status?.edge?.error) return 'Edge error'
  if (node.status?.edge?.running) return 'Edge running'
  return 'Edge starting'
}

function edgeClass(node: any): string {
  if (!edgeEnabled(node)) return ''
  if (node.status?.edge?.error) return 'bad'
  if (node.status?.edge?.running) return 'good'
  return 'warn'
}

function edgeButtonDisabled(node: any): boolean {
  return edgeBusy.value !== '' || !node.online || node.desired?.enabled === false
}

function edgeButtonTitle(node: any): string {
  if (edgeBusy.value === node.id) return 'Saving Edge setting…'
  if (edgeBusy.value) return 'Another Edge update is in progress'
  if (!node.online) return 'Node is offline'
  if (node.desired?.enabled === false) return 'Enable the node first'
  return edgeEnabled(node)
    ? 'Disable the read-only Edge resolver on this node'
    : 'Enable the read-only Edge resolver on this node'
}

async function toggleEdge(node: any) {
  edgeBusy.value = node.id
  error.value = ''
  notice.value = ''
  try {
    const enabled = !edgeEnabled(node)
    await api.setNodeEdge(node.id, enabled, node.desired?.edge_bind || '0.0.0.0:8081')
    notice.value = `Edge resolver ${enabled ? 'enabled' : 'disabled'} on ${node.name || node.id}.`
    await refresh()
  } catch (err: any) {
    error.value = err.message
  } finally {
    edgeBusy.value = ''
  }
}

onMounted(() => {
  refresh(false)
})
</script>

<template>
  <div class="stack">
    <div v-if="error" class="banner bad">{{ error }}</div>
    <div v-if="notice" class="banner ok">{{ notice }}</div>

    <div class="volumes-head">
      <div>
        <h2 class="card-title">Server</h2>
        <p class="card-desc">Mesh settings, ingress configuration, user accounts and invites.</p>
      </div>
      <button
        class="btn btn-primary"
        type="button"
        :disabled="!mesh"
        @click="openAddServer"
      >
        + Add server
      </button>
    </div>

    <section class="card">
      <div class="card-head">
        <div>
          <h2 class="card-title">Users</h2>
          <p class="card-desc">Accounts that own nodes and volumes. New users join by creating an account with an invite code; administrators can change roles.</p>
        </div>
      </div>
      <div v-if="loading" class="empty-state">Loading users…</div>
      <div v-else-if="users.length === 0" class="empty-state">No users yet.</div>
      <div v-else class="user-list">
        <div v-for="u in users" :key="u" class="user-row">
          <div class="user-name">{{ u }}</div>
          <select
            class="role-select"
            :value="userRoles[u] || 'member'"
            :disabled="userBusy"
            :aria-label="`Role for ${u}`"
            @change="changeRole(u, $event)"
          >
            <option value="member">User</option>
            <option value="admin">Admin</option>
          </select>
          <button
            class="btn btn-danger btn-xs"
            type="button"
            :disabled="u === props.user || userBusy"
            :title="u === props.user ? 'You cannot remove your own account' : 'Delete user'"
            @click="removeUser(u)"
          >
            Remove
          </button>
        </div>
      </div>
    </section>

    <section class="card">
      <div class="card-head">
        <div>
          <h2 class="card-title">Invites</h2>
          <p class="card-desc">
            Invite codes let new users create their own account from the client onboarding screen.
            Each code can be used once and expires automatically.
          </p>
        </div>
        <div style="display: flex; gap: 6px; align-items: center">
          <select v-model="inviteRole" class="role-select" aria-label="Invite role" :disabled="inviteBusy">
            <option value="member">User</option>
            <option value="admin">Admin</option>
          </select>
          <button class="btn btn-primary" type="button" :disabled="inviteBusy" @click="createInvite">
            {{ inviteBusy ? 'Creating…' : '+ Create invite' }}
          </button>
        </div>
      </div>
      <div v-if="invites.length === 0" class="empty-state">No active invites.</div>
      <div v-else class="user-list">
        <div v-for="inv in invites" :key="inv.token" class="user-row">
          <div class="user-name">
            {{ inv.role === 'admin' ? 'Admin invite' : 'User invite' }}
            <span class="pill">expires {{ formatExpiry(inv.expires_at) }}</span>
          </div>
          <span class="hint">
            <code>{{ inv.token }}</code>
            <span v-if="inv.created_by"> · created by {{ inv.created_by }}</span>
          </span>
          <button class="btn btn-danger btn-xs" type="button" @click="revokeInvite(inv.token)">
            Revoke
          </button>
        </div>
      </div>
    </section>

    <section class="card">
      <div class="card-head">
        <div>
          <h2 class="card-title">Mesh &amp; ingress</h2>
          <p class="card-desc">
            Entry point mode for this mesh. Tailnet-only modes (none, tailnet-dns,
            tailnet-lb) keep password auth; public modes (public-edge,
            cloudflare-tunnel) require OIDC.
          </p>
        </div>
      </div>
      <form @submit.prevent="saveIngress(false)">
        <div class="form-grid">
          <div class="field">
            <label for="ingress-mode">Ingress mode</label>
            <select id="ingress-mode" v-model="ingress.mode">
              <option value="none">None (direct mesh/MagicDNS)</option>
              <option value="tailnet-dns">Tailnet DNS</option>
              <option value="tailnet-lb">Tailnet load balancer (atrium edge)</option>
              <option value="public-edge">Public edge (reverse proxy)</option>
              <option value="cloudflare-tunnel">Cloudflare Tunnel</option>
            </select>
          </div>
          <div class="field">
            <label for="ingress-host">Public / entry hostname</label>
            <input id="ingress-host" v-model.trim="ingress.hostname" type="text" placeholder="mesh.example.com" spellcheck="false" />
          </div>
          <div class="field span-2">
            <label for="ingress-backends">Ingress backends (one URL per line or comma-separated, optional)</label>
            <textarea id="ingress-backends" v-model="ingress.backendsText" rows="3" placeholder="http://node-a.tailnet.ts.net:7361" spellcheck="false"></textarea>
          </div>
          <label class="checkbox-row span-2">
            <input v-model="ingress.public" type="checkbox" />
            Public interface (requires OIDC auth provider)
          </label>
        </div>
        <div class="btn-row" style="margin-top: 12px">
          <button class="btn btn-primary" type="submit" :disabled="meshBusy || !mesh">
            {{ meshBusy ? 'Saving…' : 'Save ingress' }}
          </button>
          <button class="btn" type="button" :disabled="meshBusy || !mesh" @click="saveIngress(true)">
            Rotate join token
          </button>
        </div>
      </form>
      <div v-if="mesh" class="progress-meta" style="margin-top: 12px; display: block">
        <div><strong>Network mode:</strong> {{ mesh.network_mode }} · <strong>Auth:</strong> {{ mesh.auth_provider }}</div>
        <div style="margin-top: 4px">
          <strong>Join token:</strong> <code>{{ mesh.join_token }}</code>
        </div>
        <div v-if="meshStatus?.warnings?.length" class="banner warn" style="margin-top: 10px">
          <div v-for="(w, i) in meshStatus.warnings" :key="i">{{ w }}</div>
        </div>
      </div>
    </section>

    <section class="card">
      <div class="card-head">
        <div>
          <h2 class="card-title">RQLite metadata</h2>
          <p class="card-desc">
            Voting members count toward the metadata quorum; non-voting replicas keep a full copy and
            forward writes to the leader. Changes apply live without restarting nodes. Keep the voter
            count at 1 or an odd number (3, 5); an even count has less fault tolerance.
          </p>
        </div>
      </div>
      <div v-if="rqliteError" class="banner bad">{{ rqliteError }}</div>
      <div v-if="rqlite?.warnings?.length" class="banner warn" style="margin-bottom: 10px">
        <div v-for="(w, i) in rqlite.warnings" :key="i">{{ w }}</div>
      </div>
      <div v-if="!rqlite" class="empty-state">Loading rqlite membership…</div>
      <div v-else class="user-list">
        <div v-for="node in rqlite.nodes" :key="node.id" class="user-row">
          <div class="user-name">
            {{ node.id }}
            <span v-if="node.leader" class="pill good">Leader</span>
            <span class="pill" :class="node.voter ? 'good' : ''">
              {{ node.voter ? 'Voting member' : 'Non-voting replica' }}
            </span>
          </div>
          <span class="hint">{{ node.addr }}</span>
          <button
            class="btn btn-xs"
            type="button"
            :disabled="rqliteBusy !== ''"
            @click="setRqliteVoting(node)"
          >
            {{ rqliteBusy === node.id ? 'Saving…' : node.voter ? 'Make non-voting' : 'Make voting' }}
          </button>
        </div>
      </div>
      <div v-if="rqlite" class="progress-meta" style="margin-top: 12px; display: block">
        <div>
          <strong>Leader:</strong> {{ rqlite.leader || 'none' }}
          · <strong>Voters:</strong> {{ rqlite.voters }}
          · <strong>State:</strong> {{ rqlite.state || 'unknown' }}
        </div>
      </div>
    </section>

    <div v-if="addServerOpen" class="modal-backdrop" @click.self="addServerOpen = false">
      <div class="modal">
        <div class="modal-head">
          <h2 class="card-title">Add server</h2>
          <button class="btn" type="button" @click="addServerOpen = false">Close</button>
        </div>
        <div class="modal-body">
          <p class="card-desc">
            On the new server machine (joined to your tailnet), install the Atrium binary, then run
            setup with the mesh URL and the single-server enrollment token generated for your
            account. The new server joins the rqlite cluster as a non-voting replica, receives the
            existing mesh metadata, and is automatically owned by you.
          </p>
          <div v-if="serverEnrollmentError" class="banner bad" style="margin-top: 12px">
            {{ serverEnrollmentError }}
            <button class="btn btn-xs" type="button" @click="openAddServer">Retry</button>
          </div>
          <p v-if="serverEnrollmentBusy" class="hint" style="margin-top: 12px">
            Generating enrollment token for <strong>{{ props.user }}</strong>…
          </p>
          <template v-if="serverEnrollment">
            <p class="hint" style="margin-top: 12px">
              Enrollment token owner: <strong>{{ addServerOwner }}</strong>
              <span v-if="addServerExpiry"> · expires {{ addServerExpiry }}</span>
              · single-server claim
            </p>
            <h3 class="card-title" style="font-size: 13px; margin: 14px 0 6px">Linux / macOS</h3>
            <p class="hint" style="margin: 0 0 6px">1. Install the binary:</p>
            <CodeBlock :code="addServerInstallCommand" />
            <p class="hint" style="margin: 12px 0 6px">2. Join this mesh as a server:</p>
            <CodeBlock :code="addServerCommand" />
            <h3 class="card-title" style="font-size: 13px; margin: 16px 0 6px">Windows</h3>
            <p class="hint" style="margin: 0 0 6px">1. Install the binary (PowerShell):</p>
            <CodeBlock :code="addServerInstallWindows" />
            <p class="hint" style="margin: 12px 0 6px">2. Join this mesh as a server (elevated PowerShell):</p>
            <CodeBlock :code="addServerCommandWindows" />
            <p class="hint" style="margin-top: 12px">
              Mesh: <code>{{ addServerMeshUrl }}</code>
            </p>
            <p class="hint">
              Once the server is online, promote it from a non-voting rqlite replica to a voting member
              under <strong>RQLite metadata</strong> if you want it to count toward the metadata quorum.
              Keep the voter count at an odd number (1, 3, 5).
            </p>
          </template>
        </div>
        <div class="modal-foot">
          <span></span>
          <div class="modal-actions">
            <button class="btn" type="button" @click="addServerOpen = false">Close</button>
          </div>
        </div>
      </div>
    </div>

    <section class="card">
      <div class="card-head">
        <div>
          <h2 class="card-title">Edge resolver</h2>
          <p class="card-desc">
            Admin-only read-only resolver (port 8081) that returns active nodes' Tailscale IPs. It does
            not proxy the control plane.
          </p>
        </div>
      </div>
      <div v-if="edgeNodes.length === 0" class="empty-state">No nodes yet.</div>
      <div v-else class="user-list">
        <div v-for="node in edgeNodes" :key="node.id" class="user-row">
          <div class="user-name">
            {{ node.name || node.id }}
            <span class="pill" :class="edgeClass(node)">{{ edgeLabel(node) }}</span>
            <span class="pill" :class="node.online ? 'good' : 'bad'">{{ node.online ? 'Online' : 'Offline' }}</span>
          </div>
          <span class="hint">{{ node.desired?.location || 'default' }}</span>
          <button
            class="btn btn-xs"
            type="button"
            :disabled="edgeButtonDisabled(node)"
            :title="edgeButtonTitle(node)"
            @click="toggleEdge(node)"
          >
            {{ edgeBusy === node.id ? 'Saving…' : edgeEnabled(node) ? 'Disable edge' : 'Enable edge' }}
          </button>
        </div>
      </div>
    </section>
  </div>
</template>
