<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { api } from './api'
import AdminScreen from './components/AdminScreen.vue'
import ComponentsScreen from './components/ComponentsScreen.vue'
import AppNavbar from './components/AppNavbar.vue'
import LoginScreen from './components/LoginScreen.vue'
import MapScreen from './components/MapScreen.vue'
import MeshScreen from './components/MeshScreen.vue'
import PreferencesScreen from './components/PreferencesScreen.vue'
import ServerUrlEditor from './components/ServerUrlEditor.vue'
import UpgradeDialog from './components/UpgradeDialog.vue'
import SnapshotBrowser from './components/SnapshotBrowser.vue'
import { clearAllTreeCaches } from './treeCache'
import { clearAllMeshCaches } from './meshCache'
import { startVersionAutoRefresh } from './versionRefresh'
import { loadReleaseChannel } from './releaseChannel'

const auth = ref<any>(null)
const booting = ref(true)
const bootError = ref('')
const localClient = ref<any>(null)
const serverEditorOpen = ref(false)
const upgradeOpen = ref(false)
const reconnecting = ref(false)
const view = ref<'main' | 'preferences'>('main')
const activeTab = ref<'atrium' | 'mesh' | 'map' | 'admin' | 'components'>('atrium')
let authRetryTimer: ReturnType<typeof setTimeout> | null = null
let authAttempts = 0
let stopVersionAutoRefresh: (() => void) | null = null

const navActive = computed(() => (view.value === 'preferences' ? 'preferences' : activeTab.value))
const needsServerUrl = computed(
  () => !!localClient.value && !String(localClient.value.server_url || '').trim(),
)
function defaultTab(): 'atrium' {
  return 'atrium'
}

async function loadAuth() {
  if (authRetryTimer) {
    clearTimeout(authRetryTimer)
    authRetryTimer = null
  }
  if (!auth.value) booting.value = true
  bootError.value = ''
  try {
    auth.value = await api.me()
    authAttempts = 0
  } catch (error: any) {
    const unreachable = /unreachable/i.test(String(error?.message || ''))
    // A brief database leader election or startup retry answers 503/502; retry
    // quietly instead of dropping the user onto the login screen. An
    // unreachable upstream URL is not transient and should be shown immediately
    // with Retry / Change server controls.
    if (!unreachable && (error?.status === 503 || error?.status === 502)) {
      authAttempts += 1
      if (authAttempts <= 30) {
        authRetryTimer = setTimeout(loadAuth, 2000)
        return
      }
    }
    if (auth.value?.authenticated) return
    bootError.value = error.message
  } finally {
    if (!authRetryTimer) {
      booting.value = false
      if (typeof window !== 'undefined') {
        const authed = !!auth.value?.authenticated
        const onLogin = window.location.pathname.replace(/\/+$/, '') === '/login'
        if (!authed && !onLogin) history.replaceState({}, '', '/login')
        if (authed && onLogin) {
          history.replaceState({}, '', pathFor(defaultTab()))
        }
      }
      syncFromLocation()
    }
  }
}

function retryAuth() {
  authAttempts = 0
  loadAuth()
}

async function loadLocalClient() {
  try {
    localClient.value = await api.clientStatus()
  } catch {
    localClient.value = null
  }
}

async function openServerEditor() {
  if (!localClient.value) await loadLocalClient()
  if (localClient.value) serverEditorOpen.value = true
}

function reloadWhenClientReturns() {
  let attempts = 0
  const check = async () => {
    attempts += 1
    try {
      const response = await fetch('/api/client/health', { cache: 'no-store' })
      if (response.ok) {
        window.location.reload()
        return
      }
    } catch {
      // Client process is restarting.
    }
    if (attempts < 30) {
      window.setTimeout(check, 400)
      return
    }
    reconnecting.value = false
    bootError.value = 'The local client did not come back after saving the server URL. Restart the Atrium client service, then reload.'
    await loadLocalClient()
  }
  window.setTimeout(check, 1300)
}

async function onServerSaved(result: any) {
  serverEditorOpen.value = false
  if (result?.restarting) {
    reconnecting.value = true
    reloadWhenClientReturns()
    return
  }
  await loadLocalClient()
  await loadAuth()
}

function onAuthenticated(result: any) {
  auth.value = result
  view.value = 'main'
  activeTab.value = defaultTab()
  // A local client starts unconfigured; bind it to the authenticated account
  // so the service restarts into owner-scoped sync. Remote/server UIs ignore 404.
  const username = String(result?.username || '').trim()
  if (username) {
    api
      .clientConfigure({ owner: username })
      .then((res: any) => {
        if (res?.restarting) {
          reconnecting.value = true
          reloadWhenClientReturns()
        }
      })
      .catch(() => {})
  }
}

type RouteTarget = 'atrium' | 'mesh' | 'map' | 'admin' | 'components' | 'preferences' | 'login'
const ROUTES: Record<string, RouteTarget> = {
  '/': 'atrium',
  '/atrium': 'atrium',
  '/mesh': 'mesh',
  '/map': 'map',
  '/admin': 'admin',
  '/server': 'admin',
  '/components': 'components',
  '/preferences': 'preferences',
  '/login': 'login',
}

function pathFor(target: RouteTarget): string {
  return `/${target}`
}

