type RequestOptions = RequestInit & { headers?: Record<string, string> }

async function request(path: string, options: RequestOptions = {}): Promise<any> {
  const response = await fetch(path, {
    credentials: 'same-origin',
    ...options,
    headers: {
      ...(options.body ? { 'Content-Type': 'application/json' } : {}),
      ...(options.headers || {}),
    },
  })

  const text = await response.text()
  let data: any = null
  try {
    data = text ? JSON.parse(text) : null
  } catch {
    data = { detail: text }
  }

  if (!response.ok) {
    const detail = data?.detail
    const message = Array.isArray(detail)
      ? detail.map((d: any) => d.msg || JSON.stringify(d)).join('; ')
      : detail || data?.error || `Request failed (${response.status})`
    const error = new Error(message) as Error & { status?: number }
    error.status = response.status
    throw error
  }
  return data
}

function post(path: string, body?: unknown): Promise<any> {
  return request(path, {
    method: 'POST',
    body: body === undefined ? undefined : JSON.stringify(body),
  })
}

// Download URL for a file inside a snapshot. A plain link works because the
// session cookie authenticates it; the server answers with an attachment.
export function repoTreeFileUrl(owner: string, path: string): string {
  return `/api/repos/${encodeURIComponent(owner)}/tree/file?path=${encodeURIComponent(path)}`
}

export function repoFileUrl(owner: string, snapshot: string, path: string): string {
  return (
    `/api/repos/${encodeURIComponent(owner)}/snapshots/${encodeURIComponent(snapshot)}/file` +
    `?path=${encodeURIComponent(path)}`
  )
}

// Upload one file into the logical Atrium at `path` (folder/name). The browser
// sends only the file bytes; the control plane encrypts it using the session's
// server-side data key. XMLHttpRequest gives us upload progress events.
export function uploadRepoTreeFile(
  owner: string,
  path: string,
  file: File,
  onProgress?: (loaded: number, total: number) => void,
): Promise<any> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open(
      'POST',
      `/api/repos/${encodeURIComponent(owner)}/tree/upload?path=${encodeURIComponent(path)}`,
    )
    xhr.withCredentials = true
    xhr.setRequestHeader('Content-Type', 'application/octet-stream')
    xhr.upload.onprogress = (event) => {
      if (event.lengthComputable) onProgress?.(event.loaded, event.total)
    }
    xhr.onload = () => {
      let data: any = null
      try {
        data = xhr.responseText ? JSON.parse(xhr.responseText) : null
      } catch {
        data = { detail: xhr.responseText }
      }
      if (xhr.status >= 200 && xhr.status < 300) {
        resolve(data)
        return
      }
      const detail = data?.detail
      const message = Array.isArray(detail)
        ? detail.map((d: any) => d.msg || JSON.stringify(d)).join('; ')
        : detail || data?.error || `Upload failed (${xhr.status})`
      const error = new Error(message) as Error & { status?: number }
      error.status = xhr.status
      reject(error)
    }
    xhr.onerror = () => reject(new Error('Upload failed: network error'))
    xhr.onabort = () => reject(new Error('Upload canceled'))
    xhr.send(file)
  })
}

