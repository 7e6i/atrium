<script setup lang="ts">
import { computed, reactive, ref } from 'vue'
import { api } from '../api'

const props = defineProps({
  needsSetup: { type: Boolean, default: false },
  authMode: { type: String, default: 'local' },
  providers: { type: Array, default: () => [] },
  mode: { type: String, default: 'central' },
})
const emit = defineEmits(['authenticated'])

const username = ref('')
const password = ref('')
const confirm = ref('')
const error = ref('')
const busy = ref(false)
const setupChoice = ref('create')
const controlOrigin =
  typeof window !== 'undefined' ? window.location.origin : 'http://mesh.example.com'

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

function startOidc() {
  window.location.href = '/api/auth/oidc/login'
}

async function submitLogin() {
  error.value = ''
  busy.value = true
  try {
    const result = await api.login({ username: username.value, password: password.value })
    emit('authenticated', result)
  } catch (err) {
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
    } else if (result.providers?.find((p) => p.id === 'oidc')?.enabled) {
      startOidc()
    } else {
      emit('authenticated', result)
    }
  } catch (err) {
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
        <h1 class="auth-title">{{ isSetup ? 'Set up your Atrium mesh' : 'Sign in' }}</h1>
        <p class="auth-sub">
          {{
            isSetup
              ? 'Create a new mesh and become its administrator, or join a mesh that already exists.'
              : 'Sign in to manage nodes, volumes, and storage pool contributions.'
          }}
        </p>
      </div>

      <div v-if="error" class="banner bad">{{ error }}</div>

      <template v-if="isSetup">
        <div class="setup-choices">
          <button
            type="button"
            class="setup-choice"
            :class="{ active: setupChoice === 'create' }"
            @click="setupChoice = 'create'"
          >
            <strong>Create a new mesh</strong>
            <span>You become the mesh administrator.</span>
          </button>
          <button
            type="button"
            class="setup-choice"
            :class="{ active: setupChoice === 'join' }"
            @click="setupChoice = 'join'"
          >
            <strong>Join an existing mesh</strong>
            <span>Use a join token from an administrator.</span>
          </button>
        </div>

        <form v-if="setupChoice === 'create'" @submit.prevent="submitCreateMesh">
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
            {{ busy ? 'Please wait…' : 'Create mesh' }}
          </button>
        </form>

        <div v-else class="join-instructions">
          <p>
            On the machine you want to add, run the installer:
          </p>
          <pre>curl -fsSL https://raw.githubusercontent.com/7e6i/atrium/main/install.sh | sh -s -- \
  --mesh-url {{ controlOrigin }} --owner &lt;account&gt; --token amj_... --location &lt;place&gt;</pre>
          <p>
            Ask this mesh's administrator for the join token. Once joined, the node registers
            here and appears on the Nodes screen after you sign in.
          </p>
          <button type="button" class="btn btn-block" @click="setupChoice = 'create'">
            Back to creating a mesh
          </button>
        </div>
      </template>

      <form v-else @submit.prevent="submitLogin">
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
    </div>
  </div>
</template>
