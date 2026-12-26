import { ref } from 'vue'
import { api } from './api.ts'

/** Device-scoped preference: follow/offer pre-release (dev) builds. */
export const preReleaseUpdates = ref(false)

export async function loadReleaseChannel(): Promise<void> {
  try {
    const result = await api.clientPreferences()
    preReleaseUpdates.value = result?.channel === 'dev'
  } catch {
    // Leave the default; the local client may be restarting.
  }
}

export async function setPreReleaseUpdates(value: boolean): Promise<void> {
  const previous = preReleaseUpdates.value
  preReleaseUpdates.value = value
  try {
    const result = await api.setClientPreferences({
      channel: value ? 'dev' : 'stable',
    })
    preReleaseUpdates.value = result?.channel === 'dev'
  } catch (err) {
    preReleaseUpdates.value = previous
    throw err
  }
}

export function preferredChannel(): 'stable' | 'dev' {
  return preReleaseUpdates.value ? 'dev' : 'stable'
}
