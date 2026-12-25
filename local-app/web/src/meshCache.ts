// Browser cache for the Mesh outline (users -> nodes -> volumes).
//
// The Mesh page can be slow to populate because it queries nodes, volumes,
// quota/storage data and mesh warnings separately. Keep the last outline in
// memory (instant when switching tabs in the same SPA session) and in
// owner-scoped sessionStorage (survives a reload in the same tab). Fresh data
// always replaces the cached outline as soon as the background refresh lands.

export type MeshCacheData = {
  nodes: any[]
  storage: any
  users: any[]
  meshStatus: any
  latestRelease: any
}

const PREFIX = 'atrium.mesh.v1:'
const MAX_CHARS = 2_000_000
const memory = new Map<string, MeshCacheData>()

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

export function loadMeshCache(owner: string): MeshCacheData | null {
  if (!owner) return null
  const existing = memory.get(owner)
  if (existing) return existing
  const storage = cacheStorage()
  if (!storage) return null
  try {
    const raw = storage.getItem(ownerKey(owner))
    if (!raw) return null
    const parsed = JSON.parse(raw)
    if (!parsed || parsed.owner !== owner || parsed.version !== 1) return null
    if (!Array.isArray(parsed.nodes)) return null
    const data: MeshCacheData = {
      nodes: parsed.nodes,
      storage: parsed.storage ?? null,
      users: Array.isArray(parsed.users) ? parsed.users : [],
      meshStatus: parsed.meshStatus ?? null,
      latestRelease: parsed.latestRelease ?? null,
    }
    memory.set(owner, data)
    return data
  } catch {
    try {
      storage.removeItem(ownerKey(owner))
    } catch {
      // ignore
    }
    return null
  }
}

export function saveMeshCache(owner: string, data: MeshCacheData): void {
  if (!owner) return
  // Cache only the shape the page needs; never store enrollment tokens or mutable
  // view-only objects from elsewhere.
  const payload: MeshCacheData = {
    nodes: data.nodes || [],
    storage: data.storage ?? null,
    users: data.users || [],
    meshStatus: data.meshStatus ?? null,
    latestRelease: data.latestRelease ?? null,
  }
  memory.set(owner, payload)
  const storage = cacheStorage()
  if (!storage) return
  try {
    const serialized = JSON.stringify({
      version: 1,
      owner,
      saved_at: Date.now(),
      ...payload,
    })
    if (serialized.length > MAX_CHARS) {
      storage.removeItem(ownerKey(owner))
      return
    }
    storage.setItem(ownerKey(owner), serialized)
  } catch {
    try {
      storage.removeItem(ownerKey(owner))
    } catch {
      // ignore quota/storage errors; the in-memory cache still works
    }
  }
}

export function clearAllMeshCaches(): void {
  memory.clear()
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
