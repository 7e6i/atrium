<script setup lang="ts">
import { ref } from 'vue'
import { api } from '../api'
import { normalizeUrl } from '../connections'

const props = defineProps({
  currentUrl: { type: String, default: '' },
  cancelable: { type: Boolean, default: true },
})
const emit = defineEmits(['saved', 'cancel'])

const url = ref(props.currentUrl || '')
const busy = ref(false)
const error = ref('')

async function save() {
  error.value = ''
  const normalized = normalizeUrl(url.value)
  if (!normalized) {
    error.value = 'Enter a full http:// or https:// URL, e.g. http://server-host:7361.'
    return
  }
  busy.value = true
  try {
    const result = await api.clientConfigure({ server_url: normalized })
    emit('saved', result)
  } catch (err: any) {
    error.value = err.message || 'Could not save the server URL.'
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <form @submit.prevent="save">
    <p v-if="currentUrl" class="hint" style="margin: 0 0 12px">
      Current server: <code>{{ currentUrl }}</code>
    </p>
    <div v-if="error" class="banner bad" style="margin-bottom: 10px">{{ error }}</div>
    <div class="field">
      <label for="client-server-url">Server URL</label>
      <input
        id="client-server-url"
        v-model.trim="url"
        type="url"
        placeholder="http://server-host:7361"
        spellcheck="false"
        required
        autofocus
      />
      <span class="hint">Use the full http:// or https:// address, including the port if needed.</span>
    </div>
    <div class="btn-row" style="margin-top: 12px">
      <button class="btn btn-primary" type="submit" :disabled="busy">
        {{ busy ? 'Saving…' : 'Save & reconnect' }}
      </button>
      <button v-if="cancelable" class="btn" type="button" :disabled="busy" @click="emit('cancel')">Cancel</button>
    </div>
  </form>
</template>
