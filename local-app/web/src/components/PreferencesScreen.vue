<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue'
import { api } from '../api'
import { theme, setTheme } from '../theme'
import { loadReleaseChannel, preReleaseUpdates, setPreReleaseUpdates } from '../releaseChannel'
import {
  loadProfiles,
  saveProfiles,
  normalizeUrl,
  currentOriginUrl,
  type ConnectionProfile,
} from '../connections'

const props = defineProps({
  user: { type: String, required: true },
})
defineEmits(['navigate'])

const keyStatus = ref<any>(null)
const keyBusy = ref('')
const keyMsg = ref('')
const keyErr = ref('')
const passDraft = reactive({ current: '', next: '', confirm: '' })
const profiles = ref<ConnectionProfile[]>(loadProfiles())
const newConnection = reactive({ name: '', url: '' })
const connectionError = ref('')
const prefBusy = ref(false)
const prefErr = ref('')
const currentUrl = currentOriginUrl()

function addConnection() {
  connectionError.value = ''
  const url = normalizeUrl(newConnection.url)
  if (!newConnection.name.trim() || !url) {
    connectionError.value = 'Enter a name and an http(s) URL.'
    return
  }
  const next = [...profiles.value, { name: newConnection.name.trim(), url }]
  profiles.value = next
  saveProfiles(next)
  newConnection.name = ''
  newConnection.url = ''
}

function removeConnection(url: string) {
  const next = profiles.value.filter((p) => p.url !== url)
  profiles.value = loadProfiles().filter((p) => next.some((n) => n.url === p.url))
  saveProfiles(profiles.value)
}

function openConnection(url: string) {
  window.location.href = url
}

function onThemeChange(event: Event) {
  const value = (event.target as HTMLSelectElement).value
  if (value === 'light' || value === 'dark') setTheme(value)
}

async function onPreReleaseChange(event: Event) {
  const input = event.target as HTMLInputElement
  const next = input.checked
  prefErr.value = ''
  prefBusy.value = true
  try {
    await setPreReleaseUpdates(next)
  } catch (err: any) {
    input.checked = !next
    prefErr.value = err.message || 'Could not save the update preference.'
  } finally {
    prefBusy.value = false
  }
}

async function loadKey() {
  try {
    keyStatus.value = await api.keyStatus()
  } catch (err: any) {
    keyStatus.value = null
    keyErr.value = `Could not read encryption status: ${err.message}`
  }
}

async function changePassword() {
  keyBusy.value = 'password'
  keyMsg.value = ''
  keyErr.value = ''
  if (passDraft.next !== passDraft.confirm) {
    keyErr.value = 'New passwords do not match.'
    keyBusy.value = ''
    return
  }
  try {
    const result = await api.changePassword({
      current_password: passDraft.current,
      new_password: passDraft.next,
    })
    keyMsg.value =
      result?.message ||
      'Password changed. Your encryption key was re-encrypted and synced to your devices.'
    passDraft.current = ''
    passDraft.next = ''
    passDraft.confirm = ''
    await loadKey()
  } catch (err: any) {
    keyErr.value = err.message
  } finally {
    keyBusy.value = ''
  }
}

onMounted(() => {
  loadKey()
  void loadReleaseChannel()
})
</script>