export const api = {
  me: () => request('/api/auth/me'),
  login: (body: unknown) => post('/api/auth/login', body),
  register: (body: unknown) => post('/api/auth/register', body),
  logout: () => post('/api/auth/logout'),
  clientStatus: () => request('/api/client/status'),
  clientConfigure: (body: unknown) => post('/api/client/configure', body),
  clientVersion: () => request('/api/client/version'),
  clientUpdate: () => request('/api/client/update'),
  clientUpdateStatus: () => request('/api/client/update/status'),
  startClientUpdate: (body: unknown) => post('/api/client/update', body),
  clientPreferences: () => request('/api/client/preferences'),
  setClientPreferences: (body: unknown) =>
    request('/api/client/preferences', {
      method: 'PUT',
      body: JSON.stringify(body),
    }),
  clientRoots: () => request('/api/client/roots'),
  addClientRoot: (body: unknown) => post('/api/client/roots', body),
  removeClientRoot: (path: string) =>
    request('/api/client/roots', {
      method: 'DELETE',
      body: JSON.stringify({ path }),
    }),
  bootstrapMesh: (body: unknown) => post('/api/mesh/bootstrap', body),
  meshStatus: () => request('/api/mesh/status'),
  mesh: () => request('/api/mesh'),
  saveMesh: (body: unknown) =>
    request('/api/mesh', { method: 'PUT', body: JSON.stringify(body) }),
  meshNodes: () => request('/api/mesh/nodes'),
  map: () => request('/api/map'),
  version: () => request('/api/version'),
  keyStatus: () => request('/api/keys'),
  changePassword: (body: unknown) => post('/api/auth/password', body),
  versionCheck: (channel?: string) =>
    request(channel ? `/api/version/check?channel=${encodeURIComponent(channel)}` : '/api/version/check'),
  repoSnapshots: (owner: string) =>
    request(`/api/repos/${encodeURIComponent(owner)}/snapshots`),
  repoTree: (owner: string, path = '') =>
    request(
      `/api/repos/${encodeURIComponent(owner)}/tree?path=${encodeURIComponent(path)}`,
    ),
  repoTreeAll: (owner: string) =>
    request(`/api/repos/${encodeURIComponent(owner)}/tree/all`),
  repoLs: (owner: string, snapshot: string, path = '') =>
    request(
      `/api/repos/${encodeURIComponent(owner)}/snapshots/${encodeURIComponent(snapshot)}/ls` +
        `?path=${encodeURIComponent(path)}`,
    ),
  deleteMeshNode: (id: string) =>
    request(`/api/mesh/nodes/${encodeURIComponent(id)}`, { method: 'DELETE' }),

  storageSummary: () => request('/api/storage/summary'),
  adminRqlite: () => request('/api/admin/rqlite'),
  clientComponents: () => request('/api/client/components'),
  components: () => request('/api/components'),
  componentCommand: (nodeId: string, component: string, action: 'restart' | 'update') =>
    post(
      `/api/components/${encodeURIComponent(nodeId)}/${encodeURIComponent(component)}/command`,
      { action },
    ),
  setRqliteRole: (id: string, voter: boolean) =>
    post(`/api/admin/rqlite/${encodeURIComponent(id)}/role`, { voter }),

  nodes: () => request('/api/nodes'),
  nodeCommand: (id: string, action: 'start' | 'stop' | 'restart') =>
    post(`/api/nodes/${encodeURIComponent(id)}/command`, { action }),
  updateNode: (id: string, body: unknown) =>
    request(`/api/nodes/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(body),
    }),
  upgradeNode: (id: string, channel: string) =>
    post(`/api/nodes/${encodeURIComponent(id)}/upgrade`, { channel }),
  setNodeEdge: (id: string, enabled: boolean, bind?: string) =>
    post(`/api/nodes/${encodeURIComponent(id)}/edge`, bind ? { enabled, bind } : { enabled }),
  upgradeNodes: (channel: string, ids: string[] = []) =>
    post('/api/nodes/upgrade', { channel, ids }),
  deleteNode: (id: string) =>
    request(`/api/nodes/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  users: () => request('/api/users'),
  enrollmentTokens: () => request('/api/enrollment-tokens'),
  createEnrollmentToken: (body: unknown = {}) => post('/api/enrollment-tokens', body),
  deleteEnrollmentToken: (token: string) =>
    request(`/api/enrollment-tokens/${encodeURIComponent(token)}`, { method: 'DELETE' }),
  invites: () => request('/api/invites'),
  createInvite: (body: unknown) => post('/api/invites', body),
  deleteInvite: (token: string) =>
    request(`/api/invites/${encodeURIComponent(token)}`, { method: 'DELETE' }),
  updateUserRole: (username: string, role: string) =>
    request(`/api/users/${encodeURIComponent(username)}`, {
      method: 'PUT',
      body: JSON.stringify({ role }),
    }),
  deleteUser: (username: string) =>
    request(`/api/users/${encodeURIComponent(username)}`, { method: 'DELETE' }),
}
