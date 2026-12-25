export type ConnectionProfile = {
  name: string
  url: string
}

const STORAGE_KEY = 'atrium.connections.v1'

export const DEFAULT_PROFILES: ConnectionProfile[] = [
  { name: 'Local Production', url: 'http://127.0.0.1:7360' },
  { name: 'Local Development', url: 'http://127.0.0.1:7460' },
]

export function normalizeUrl(raw: string): string | null {
  const value = raw.trim()
  if (!value) return null
  try {
    const parsed = new URL(value)
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null
    return parsed.origin + (parsed.pathname === '/' ? '' : parsed.pathname.replace(/\/+$/, ''))
  } catch {
    return null
  }
}

export function loadProfiles(): ConnectionProfile[] {
  let saved: ConnectionProfile[] = []
  try {
    const raw = localStorage.getItem(STORAGE_KEY)
    const parsed = raw ? JSON.parse(raw) : []
    if (Array.isArray(parsed)) {
      saved = parsed
        .map((p: any) => ({
          name: String(p?.name || '').trim(),
          url: normalizeUrl(String(p?.url || '')) || '',
        }))
        .filter((p) => p.name && p.url)
    }
  } catch {
    saved = []
  }
  const out = [...saved]
  for (const def of DEFAULT_PROFILES) {
    if (!out.some((p) => p.url === def.url)) out.unshift(def)
  }
  return out
}

export function saveProfiles(profiles: ConnectionProfile[]): void {
  const unique: ConnectionProfile[] = []
  for (const p of profiles) {
    const url = normalizeUrl(p.url)
    const name = p.name.trim()
    if (!url || !name) continue
    if (unique.some((x) => x.url === url)) continue
    unique.push({ name, url })
  }
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(unique))
  } catch {
    // Ignore storage failures (private mode).
  }
}

export function currentOriginUrl(): string {
  if (typeof window === 'undefined') return ''
  return window.location.origin
}