function applyRoute(target: RouteTarget) {
  if (target === 'login') {
    view.value = 'main'
    return
  }
  if (target === 'preferences') {
    view.value = 'preferences'
    return
  }
  if (target === 'admin' && !auth.value?.is_admin) {
    target = 'atrium'
  }
  view.value = 'main'
  activeTab.value = target
}

function syncFromLocation() {
  const path = (typeof window !== 'undefined' ? window.location.pathname : '/') || '/'
  let target = ROUTES[path.replace(/\/+$/, '') || '/'] || 'atrium'
  if (target === 'admin' && !auth.value?.is_admin) {
    target = 'atrium'
    if (typeof window !== 'undefined') history.replaceState({}, '', pathFor(target))
  }
  applyRoute(target)
}

function onNavigate(target: string) {
  const route = (ROUTES[`/${target}`] || target) as RouteTarget
  applyRoute(route)
  if (typeof window !== 'undefined' && route !== 'login') {
    const path = pathFor(route)
    if (window.location.pathname !== path) {
      history.pushState({}, '', path)
    }
  }
}

function onPopState() {
  syncFromLocation()
}

onMounted(() => {
  window.addEventListener('popstate', onPopState)
  stopVersionAutoRefresh = startVersionAutoRefresh()
  loadLocalClient()
  void loadReleaseChannel()
})
onUnmounted(() => {
  window.removeEventListener('popstate', onPopState)
  if (authRetryTimer) clearTimeout(authRetryTimer)
  if (stopVersionAutoRefresh) stopVersionAutoRefresh()
})

async function onLogout() {
  try {
    await api.logout()
  } catch {
    // Ignore logout errors; refresh auth state below anyway.
  }
  view.value = 'main'
  activeTab.value = 'atrium'
  clearAllTreeCaches()
  clearAllMeshCaches()
  await loadAuth()
}

onMounted(loadAuth)
</script>

<template>
  <div v-if="reconnecting" class="auth-wrap">
    <div class="auth-card">
      <div class="banner ok">Server URL saved. Reconnecting to the local client…</div>
    </div>
  </div>
  <div v-else-if="booting" class="auth-wrap">
    <div class="card">Loading…</div>
  </div>
  <div v-else-if="needsServerUrl" class="auth-wrap">
    <div class="auth-card">
      <div class="auth-head">
        <h1 class="auth-title">Connect to your server</h1>
        <p class="auth-sub">Enter your Atrium server URL to get started.</p>
      </div>
      <ServerUrlEditor
        :current-url="localClient?.server_url || ''"
        :cancelable="false"
        @saved="onServerSaved"
      />
    </div>
  </div>
  <div v-else-if="bootError" class="auth-wrap">
    <div class="auth-card">
      <div class="banner bad">{{ bootError }}</div>
      <button class="btn btn-primary btn-block" @click="retryAuth">Retry</button>
      <button
        v-if="localClient"
        class="btn btn-block"
        type="button"
        style="margin-top: 8px"
        @click="openServerEditor"
      >
        Change server URL
      </button>
    </div>
  </div>
  <LoginScreen
    v-else-if="!auth?.authenticated"
    :needs-setup="!!auth?.needs_setup"
    :auth-mode="auth?.auth_mode || 'local'"
    :providers="auth?.providers || []"
    :mode="auth?.mode || 'central'"
    :local-client="!!localClient"
    :server-url="localClient?.server_url || ''"
    @authenticated="onAuthenticated"
    @change-server="openServerEditor"
  />
  <template v-else>
    <AppNavbar
      :user="auth.username"
      :active="navActive"
      :mesh="!!auth?.capabilities?.mesh"
      :is-admin="!!auth?.is_admin"
      @navigate="onNavigate"
      @logout="onLogout"
      @upgrade="upgradeOpen = true"
    />
    <PreferencesScreen
      v-if="view === 'preferences'"
      :user="auth.username"
      @navigate="onNavigate"
    />
    <div v-else class="shell">
      <SnapshotBrowser
        v-if="activeTab === 'atrium'"
        :owner="auth.username"
        latest-only
        title="Atrium"
        description="Your logical Atrium: the latest backup across your nodes. Browse folders and download files."
        @navigate="onNavigate"
      />
      <MeshScreen
        v-else-if="activeTab === 'mesh'"
        :user="auth.username"
        :is-admin="!!auth?.is_admin"
        @navigate="onNavigate"
        @logout="onLogout"
      />
      <MapScreen v-else-if="activeTab === 'map'" />
      <ComponentsScreen
        v-else-if="activeTab === 'components'"
        :user="auth.username"
        :is-admin="!!auth?.is_admin"
      />
      <AdminScreen
        v-else-if="activeTab === 'admin' && auth?.is_admin"
        :user="auth.username"
        @logout="onLogout"
      />
    </div>
  </template>

  <div v-if="serverEditorOpen" class="modal-backdrop" @click.self="serverEditorOpen = false">
    <div class="modal" style="max-width: 480px">
      <div class="modal-head">
        <h2 class="card-title">Change server URL</h2>
        <button class="btn" type="button" @click="serverEditorOpen = false">Close</button>
      </div>
      <div class="modal-body">
        <ServerUrlEditor
          :current-url="localClient?.server_url || ''"
          @saved="onServerSaved"
          @cancel="serverEditorOpen = false"
        />
      </div>
    </div>
  </div>

  <UpgradeDialog v-if="upgradeOpen" @close="upgradeOpen = false" />
</template>
