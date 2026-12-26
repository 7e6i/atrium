import { onMounted, onUnmounted, ref, watch } from 'vue'
import { api } from './api'
import { preferredChannel, preReleaseUpdates } from './releaseChannel'

export interface VersionInfo {
  version: string
  commit: string
  channel: string
}

export interface UpdateInfo {
  channel: string
  current: string
  latest: string | null
  update_available: boolean
  tag_name?: string
  published_at?: string
  assets?: string[]
  checked?: boolean
  error?: string
}

const POLL_MS = 15 * 60 * 1000

export function useUpdates() {
  const current = ref<VersionInfo | null>(null)
  const update = ref<UpdateInfo | null>(null)
  const loading = ref(false)
  let timer: ReturnType<typeof setInterval> | null = null

  async function refresh() {
    loading.value = true
    try {
      if (!current.value) {
        current.value = await api.version()
      }
      update.value = await api.versionCheck(preferredChannel())
    } catch {
      // Update checks are best-effort; ignore network/GitHub failures.
    } finally {
      loading.value = false
    }
  }

  watch(preReleaseUpdates, () => {
    refresh()
  })

  onMounted(() => {
    refresh()
    timer = setInterval(refresh, POLL_MS)
  })
  onUnmounted(() => {
    if (timer) clearInterval(timer)
  })
  return { current, update, loading, refresh }
}
