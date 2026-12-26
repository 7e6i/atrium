<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import { api } from '../api'
import { preReleaseUpdates } from '../releaseChannel'
import {
  cleanVersion,
  clientUpdateInfo,
  hasNewerBuild,
  localVersion,
  refreshClientUpdate,
  updateCheckLoading,
  type ChannelCheck,
} from '../updates'

const emit = defineEmits(['close'])

interface UpdateOption {
  channel: 'stable' | 'dev'
  label: string
  check?: ChannelCheck
  version: string
  error: string
}

const selected = ref<'stable' | 'dev'>(preReleaseUpdates.value ? 'dev' : 'stable')
const busy = ref(false)
const busyPhase = ref('')
const busyMessage = ref('')
const error = ref('')
const pendingTarget = ref('')
let pollTimer: number | undefined
let reconnectTimer: number | undefined
let waitingForRestart = false

const info = computed(() => clientUpdateInfo.value)
const currentVersion = computed(
  () => info.value?.local?.version || info.value?.current || localVersion.value?.version || '',
)
const hostLabel = computed(
  () => info.value?.local?.hostname || localVersion.value?.hostname || localVersion.value?.device_id || '',
)
const updatable = computed(() => {
  if (info.value?.updatable === false) return false
  if (localVersion.value?.platform?.updatable === false) return false
  return true
})
const platformLabel = computed(() => {
  const os = info.value?.platform?.os || localVersion.value?.platform?.os
  const arch = info.value?.platform?.arch || localVersion.value?.platform?.arch
  return [os, arch].filter(Boolean).join(' / ')
})

const options = computed<UpdateOption[]>(() => {
  const channels: { channel: 'stable' | 'dev'; label: string; check?: ChannelCheck }[] = [
    { channel: 'stable', label: 'Stable', check: info.value?.stable },
  ]
  if (preReleaseUpdates.value) {
    channels.push({ channel: 'dev', label: 'Dev', check: info.value?.dev })
  }
  return channels.map(({ channel, label, check }) => ({
    channel,
    label,
    check,
    version: cleanVersion(check?.latest),
    error: check?.checked === false && !check?.latest ? check?.error || 'Could not check this channel.' : '',
  }))
})

const selectedOption = computed(
  () => options.value.find((option) => option.channel === selected.value) || null,
)
const targetVersion = computed(() => selectedOption.value?.version || '')
const targetMatchesCurrent = computed(
  () => !!targetVersion.value && targetVersion.value === cleanVersion(currentVersion.value),
)
const canUpgrade = computed(
  () =>
    !busy.value &&
    updatable.value &&
    !!selectedOption.value &&
    !!targetVersion.value &&
    !selectedOption.value.error &&
    !targetMatchesCurrent.value,
)

function optionHint(option: UpdateOption): string {
  if (option.error) return option.error
  if (!option.version) return updateCheckLoading.value ? 'Checking…' : 'No release found.'
  if (option.version === cleanVersion(currentVersion.value)) return 'Installed'
  if (!hasNewerBuild(currentVersion.value, option.version)) return 'Older than installed'
  return ''
}

function applyOptionSelection() {
  if (busy.value) return
  const available = options.value.filter((option) => !!option.version && !option.error)
  if (!available.some((option) => option.channel === selected.value)) {
    const preferred = preReleaseUpdates.value ? 'dev' : 'stable'
    selected.value =
      available.find((option) => option.channel === preferred)?.channel ||
      available[0]?.channel ||
      preferred
    return
  }
  if (available.length && targetMatchesCurrent.value) {
    const newer = available.find((option) => hasNewerBuild(currentVersion.value, option.version))
    if (newer) selected.value = newer.channel
  }
}

watch([info, preReleaseUpdates], applyOptionSelection, { immediate: true })

function clearTimers() {
  if (pollTimer !== undefined) {
    window.clearTimeout(pollTimer)
    pollTimer = undefined
  }
  if (reconnectTimer !== undefined) {
    window.clearTimeout(reconnectTimer)
    reconnectTimer = undefined
  }
}

function fail(message: string) {
  clearTimers()
  busy.value = false
  busyPhase.value = ''
  busyMessage.value = ''
  error.value = message
  void refreshClientUpdate()
}

function waitForRestart() {
  if (waitingForRestart) return
  waitingForRestart = true
  clearTimers()
  busyPhase.value = 'restarting'
  busyMessage.value = 'Restarting Atrium services…'
  const target = pendingTarget.value
  let attempts = 0
  const check = async () => {
    try {
      const response = await fetch('/api/client/version', { cache: 'no-store' })
      if (response.ok) {
        const version = (await response.json())?.version
        if (cleanVersion(version) === target) {
          window.location.reload()
          return
        }
      }
    } catch {
      // The local client is restarting.
    }
    attempts += 1
    if (attempts < 90) {
      reconnectTimer = window.setTimeout(check, 500)
      return
    }
    waitingForRestart = false
    fail('Atrium did not come back after updating. Restart the client service, then reload.')
  }
  // Give the old client process a moment to exit before polling for the new one.
  reconnectTimer = window.setTimeout(check, 1200)
}

