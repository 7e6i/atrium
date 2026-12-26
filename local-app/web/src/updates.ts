import { ref, watch } from 'vue'
import { api } from './api.ts'
import { preferredChannel, preReleaseUpdates } from './releaseChannel.ts'
import { compareReleaseVersions, isReleaseVersion } from './versionRefresh.ts'

export interface ChannelCheck {
  channel: string
  current: string
  latest: string | null
  update_available: boolean
  checked?: boolean
  error?: string
  tag_name?: string
  published_at?: string
  commit?: string
}

export interface UpdateStatus {
  phase: 'idle' | 'authorizing' | 'installing' | 'restarting' | 'failed' | string
  channel?: string | null
  version?: string | null
  message?: string | null
  error?: string | null
  started_at_ms?: number
}

export interface ClientVersionInfo {
  version: string
  commit?: string
  channel?: string
  preferred_channel?: string
  owner?: string
  device_id?: string
  hostname?: string
  platform?: {
    os?: string
    arch?: string
    updatable?: boolean
  }
}

export interface ClientUpdateInfo {
  current: string
  version?: string
  preferred_channel: string
  stable: ChannelCheck
  dev: ChannelCheck
  status?: UpdateStatus
  updatable?: boolean
  platform?: {
    os?: string
    arch?: string
    asset_available?: boolean
  }
  local?: {
    version?: string
    commit?: string
    device_id?: string
    hostname?: string
  }
}

export const localVersion = ref<ClientVersionInfo | null>(null)
export const clientUpdateInfo = ref<ClientUpdateInfo | null>(null)
export const updateCheckLoading = ref(false)

export function cleanVersion(raw: unknown): string {
  return String(raw ?? '').trim().replace(/^v/i, '')
}

export function hasNewerBuild(current: unknown, candidate: unknown): boolean {
  const cur = cleanVersion(current)
  const next = cleanVersion(candidate)
  if (!next) return false
  if (isReleaseVersion(cur) && isReleaseVersion(next)) {
    return compareReleaseVersions(next, cur) > 0
  }
  // A local/dev build is replaced by any published release build.
  return !isReleaseVersion(cur) && isReleaseVersion(next)
}

export function availableUpdate(
  info: ClientUpdateInfo | null | undefined,
  includeDev: boolean,
): { channel: 'stable' | 'dev'; version: string } | null {
  if (!info) return null
  const current = info.local?.version || info.current
  const channels: ('stable' | 'dev')[] = includeDev ? ['stable', 'dev'] : ['stable']
  let best: { channel: 'stable' | 'dev'; version: string } | null = null
  for (const channel of channels) {
    const check = info[channel]
    const latest = cleanVersion(check?.latest)
    if (!latest || !hasNewerBuild(current, latest)) continue
    if (!best || compareReleaseVersions(latest, best.version) > 0) {
      best = { channel, version: latest }
    }
  }
  return best
}

export async function refreshLocalVersion(): Promise<void> {
  try {
    localVersion.value = await api.clientVersion()
  } catch {
    // Local version is informational; the client may be restarting.
  }
}

export async function refreshClientUpdate(): Promise<void> {
  updateCheckLoading.value = true
  try {
    const info = (await api.clientUpdate()) as ClientUpdateInfo
    clientUpdateInfo.value = info
    if (!localVersion.value) {
      try {
        localVersion.value = await api.clientVersion()
      } catch {
        // Keep the update payload's local summary as a fallback.
        if (info.local) {
          localVersion.value = {
            version: info.local.version || info.current,
            commit: info.local.commit,
            device_id: info.local.device_id,
            hostname: info.local.hostname,
            preferred_channel: info.preferred_channel,
            platform: {
              os: info.platform?.os,
              arch: info.platform?.arch,
              updatable: info.updatable,
            },
          }
        }
      }
    }
  } catch {
    // GitHub may be unreachable; keep the last known check.
  } finally {
    updateCheckLoading.value = false
  }
}

export function useUpdates() {
  const stop = watch(preReleaseUpdates, () => {
    void refreshClientUpdate()
  })
  return {
    localVersion,
    updateInfo: clientUpdateInfo,
    loading: updateCheckLoading,
    preferredChannel,
    refresh: refreshClientUpdate,
    stop,
  }
}
