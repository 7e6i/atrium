<script setup lang="ts">
import { onUnmounted, ref } from 'vue'
import { copyText } from '../clipboard'

const props = defineProps({
  code: { type: String, required: true },
})

const copied = ref(false)
let timer: number | undefined

async function copy() {
  const ok = await copyText(props.code)
  if (!ok) return
  copied.value = true
  window.clearTimeout(timer)
  timer = window.setTimeout(() => (copied.value = false), 1500)
}

onUnmounted(() => window.clearTimeout(timer))
</script>

<template>
  <div class="code-block-wrap">
    <pre class="code-block">{{ code }}</pre>
    <button
      class="code-copy"
      type="button"
      :aria-label="copied ? 'Copied' : 'Copy code'"
      :title="copied ? 'Copied' : 'Copy code'"
      @click="copy"
    >
      {{ copied ? 'Copied' : 'Copy' }}
    </button>
  </div>
</template>

<style scoped>
.code-block-wrap {
  position: relative;
}

.code-block-wrap pre.code-block {
  padding-right: 68px;
}

.code-copy {
  position: absolute;
  top: 6px;
  right: 6px;
  padding: 3px 8px;
  border-radius: 6px;
  border: 1px solid var(--border);
  background: var(--panel-strong);
  color: var(--muted);
  font-family: var(--sans);
  font-size: 11px;
  font-weight: 550;
  line-height: 1.4;
  cursor: pointer;
  transition: color 0.15s, border-color 0.15s, background 0.15s;
}

.code-copy:hover {
  color: var(--text);
  border-color: var(--border-strong);
  background: var(--bg-soft);
}
</style>
