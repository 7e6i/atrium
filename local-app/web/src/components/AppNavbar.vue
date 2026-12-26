<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import { preReleaseUpdates } from '../releaseChannel'
import {
  availableUpdate,
  clientUpdateInfo,
  localVersion,
  refreshClientUpdate,
  refreshLocalVersion,
} from '../updates'

const props = defineProps({
  user: { type: String, required: true },
  active: { type: String, default: 'atrium' },
  mesh: { type: Boolean, default: false },
  isAdmin: { type: Boolean, default: false },
})
const emit = defineEmits(['navigate', 'logout', 'upgrade'])

const menuOpen = ref(false)
const root = ref<HTMLElement | null>(null)
let refreshTimer: number | undefined
let stopChannelWatch: (() => void) | null = null

function closeOnOutside(event: MouseEvent) {
  if (root.value && !root.value.contains(event.target as Node)) {
    menuOpen.value = false
  }
}

function go(tab: string) {
  menuOpen.value = false
  emit('navigate', tab)
}

const releaseLabel = computed(() => localVersion.value?.version || '')
const releaseChannel = computed(
  () => localVersion.value?.channel || localVersion.value?.preferred_channel || '',
)
const updateAvailable = computed(
  () => !!availableUpdate(clientUpdateInfo.value, preReleaseUpdates.value),
)
const chipTitle = computed(() => {
  const found = availableUpdate(clientUpdateInfo.value, preReleaseUpdates.value)
  if (found) return `Update available: v${found.version} (${found.channel})`
  return `Atrium v${releaseLabel.value || '?'} (${releaseChannel.value || 'stable'} channel) — click to update`
})

onMounted(() => {
  document.addEventListener('click', closeOnOutside)
  void refreshLocalVersion()
  void refreshClientUpdate()
  stopChannelWatch = watch(preReleaseUpdates, () => {
    void refreshLocalVersion()
    void refreshClientUpdate()
  })
  refreshTimer = window.setInterval(() => {
    void refreshLocalVersion()
    void refreshClientUpdate()
  }, 15 * 60 * 1000)
})
onUnmounted(() => {
  document.removeEventListener('click', closeOnOutside)
  if (refreshTimer !== undefined) window.clearInterval(refreshTimer)
  if (stopChannelWatch) stopChannelWatch()
})
</script>

<template>
  <header class="app-navbar">
    <div class="app-navbar-inner">
      <div class="nav-left">
        <nav class="nav-links" aria-label="Primary">
          <button
            v-if="props.mesh"
            class="nav-link"
            :class="{ active: active === 'atrium' }"
            type="button"
            @click="go('atrium')"
          >
            Atrium
          </button>
          <button
            v-if="props.mesh"
            class="nav-link"
            :class="{ active: active === 'mesh' }"
            type="button"
            @click="go('mesh')"
          >
            Mesh
          </button>
          <button
            v-if="props.mesh"
            class="nav-link"
            :class="{ active: active === 'map' }"
            type="button"
            @click="go('map')"
          >
            Map
          </button>
          <button
            v-if="props.mesh"
            class="nav-link"
            :class="{ active: active === 'components' }"
            type="button"
            @click="go('components')"
          >
            Components
          </button>
          <button
            v-if="props.mesh && props.isAdmin"
            class="nav-link"
            :class="{ active: active === 'admin' }"
            type="button"
            @click="go('admin')"
          >
            Server
          </button>
        </nav>
      </div>
      <div ref="root" class="nav-right">
        <button
          v-if="releaseLabel"
          class="release-chip"
          :class="{ 'update-available': updateAvailable }"
          type="button"
          :title="chipTitle"
          :aria-label="chipTitle"
          @click="emit('upgrade')"
        >
          <span v-if="updateAvailable" class="release-chip-arrow" aria-hidden="true">↑</span>
          <span>{{ releaseLabel }}</span>
          <span v-if="releaseChannel === 'dev'" class="release-chip-channel">dev</span>
        </button>
        <div class="nav-user">
          <button
            class="user-button"
            type="button"
            :aria-expanded="menuOpen"
            @click.stop="menuOpen = !menuOpen"
          >
            <span class="nav-avatar">{{ (props.user || '?').slice(0, 1).toUpperCase() }}</span>
            <span class="user-name">{{ props.user }}</span>
            <span class="caret" aria-hidden="true">▾</span>
          </button>
          <div v-if="menuOpen" class="user-dropdown" role="menu">
            <button
              class="dropdown-item"
              :class="{ active: active === 'preferences' }"
              type="button"
              role="menuitem"
              @click="go('preferences')"
            >
              Preferences
            </button>
            <button
              class="dropdown-item danger"
              type="button"
              role="menuitem"
              @click="menuOpen = false; emit('logout')"
            >
              Sign Out
            </button>
          </div>
        </div>
      </div>
    </div>
  </header>
</template>
