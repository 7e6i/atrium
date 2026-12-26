import { ref } from 'vue'

const STORAGE_KEY = 'atrium.preReleaseUpdates'

function initial(): boolean {
  try {
    return window.localStorage.getItem(STORAGE_KEY) === '1'
  } catch {
    return false
  }
}

/** User preference: offer/install pre-release (dev-latest) builds. */
export const preReleaseUpdates = ref(initial())

export function setPreReleaseUpdates(value: boolean): void {
  preReleaseUpdates.value = value
  try {
    window.localStorage.setItem(STORAGE_KEY, value ? '1' : '0')
  } catch {
    // Private browsing may reject localStorage; the in-memory preference still works.
  }
}

export function preferredChannel(): 'stable' | 'dev' {
  return preReleaseUpdates.value ? 'dev' : 'stable'
}
