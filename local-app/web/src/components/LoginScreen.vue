<script setup lang="ts">
import { computed, reactive, ref } from 'vue'
import { api } from '../api'

const props = defineProps({
  needsSetup: { type: Boolean, default: false },
  authMode: { type: String, default: 'local' },
  providers: { type: Array, default: () => [] },
  mode: { type: String, default: 'central' },
  localClient: { type: Boolean, default: false },
  serverUrl: { type: String, default: '' },
})
const emit = defineEmits(['authenticated', 'change-server'])

const username = ref('')
const password = ref('')
const confirm = ref('')
const inviteCode = ref('')
const error = ref('')
const busy = ref(false)
const loginMode = ref<'signin' | 'register'>('signin')

const meshForm = reactive({
  mesh_name: 'atrium',
  network_mode: 'tailscale',
  admin_username: 'admin',
  admin_password: '',
  confirm_password: '',
  control_url: '',
  coordinator_url: '',
  auth_provider: 'local',
})

const isSetup = computed(() => props.needsSetup)
const oidc = computed(() => (props.providers as any[]).find((p: any) => p.id === 'oidc' && p.enabled))
const localEnabled = computed(() => {
  if (!props.providers.length) return true
  const local = (props.providers as any[]).find((p: any) => p.id === 'local')
  return local ? local.enabled !== false : false
})
const publicMode = computed(() =>
  ['public-dns', 'cloudflare-tunnel'].includes(meshForm.network_mode),
)
const title = computed(() => {
  if (isSetup.value) return 'Create the first administrator account'
  return loginMode.value === 'register' ? 'Create an account' : 'Sign in'
})
const subtitle = computed(() => {
  if (isSetup.value) {
    return 'No accounts exist on this mesh yet. Create the first administrator account; you can create invite codes later from the Server tab.'
  }
  if (loginMode.value === 'register') {
    return 'Enter an invite code from a mesh administrator to create your account.'
  }
  return 'Sign in to manage nodes, volumes, and storage pool contributions.'
})

function startOidc() {
  window.location.href = '/api/auth/oidc/login'
}

async function submitLogin() {
  error.value = ''
  busy.value = true
  try {
    const result = await api.login({ username: username.value, password: password.value })
    emit('authenticated', result)
  } catch (err: any) {
    error.value = err.message
  } finally {
    busy.value = false
  }
}

async function submitRegister() {
  error.value = ''
  if (password.value.length < 8) {
    error.value = 'Password must be at least 8 characters.'
    return
  }
  if (password.value !== confirm.value) {
    error.value = 'Passwords do not match.'
    return
  }
  busy.value = true
  try {
    const result = await api.register({
      username: username.value.trim(),
      password: password.value,
      invite_code: inviteCode.value.trim(),
    })
    emit('authenticated', result)
  } catch (err: any) {
    error.value = err.message
  } finally {
    busy.value = false
  }
}

