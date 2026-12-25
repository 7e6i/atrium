// Browser cache for the decrypted logical Atrium tree.
//
// The control plane returns the tree as JSON; the session data key stays in
// the HttpOnly cookie and is never exposed to JavaScript. The browser caches
// only that logical metadata in sessionStorage, keyed by owner, so folder
// navigation and whole-tree search stay instant between polls.
//
// Rules:
// - Keys are namespaced and owner-scoped; one owner's tree is never reused for
//   another owner.
// - A single serialized tree is capped at TREE_CACHE_MAX_CHARS (about 2 MB).
//   Larger trees stay in memory only (and the server also caps full-tree
//   responses), falling back to folder browsing instead of filling storage.
// - Cached data is replaced on every successful refresh and cleared on lock,
//   404/empty, owner switch and logout. A version bump invalidates old shapes.

export type CachedTree = {
  entries: any[]
  nodes: any[]
}

const PREFIX = 'atrium.tree.v1:'
export const TREE_CACHE_MAX_CHARS = 2_000_000

function ownerKey(owner: string): string {
  return `${PREFIX}${owner}`
}

function cacheStorage(): Storage | null {
  try {
    if (typeof window === 'undefined' || !window.sessionStorage) return null
    return window.sessionStorage
  } catch {
    return null
  }
}

export function loadTreeCache(owner: string): CachedTree | null {
  if (!owner) return null
  const storage = cacheStorage()
  if (!storage) return null
  try {
    const raw = storage.getItem(ownerKey(owner))
    if (!raw) return null
    const parsed = JSON.parse(raw)
    if (!parsed || parsed.owner !== owner) return null
    if (!Array.isArray(parsed.entries) || !Array.isArray(parsed.nodes)) return null
    return { entries: parsed.entries, nodes: parsed.nodes }
  } catch {
    clearTreeCache(owner)
    return null
  }
}

export function saveTreeCache(owner: string, entries: unknown[], nodes: unknown[]): boolean {
  if (!owner) return false
  const storage = cacheStorage()
  if (!storage) return false
  const key = ownerKey(owner)
  try {
    const payload = JSON.stringify({
      version: 1,
      owner,
      saved_at: Date.now(),
      entries,
      nodes,
    })
    if (payload.length > TREE_CACHE_MAX_CHARS) {
      storage.removeItem(key)
      return false
    }
    storage.setItem(key, payload)
    return true
  } catch {
    // Quota exceeded or storage disabled: leave the in-memory tree usable.
    try {
      storage.removeItem(key)
    } catch {
      // ignore
    }
    return false
  }
}

export function clearTreeCache(owner: string): void {
  if (!owner) return
  const storage = cacheStorage()
  if (!storage) return
  try {
    storage.removeItem(ownerKey(owner))
  } catch {
    // ignore
  }
}

export function clearAllTreeCaches(): void {
  const storage = cacheStorage()
  if (!storage) return
  try {
    const keys: string[] = []
    for (let i = 0; i < storage.length; i += 1) {
      const key = storage.key(i)
      if (key && key.startsWith(PREFIX)) keys.push(key)
    }
    for (const key of keys) storage.removeItem(key)
  } catch {
    // ignore
  }
}