async function pollStatus() {
  if (!busy.value) return
  try {
    const result = await api.clientUpdateStatus()
    const status = result?.status
    if (!status) {
      pollTimer = window.setTimeout(pollStatus, 700)
      return
    }
    if (status.phase === 'failed') {
      fail(status.error || 'The update failed.')
      return
    }
    if (status.phase === 'restarting') {
      if (status.message) busyMessage.value = status.message
      waitForRestart()
      return
    }
    if (status.message) busyMessage.value = status.message
    busyPhase.value = status.phase || busyPhase.value
    pollTimer = window.setTimeout(pollStatus, 700)
  } catch {
    // The client process exited to restart with the new binary.
    waitForRestart()
  }
}

async function startUpgrade() {
  if (!canUpgrade.value) return
  error.value = ''
  busy.value = true
  busyPhase.value = 'authorizing'
  busyMessage.value = 'Waiting for system authentication and installing…'
  pendingTarget.value = targetVersion.value
  try {
    const result = await api.startClientUpdate({
      channel: selected.value,
      version: targetVersion.value,
    })
    if (result?.status?.message) busyMessage.value = result.status.message
    if (result?.status?.phase) busyPhase.value = result.status.phase
    pollTimer = window.setTimeout(pollStatus, 500)
  } catch (err: any) {
    fail(err?.message || 'Could not start the update.')
  }
}

function skipOnEscape(event: KeyboardEvent) {
  if (event.key === 'Escape' && !busy.value) emit('close')
}

onMounted(() => {
  window.addEventListener('keydown', skipOnEscape)
  void refreshClientUpdate()
  pollTimer = window.setTimeout(() => {
    if (!busy.value && !clientUpdateInfo.value) void refreshClientUpdate()
  }, 0)
})
onUnmounted(() => {
  window.removeEventListener('keydown', skipOnEscape)
  clearTimers()
})
</script>

<template>
  <div class="modal-backdrop update-backdrop">
    <div class="modal update-modal" role="dialog" aria-modal="true" aria-labelledby="update-title">
      <div class="modal-head">
        <h2 id="update-title" class="card-title">Update Atrium</h2>
      </div>
      <div class="modal-body">
        <div class="update-current">
          <span class="hint">Current version</span>
          <strong class="update-current-version">v{{ currentVersion || '?' }}</strong>
          <span v-if="hostLabel" class="hint">{{ hostLabel }}</span>
        </div>

        <div v-if="!updatable" class="banner warn">
          Automatic updates are not available on this platform<template v-if="platformLabel"> ({{ platformLabel }})</template>.
          Use the CLI (`sudo atrium upgrade`) on the machine instead.
        </div>
        <div v-if="error" class="banner bad">{{ error }}</div>
        <div v-if="busy" class="banner ok">{{ busyMessage || 'Updating…' }}</div>

        <div class="update-options" role="radiogroup" aria-label="Version to install">
          <button
            v-for="option in options"
            :key="option.channel"
            class="update-option"
            :class="{ selected: selected === option.channel }"
            type="button"
            role="radio"
            :aria-checked="selected === option.channel"
            :disabled="busy || (!option.version && !!option.error)"
            @click="selected = option.channel"
          >
            <span class="update-option-head">
              <span class="update-option-label">{{ option.label }}</span>
              <span v-if="option.channel === 'stable'" class="pill">stable channel</span>
              <span v-else class="pill">dev channel</span>
            </span>
            <span class="update-option-version">
              {{ option.version ? `v${option.version}` : updateCheckLoading ? 'Checking…' : 'Unavailable' }}
            </span>
            <span v-if="optionHint(option)" class="hint">{{ optionHint(option) }}</span>
          </button>
        </div>

        <div class="update-target">
          Version to install:
          <strong>{{ targetVersion ? `v${targetVersion}` : '—' }}</strong>
        </div>
        <p class="hint update-note">
          Upgrading replaces the Atrium binary and desktop app (when installed) and restarts
          local services. You may be asked by your operating system to authorize the update.
        </p>
      </div>
      <div class="modal-foot">
        <div class="modal-actions">
          <button class="btn" type="button" :disabled="busy" @click="emit('close')">Cancel</button>
          <button
            class="btn btn-primary"
            type="button"
            :disabled="!canUpgrade"
            @click="startUpgrade"
          >
            {{
              busy
                ? busyPhase === 'authorizing'
                  ? 'Waiting for auth…'
                  : busyPhase === 'restarting'
                    ? 'Restarting…'
                    : 'Upgrading…'
                : 'Upgrade'
            }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