async function submitCreateMesh() {
  error.value = ''
  if (meshForm.auth_provider === 'local' && meshForm.admin_password !== meshForm.confirm_password) {
    error.value = 'Passwords do not match.'
    return
  }
  if (meshForm.auth_provider === 'local' && meshForm.admin_password.length < 8) {
    error.value = 'Administrator password must be at least 8 characters.'
    return
  }
  busy.value = true
  try {
    const payload = {
      mesh_name: meshForm.mesh_name.trim() || 'atrium',
      network_mode: meshForm.network_mode,
      admin_username: meshForm.admin_username.trim() || 'admin',
      admin_password: meshForm.auth_provider === 'oidc' ? 'oidc-bootstrap-placeholder' : meshForm.admin_password,
      auth_provider: meshForm.auth_provider,
      control_url: meshForm.control_url.trim(),
      coordinator_url: meshForm.coordinator_url.trim(),
    }
    const result = await api.bootstrapMesh(payload)
    if (result.authenticated) {
      emit('authenticated', result)
    } else if (result.providers?.find((p: any) => p.id === 'oidc')?.enabled) {
      startOidc()
    } else {
      emit('authenticated', result)
    }
  } catch (err: any) {
    error.value = err.message
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <div class="auth-wrap">
    <div class="auth-card" :class="{ wide: isSetup }">
      <div class="auth-head">
        <div class="brand-mark" aria-hidden="true">
          <svg width="26" height="26" viewBox="0 0 24 24" fill="none">
            <path
              d="M7 18h10a4 4 0 0 0 .8-7.92A5.5 5.5 0 0 0 7.06 8.6 4.7 4.7 0 0 0 7 18Z"
              stroke="currentColor"
              stroke-width="1.9"
              stroke-linejoin="round"
            />
            <path d="M12 11v5m0 0-2-2m2 2 2-2" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" />
          </svg>
        </div>
        <h1 class="auth-title">{{ title }}</h1>
        <p class="auth-sub">{{ subtitle }}</p>
      </div>

      <div v-if="error" class="banner bad">{{ error }}</div>

      <template v-if="isSetup">
        <form @submit.prevent="submitCreateMesh">
          <div class="field">
            <label for="mesh-name">Mesh name</label>
            <input id="mesh-name" v-model.trim="meshForm.mesh_name" type="text" required />
          </div>
          <div class="field">
            <label for="network-mode">Connectivity mode</label>
            <select id="network-mode" v-model="meshForm.network_mode">
              <option value="tailscale">Tailscale (private overlay, recommended)</option>
              <option value="local">Local only</option>
              <option value="public-dns">Public DNS + TLS</option>
              <option value="cloudflare-tunnel">Cloudflare Tunnel</option>
            </select>
          </div>
          <p v-if="publicMode" class="hint">
            Public modes require an OIDC identity provider. Configure
            <code>ATRIUM_OIDC_ISSUER</code> and <code>ATRIUM_OIDC_CLIENT_ID</code> before exposing this mesh.
          </p>
          <div class="field">
            <label for="auth-provider">Authentication provider</label>
            <select id="auth-provider" v-model="meshForm.auth_provider">
              <option value="local">Local username and password (Tailscale/local)</option>
              <option value="oidc">OIDC / SSO (public deployments)</option>
            </select>
          </div>
          <div class="field">
            <label for="admin-user">Administrator username</label>
            <input id="admin-user" v-model.trim="meshForm.admin_username" type="text" required />
          </div>
          <template v-if="meshForm.auth_provider === 'local'">
            <div class="field">
              <label for="admin-password">Administrator password</label>
              <input
                id="admin-password"
                v-model="meshForm.admin_password"
                type="password"
                autocomplete="new-password"
                minlength="8"
                required
              />
            </div>
            <div class="field">
              <label for="admin-confirm">Confirm password</label>
              <input
                id="admin-confirm"
                v-model="meshForm.confirm_password"
                type="password"
                autocomplete="new-password"
                minlength="8"
                required
              />
            </div>
            <p class="hint">
              Your pool data is encrypted automatically with a key protected by this account
              password. There is no separate encryption passphrase to remember.
            </p>
          </template>
          <details class="advanced">
            <summary>Endpoint overrides (optional)</summary>
            <div class="field">
              <label for="mesh-control">Control plane URL</label>
              <input id="mesh-control" v-model.trim="meshForm.control_url" type="text" placeholder="auto" />
            </div>
            <div class="field">
              <label for="mesh-coordinator">Coordinator URL</label>
              <input id="mesh-coordinator" v-model.trim="meshForm.coordinator_url" type="text" placeholder="auto" />
            </div>
          </details>
          <button class="btn btn-primary btn-block" type="submit" :disabled="busy">
            {{ busy ? 'Please wait…' : 'Create administrator account' }}
          </button>
        </form>
      </template>

      <template v-else>
        <div v-if="localEnabled" class="setup-choices">
          <button
            type="button"
            class="setup-choice"
            :class="{ active: loginMode === 'signin' }"
            @click="loginMode = 'signin'"
          >
            <strong>Sign in</strong>
            <span>Use an existing mesh account.</span>
          </button>
          <button
            type="button"
            class="setup-choice"
            :class="{ active: loginMode === 'register' }"
            @click="loginMode = 'register'"
          >
            <strong>Create account</strong>
            <span>Use an invite code from an administrator.</span>
          </button>
        </div>

        <form v-if="loginMode === 'signin'" @submit.prevent="submitLogin">
          <div v-if="localEnabled">
            <div class="field">
              <label for="username">Username</label>
              <input
                id="username"
                v-model.trim="username"
                type="text"
                autocomplete="username"
                placeholder="e.g. test-user"
                required
                autofocus
              />
            </div>
            <div class="field">
              <label for="password">Password</label>
              <input
                id="password"
                v-model="password"
                type="password"
                autocomplete="current-password"
                placeholder="Your password"
                required
              />
            </div>
            <button class="btn btn-primary btn-block" type="submit" :disabled="busy">
              {{ busy ? 'Please wait…' : 'Sign in' }}
            </button>
          </div>
          <button v-if="oidc" type="button" class="btn btn-block" :class="{ 'btn-primary': !localEnabled }" @click="startOidc">
            Sign in with {{ oidc.label || 'SSO' }}
          </button>
        </form>

        <form v-else @submit.prevent="submitRegister">
          <div class="field">
            <label for="invite-code">Invite code</label>
            <input
              id="invite-code"
              v-model.trim="inviteCode"
              type="text"
              autocomplete="off"
              placeholder="ami_..."
              required
              autofocus
            />
            <span class="hint">Ask a mesh administrator for an invite code from the Server tab.</span>
          </div>
          <div class="field">
            <label for="register-username">Username</label>
            <input
              id="register-username"
              v-model.trim="username"
              type="text"
              autocomplete="username"
              required
            />
          </div>
          <div class="field">
            <label for="register-password">Password</label>
            <input
              id="register-password"
              v-model="password"
              type="password"
              autocomplete="new-password"
              minlength="8"
              required
            />
          </div>
          <div class="field">
            <label for="register-confirm">Confirm password</label>
            <input
              id="register-confirm"
              v-model="confirm"
              type="password"
              autocomplete="new-password"
              minlength="8"
              required
            />
          </div>
          <button class="btn btn-primary btn-block" type="submit" :disabled="busy">
            {{ busy ? 'Please wait…' : 'Create account' }}
          </button>
        </form>
      </template>

      <div
        v-if="localClient"
        class="hint"
        style="margin-top: 16px; display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap"
      >
        <span>Server: <code>{{ serverUrl || 'not set' }}</code></span>
        <button type="button" class="link-btn" @click="emit('change-server')">Change server</button>
      </div>
    </div>
  </div>
</template>
