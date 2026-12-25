<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { api } from '../api'

const props = defineProps({
  user: { type: String, required: true },
  active: { type: String, default: 'atrium' },
  mesh: { type: Boolean, default: false },
  isAdmin: { type: Boolean, default: false },
})
const emit = defineEmits(['navigate', 'logout'])

const menuOpen = ref(false)
const root = ref<HTMLElement | null>(null)
const release = ref('')
const releaseChannel = ref('')

function closeOnOutside(event: MouseEvent) {
  if (root.value && !root.value.contains(event.target as Node)) {
    menuOpen.value = false
  }
}

function go(tab: string) {
  menuOpen.value = false
  emit('navigate', tab)
}

const releaseLabel = computed(() => {
  if (!release.value) return ''
  return releaseChannel.value === 'dev' ? `${release.value} dev` : release.value
})

onMounted(async () => {
  document.addEventListener('click', closeOnOutside)
  try {
    const info = await api.version()
    release.value = info?.version || ''
    releaseChannel.value = info?.channel || ''
  } catch {
    // The chip is informational; leave it out if the build info is unavailable.
  }
})
onUnmounted(() => document.removeEventListener('click', closeOnOutside))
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
        <span
          v-if="releaseLabel"
          class="release-chip"
          :title="`Release channel: ${releaseChannel || 'stable'}`"
        >
          {{ releaseLabel }}
        </span>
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
