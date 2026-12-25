// Automatic browser refresh when the served UI bundle is behind the latest
// build. The release workflow stamps __APP_VERSION__ into the bundle; the
// backend /api/version reports the serving binary's version and the newest
// node version in the pool.

export const UI_VERSION = typeof __APP_VERSION__ === 'string' ? __APP_VERSION__ : 'dev'

export interface VersionStatus {
  version?: string
  commit?: string
  channel?: string
  pool_version?: string
}

const RELOAD_GUARD_KEY = 'atrium.ui-version-reload.v1'

function cleanVersion(raw: unknown): string {
  return String(raw ?? '').trim().replace(/^v/i, '')
}

export function isReleaseVersion(raw: unknown): boolean {
  return /^\d+(?:\.\d+)*$/.test(cleanVersion(raw))
}

export function parseReleaseVersion(raw: unknown): number[] | null {
  const value = cleanVersion(raw)
  if (!isReleaseVersion(value)) return null
  return value.split('.').map((part) => Number(part))
}

export function compareReleaseVersions(a: unknown, b: unknown): number {
  const left = parseReleaseVersion(a)
  const right = parseReleaseVersion(b)
  if (!left || !right) return 0
  const length = Math.max(left.length, right.length)
  for (let i = 0; i < length; i += 1) {
    const l = left[i] || 0
    const r = right[i] || 0
    if (l > r) return 1
    if (l < r) return -1
  }
  return 0
}

export function isNewerRelease(candidate: unknown, current: unknown): boolean {
  return compareReleaseVersions(candidate, current) > 0
}

/** Newest version reported by the server or any node in the pool that is newer than the UI bundle. */
export function reloadTargetVersion(uiVersion: string, status: VersionStatus | null | undefined): string | null {
  if (!isReleaseVersion(uiVersion) || !status) return null
  let target: string | null = null
  for (const candidate of [status.version, status.pool_version]) {
    if (!isReleaseVersion(candidate)) continue
    const version = cleanVersion(candidate)
    if (!isNewerRelease(version, uiVersion)) continue
    if (!target || isNewerRelease(version, target)) target = version
  }
  return target
}

export function reloadAttemptKey(uiVersion: string, status: VersionStatus, target: string): string {
  const server = cleanVersion(status.version) || 'unknown'
  return `${cleanVersion(uiVersion)}->${target}@server:${server}`
}

function storageGuard(key: string): boolean {
  try {
    const storage = window.sessionStorage
    if (storage.getItem(RELOAD_GUARD_KEY) === key) return false
    storage.setItem(RELOAD_GUARD_KEY, key)
    return true
  } catch {
    return true
  }
}

async function checkForNewUiVersion(): Promise<void> {
  if (!isReleaseVersion(UI_VERSION)) return
  let response: Response
  try {
    response = await fetch('/api/version', {
      credentials: 'same-origin',
      cache: 'no-store',
      headers: { Accept: 'application/json' },
    })
  } catch {
    return
  }
  if (!response.ok) return
  let status: VersionStatus
  try {
    status = (await response.json()) as VersionStatus
  } catch {
    return
  }
  const target = reloadTargetVersion(UI_VERSION, status)
  if (!target) return
  const key = reloadAttemptKey(UI_VERSION, status, target)
  if (!storageGuard(key)) return
  // Change the URL query so the navigation bypasses any cached index.html.
  const url = new URL(window.location.href)
  url.searchParams.set('_v', target)
  window.location.replace(url.toString())
}

/** Poll the mesh version endpoint and force a reload when this UI bundle is behind. */
export function startVersionAutoRefresh(): () => void {
  if (typeof window === 'undefined') return () => {}
  if (!isReleaseVersion(UI_VERSION)) return () => {}

  let inFlight = false
  const check = () => {
    if (inFlight) return
    inFlight = true
    void checkForNewUiVersion().finally(() => {
      inFlight = false
    })
  }
  const onVisibility = () => {
    if (document.visibilityState === 'visible') check()
  }

  const timer = window.setInterval(check, 30_000)
  window.addEventListener('focus', check)
  document.addEventListener('visibilitychange', onVisibility)
  check()
  return () => {
    window.clearInterval(timer)
    window.removeEventListener('focus', check)
    document.removeEventListener('visibilitychange', onVisibility)
  }
}