<template>
  <div class="shell">
    <div class="stack">
      <section class="card">
        <div class="pref-section" style="display: flex; align-items: center; justify-content: space-between; gap: 12px">
          <h3 class="pref-title" style="margin: 0">Appearance</h3>
          <select
            id="theme-select"
            class="btn"
            :value="theme"
            aria-label="Theme"
            style="max-width: 220px"
            @change="onThemeChange"
          >
            <option value="light">Light</option>
            <option value="dark">Dark</option>
          </select>
        </div>
      </section>

      <section class="card">
        <div class="pref-section" style="display: flex; align-items: center; justify-content: space-between; gap: 12px">
          <div>
            <h3 class="pref-title" style="margin: 0">Notify me of pre-releases</h3>
            <p class="hint" style="margin: 4px 0 0">
              Check for and offer dev-latest builds when upgrading. Saved to this device's
              configuration.
            </p>
          </div>
          <input
            id="pref-prereleases"
            type="checkbox"
            :checked="preReleaseUpdates"
            :disabled="prefBusy"
            aria-label="Offer pre-release updates"
            @change="onPreReleaseChange"
          />
        </div>
        <div v-if="prefErr" class="banner bad" style="margin-top: 8px">{{ prefErr }}</div>
      </section>

      <section class="card">
        <h2 class="card-title">Connections</h2>
        <p class="card-desc">
          Saved Atrium clients or browser gateways. Switch between your local client and another
          trusted device running the client UI. Sessions and keys are scoped to each origin.
        </p>
        <div v-if="connectionError" class="banner bad">{{ connectionError }}</div>
        <div class="user-list" style="margin-top: 8px">
          <div v-for="profile in profiles" :key="profile.url" class="user-row">
            <div class="user-name">
              {{ profile.name }}
              <span v-if="profile.url === currentUrl" class="pill good">Current</span>
            </div>
            <span class="hint"><code>{{ profile.url }}</code></span>
            <div style="display: flex; gap: 6px">
              <button
                class="btn btn-xs"
                type="button"
                :disabled="profile.url === currentUrl"
                @click="openConnection(profile.url)"
              >
                Open
              </button>
              <button
                v-if="!profile.url.startsWith('http://127.0.0.1:7360')"
                class="btn btn-xs btn-danger"
                type="button"
                @click="removeConnection(profile.url)"
              >
                Remove
              </button>
            </div>
          </div>
        </div>
        <form class="form-grid" style="margin-top: 12px" @submit.prevent="addConnection">
          <div class="field">
            <label for="conn-name">Connection name</label>
            <input id="conn-name" v-model="newConnection.name" type="text" placeholder="Laptop client" />
          </div>
          <div class="field">
            <label for="conn-url">URL</label>
            <input id="conn-url" v-model="newConnection.url" type="url" placeholder="http://laptop.tailnet.ts.net:7360" spellcheck="false" />
          </div>
          <div class="field span-2">
            <button class="btn btn-primary" type="submit">Add connection</button>
          </div>
        </form>
      </section>

      <section class="card">
        <h2 class="card-title">Encryption</h2>
        <p class="card-desc">
          Your Atrium roots stay plaintext. Everything written to the pool is encrypted with the
          data key held only by your Atrium clients; servers only store ciphertext.
        </p>
        <div v-if="keyMsg" class="banner ok">{{ keyMsg }}</div>
        <div v-if="keyErr" class="banner bad">{{ keyErr }}</div>

        <div v-if="keyStatus" class="progress-meta" style="display: block; margin: 10px 0">
          <div>
            <strong>Status:</strong>
            {{
              keyStatus.has_key
                ? keyStatus.unlocked
                  ? 'held locally on this client, unlocked'
                  : 'held locally on this client, locked'
                : 'not set up yet'
            }}
            <span v-if="keyStatus.key_id" class="pill" style="margin-left: 8px">{{ keyStatus.key_id }}</span>
          </div>
        </div>

        <div v-if="!keyStatus" class="progress-meta" style="display: block; margin: 10px 0">
          <div>Encryption status is unavailable.</div>
          <button class="btn" type="button" style="margin-top: 8px" @click="loadKey">Retry</button>
        </div>

        <p v-if="keyStatus && keyStatus.has_key" class="hint" style="margin-top: 8px">
          The data key stays on this client. Use <code>atrium client key backup</code> to store an
          encrypted vault copy on the server so another device can restore it.
        </p>
      </section>

      <section class="card">
        <h2 class="card-title">Account</h2>
        <p class="card-desc">
          Signed in as <strong>{{ props.user }}</strong>. Changing your password updates your
          account credentials; it never sends your client-held data key to the server.
        </p>
        <form class="form-grid" style="margin-top: 12px" @submit.prevent="changePassword">
          <div class="field">
            <label for="pw-cur">Current password</label>
            <input id="pw-cur" v-model="passDraft.current" type="password" autocomplete="current-password" />
          </div>
          <div class="field">
            <label for="pw-new">New password</label>
            <input id="pw-new" v-model="passDraft.next" type="password" autocomplete="new-password" />
          </div>
          <div class="field">
            <label for="pw-new2">Confirm new password</label>
            <input id="pw-new2" v-model="passDraft.confirm" type="password" autocomplete="new-password" />
          </div>
        </form>
        <button
          class="btn btn-primary"
          style="margin-top: 10px"
          type="button"
          :disabled="keyBusy !== '' || !passDraft.current || passDraft.next.length < 8"
          @click="changePassword"
        >
          {{ keyBusy === 'password' ? 'Saving…' : 'Change password' }}
        </button>
      </section>
    </div>
  </div>
</template>
