<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue'
import { api, repoFileUrl, repoTreeFileUrl, uploadRepoTreeFile } from '../api'
import { formatBytes } from '../format'
import {
  SIZE_FILTERS,
  SORT_FIELDS,
  TYPE_FILTERS,
  baseName,
  createEntryMatcher,
  entryTypeLabel,
  sortEntries,
  type ExplorerEntry,
  type SizeFilter,
  type SortDir,
  type SortField,
  type TypeFilter,
} from '../explorerQuery'
import { clearTreeCache, loadTreeCache, saveTreeCache } from '../treeCache'

const emit = defineEmits(['navigate'])
const props = defineProps({
  owner: { type: String, required: true },
  title: { type: String, default: 'Snapshot history' },
  description: {
    type: String,
    default:
      'Every backup of your Atrium is a snapshot. Pick one, walk its folders and download a file without restoring the whole tree.',
  },
  compact: { type: Boolean, default: false },
  latestOnly: { type: Boolean, default: false },
})

type Snapshot = {
  id: string
  time: string
  host?: string
  label?: string
  paths?: string[]
  files?: number
  bytes?: number
  added_bytes?: number
}
type Entry = {
  path: string
  kind: string
  size?: number
  mtime?: string | null
  mtime_ms?: number | null
  copies?: number
  downloadable?: boolean
  nodes?: Record<string, string>
}
type TreeNode = {
  id: string
  name?: string
  hostname?: string
  online?: boolean
  last_seen?: number
  manifest_updated_at?: number | null
}

type ClientRoot = {
  name: string
  path: string
  exists?: boolean
}

const snapshots = ref<Snapshot[]>([])
const loading = ref(false)
const error = ref('')
const locked = ref(false)
const roots = ref<ClientRoot[]>([])
const rootsLoaded = ref(false)
const rootsAvailable = ref(true)
const rootSuggested = ref('~/Atrium')
const rootOpen = ref(false)
const rootNewOpen = ref(false)
const rootPath = ref('')
const rootInput = ref<HTMLInputElement | null>(null)
const rootRemoveBusy = ref('')
const rootError = ref('')
const rootBusy = ref(false)
const rootNotice = ref('')
let rootNoticeTimer: number | undefined
const empty = ref(false)
const selectedId = ref('')
const currentPath = ref('')
const entries = ref<Entry[]>([])
const entriesLoading = ref(false)
const entriesError = ref('')
const treeNodes = ref<TreeNode[]>([])
const treeEntries = ref<Entry[]>([])
const fullTreeReady = ref(false)
const fullTreeTruncated = ref(false)
const fullTreeFallback = ref(false)
const fullTreeBusy = ref(false)
let treeLoadSeq = 0
const searchQuery = ref('')
const typeFilter = ref<TypeFilter>('all')
const sizeFilter = ref<SizeFilter>('any')
const sortField = ref<SortField>('kind')
const sortDir = ref<SortDir>('asc')
const uploadInput = ref<HTMLInputElement | null>(null)
const uploadFolderInput = ref<HTMLInputElement | null>(null)
const uploading = ref(false)
const uploadStatus = ref('')
const uploadError = ref('')
const uploadPercent = ref(0)
const uploadCurrent = ref('')
const uploadIndex = ref(0)
const uploadTotal = ref(0)
const uploadFolder = ref('/')
let uploadNoticeTimer: number | undefined
type UploadItem = { file: File; relativePath: string }
const draggingFiles = ref(false)
const dropHoverFolder = ref<string | null>(null)
type FolderCacheEntry = { entries: Entry[]; nodes?: TreeNode[] }
// Visited folders paint instantly while the live view revalidates in the
// background. Snapshots are immutable; for the live tree the server remains
// the source of truth and replaces the cache on every response/poll.
const folderCache = new Map<string, FolderCacheEntry>()
const nodeSpan = computed(() => Math.max(treeNodes.value.length, 1))

const selected = computed(() => snapshots.value.find((s) => s.id === selectedId.value) || null)
const folders = computed(() => entries.value.filter((e) => e.kind === 'dir'))
const files = computed(() => entries.value.filter((e) => e.kind !== 'dir'))
const searchActive = computed(
  () =>
    searchQuery.value.trim().length > 0 ||
    typeFilter.value !== 'all' ||
    sizeFilter.value !== 'any',
)
const showSearchResults = computed(
  () => props.latestOnly && fullTreeReady.value && searchActive.value,
)
const tableColspan = computed(() => 6 + (showSearchResults.value ? 1 : 0) + nodeSpan.value)
const explorerDisabled = computed(() => !props.latestOnly || !fullTreeReady.value)
const explorerDisabledReason = computed(() => {
  if (!props.latestOnly) return ''
  if (fullTreeReady.value) return ''
  if (fullTreeTruncated.value) {
    return 'This Atrium is too large for whole-tree search. Browse folders instead.'
  }
  if (loading.value) return 'Loading your Atrium…'
  return 'Whole-tree search is unavailable right now. Browse folders instead.'
})
const visibleEntries = computed<Entry[]>(() => {
  if (!props.latestOnly) return entries.value
  if (fullTreeReady.value) {
    const list = searchActive.value
      ? treeEntries.value.filter(
          createEntryMatcher(searchQuery.value, typeFilter.value, sizeFilter.value),
        )
      : directChildren(treeEntries.value, currentPath.value)
    return sortEntries(list, sortField.value, sortDir.value)
  }
  return sortEntries(entries.value, sortField.value, sortDir.value)
})
const explorerResultSummary = computed(() => {
  if (!showSearchResults.value) return ''
  const count = visibleEntries.value.length
  return `${count} match${count === 1 ? '' : 'es'} across all folders`
})
const crumbs = computed(() => {
  const out = [{ label: 'root', path: '' }]
  let acc = ''
  for (const part of currentPath.value.split('/').filter(Boolean)) {
    acc = acc ? `${acc}/${part}` : part
    out.push({ label: part, path: acc })
  }
  return out
})
const currentFolderLabel = computed(() => (currentPath.value ? `/${currentPath.value}` : '/'))
const uploadDisabledReason = computed(() => {
  if (uploading.value) return 'Upload in progress'
  if (loading.value) return 'Loading backups…'
  if (locked.value) return 'Unlock encryption to upload files'
  return ''
})
const uploadButtonTitle = computed(
  () => uploadDisabledReason.value || `Upload files to ${currentFolderLabel.value}`,
)
const uploadButtonLabel = computed(() => (uploading.value ? 'Uploading…' : 'Upload files'))
const uploadFolderButtonTitle = computed(
  () => uploadDisabledReason.value || `Upload a folder to ${currentFolderLabel.value}`,
)

function directChildren(tree: Entry[], parent: string): Entry[] {
  const prefix = parent ? `${parent}/` : ''
  const out: Entry[] = []
  for (const entry of tree) {
    if (!entry.path.startsWith(prefix)) continue
    const rest = entry.path.slice(prefix.length)
    if (!rest || rest.includes('/')) continue
    out.push(entry)
  }
  return out
}

function entryName(entry: Entry): string {
  return fullTreeReady.value ? baseName(entry.path) : entry.path
}

function entryTargetPath(entry: Entry): string {
  return fullTreeReady.value ? entry.path : joinPath(currentPath.value, entry.path)
}

function formatEntryDate(entry: Entry): string {
  const ms = entry.mtime_ms ?? (entry.mtime ? Date.parse(entry.mtime) : NaN)
  if (!Number.isFinite(ms) || (ms as number) <= 0) return '—'
  return new Date(ms as number).toLocaleString()
}

function explorerTypeLabel(entry: Entry): string {
  return entryTypeLabel(entry as ExplorerEntry)
}

function joinPath(base: string, name: string): string {
  return base ? `${base}/${name}` : name
}

function formatTime(value: string): string {
  const date = new Date(value)
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString()
}

function copyLabel(copies?: number): string {
  const n = copies || 0
  return n >= 3 ? '3+' : String(n)
}

function copyClass(copies?: number): string {
  const n = copies || 0
  if (n <= 1) return 'copy-1'
  if (n === 2) return 'copy-2'
  return 'copy-3'
}

function copyTitle(copies?: number): string {
  const n = copies || 0
  if (n >= 3) return `${n} copies`
  return n === 1 ? '1 copy' : `${n} copies`
}

function nodeStatus(entry: Entry, node: TreeNode): string {
  return entry.nodes?.[node.id] || ''
}

function nodeLabel(node: TreeNode): string {
  const name = node.name || node.id
  return node.hostname && node.hostname !== name ? `${name} (${node.hostname})` : name
}

function nodeStatusTitle(entry: Entry, node: TreeNode): string {
  const status = nodeStatus(entry, node)
  const label = nodeLabel(node)
  const offline = node.online === false ? ' (node offline)' : ''
  if (status === 'local') return `${label}: local only — not yet in a snapshot${offline}`
  if (status === 'synced') return `${label}: synced — local copy and snapshot${offline}`
  if (status === 'cloud') return `${label}: cloud only — in a snapshot, not on this node's disk${offline}`
  if (node.manifest_updated_at == null) return `${label}: no live report yet${offline}`
  return `${label}: not present${offline}`
}

function isLocked(err: any): boolean {
  return err?.status === 423
}

function markLocked() {
  locked.value = true
  clearTreeCache(props.owner)
}

const hasAnyRoot = computed(() => roots.value.length > 0)

function showRootNotice(message: string) {
  rootNotice.value = message
  if (window.setTimeout) {
    window.clearTimeout(rootNoticeTimer)
    rootNoticeTimer = window.setTimeout(() => {
      rootNotice.value = ''
    }, 8000)
  }
}

async function loadRoots() {
  try {
    const res = await api.clientRoots()
    roots.value = res?.roots || []
    rootSuggested.value = String(res?.suggested_path || '~/Atrium')
    rootsAvailable.value = true
  } catch {
    rootsAvailable.value = false
  } finally {
    rootsLoaded.value = true
  }
}

function openRootManager() {
  rootError.value = ''
  rootNotice.value = ''
  rootNewOpen.value = false
  rootPath.value = ''
  rootOpen.value = true
  void loadRoots()
}

function startNewRoot() {
  rootError.value = ''
  rootNewOpen.value = true
  rootPath.value = ''
  void nextTick(() => rootInput.value?.focus())
}

function closeRootManager() {
  rootOpen.value = false
  rootNewOpen.value = false
  rootPath.value = ''
  rootError.value = ''
}

function onRootModalKeydown(event: KeyboardEvent) {
  if (!rootOpen.value || event.key !== 'Escape') return
  event.preventDefault()
  closeRootManager()
}

async function saveRoot() {
  rootError.value = ''
  rootNotice.value = ''
  if (!rootNewOpen.value && rootOpen.value) {
    closeRootManager()
    return
  }
  const path = rootPath.value.trim()
  if (!path) {
    rootError.value = 'Enter a folder path for your Atrium.'
    return
  }
  rootBusy.value = true
  try {
    const res = await api.addClientRoot({ path })
    roots.value = res?.roots || []
    rootSuggested.value = String(res?.suggested_path || rootSuggested.value)
    rootsAvailable.value = true
    rootsLoaded.value = true
    rootNewOpen.value = false
    rootPath.value = ''
    await loadSnapshots()
    showRootNotice(
      `${path} is now an Atrium root. Files in it are shown here and backed up when storage is available.`,
    )
  } catch (err: any) {
    rootError.value = err?.message || 'Could not save the Atrium root.'
  } finally {
    rootBusy.value = false
  }
}

async function removeRoot(root: ClientRoot) {
  rootError.value = ''
  rootNotice.value = ''
  rootRemoveBusy.value = root.path
  try {
    const res = await api.removeClientRoot(root.path)
    roots.value = res?.roots || []
    rootSuggested.value = String(res?.suggested_path || rootSuggested.value)
    await loadSnapshots()
    showRootNotice(`Removed ${root.path} from Atrium roots. Files on disk were not deleted.`)
  } catch (err: any) {
    rootError.value = err?.message || 'Could not remove the Atrium root.'
  } finally {
    rootRemoveBusy.value = ''
  }
}

function folderKey(owner: string, snapshot: string, path: string): string {
  return `${owner}\u0000${props.latestOnly ? 'live' : snapshot}\u0000${path}`
}

function sameJson(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b)
}

function applyEntries(next: Entry[], nextNodes?: TreeNode[]) {
  if (!sameJson(next, entries.value)) entries.value = next
  if (nextNodes && !sameJson(nextNodes, treeNodes.value)) treeNodes.value = nextNodes
}

function resetExplorerState() {
  treeEntries.value = []
  fullTreeReady.value = false
  fullTreeTruncated.value = false
  fullTreeFallback.value = false
  fullTreeBusy.value = false
  treeLoadSeq += 1
  searchQuery.value = ''
  typeFilter.value = 'all'
  sizeFilter.value = 'any'
  sortField.value = 'kind'
  sortDir.value = 'asc'
}

async function loadSnapshots() {
  folderCache.clear()
  snapshots.value = []
  entries.value = []
  selectedId.value = ''
  currentPath.value = ''
  treeNodes.value = []
  error.value = ''
  entriesError.value = ''
  entriesLoading.value = false
  locked.value = false
  empty.value = false
  if (!props.owner) return
  if (props.latestOnly) {
    resetExplorerState()
    const cached = loadTreeCache(props.owner)
    if (cached) {
      // Paint the cached tree immediately, then revalidate silently.
      treeEntries.value = cached.entries as Entry[]
      treeNodes.value = cached.nodes as TreeNode[]
      fullTreeReady.value = true
      loading.value = false
      await loadFullTree(true)
    } else {
      loading.value = true
      try {
        await loadFullTree(false)
      } finally {
        loading.value = false
      }
    }
    return
  }
  loading.value = true
  try {
    const result = await api.repoSnapshots(props.owner)
    snapshots.value = result.snapshots || []
    if (snapshots.value.length) {
      selectedId.value = snapshots.value[0].id
      // The explorer shows the newest snapshot immediately; without this the
      // table rendered "This folder is empty" until a folder was opened.
      await loadEntries()
    }
  } catch (err: any) {
    if (isLocked(err)) markLocked()
    else if (err?.status === 404) empty.value = true
    else error.value = err.message
  } finally {
    loading.value = false
  }
}

async function loadFullTree(silent = false) {
  const owner = props.owner
  if (!owner || !props.latestOnly || fullTreeBusy.value) return
  const seq = ++treeLoadSeq
  fullTreeBusy.value = true
  const stillHere = () => props.owner === owner && props.latestOnly
  try {
    const result = await api.repoTreeAll(owner)
    if (!stillHere()) return
    if (result?.truncated) {
      treeEntries.value = []
      treeNodes.value = result.nodes || []
      fullTreeReady.value = false
      fullTreeTruncated.value = true
      fullTreeFallback.value = true
      clearTreeCache(owner)
      searchQuery.value = ''
      typeFilter.value = 'all'
      sizeFilter.value = 'any'
      locked.value = false
      entriesError.value = ''
      empty.value = false
      await loadEntries(false)
      return
    }
    const next: Entry[] = result.entries || []
    const nextNodes: TreeNode[] = result.nodes || []
    if (!sameJson(next, treeEntries.value)) treeEntries.value = next
    if (!sameJson(nextNodes, treeNodes.value)) treeNodes.value = nextNodes
    fullTreeReady.value = true
    fullTreeTruncated.value = false
    fullTreeFallback.value = false
    entriesError.value = ''
    empty.value = false
    locked.value = false
    saveTreeCache(owner, treeEntries.value, treeNodes.value)
  } catch (err: any) {
    if (!stillHere()) return
    if (isLocked(err)) {
      markLocked()
      return
    }
    if (silent && fullTreeReady.value) {
      // Keep the cached tree on a transient refresh error; the next poll retries.
      return
    }
    // The whole-tree endpoint is unavailable (for example an older control
    // plane). Fall back to folder-at-a-time browsing with controls disabled.
    treeEntries.value = []
    fullTreeReady.value = false
    fullTreeTruncated.value = false
    fullTreeFallback.value = true
    clearTreeCache(owner)
    await loadEntries(false)
  } finally {
    if (seq === treeLoadSeq) fullTreeBusy.value = false
  }
}

async function loadEntries(silent = false) {
  const owner = props.owner
  const path = currentPath.value
  const snapshot = selectedId.value
  if (!owner) return
  const latestOnly = props.latestOnly
  const key = folderKey(owner, snapshot, path)
  const cached = folderCache.get(key)
  if (!silent) {
    entriesError.value = ''
    if (cached) {
      applyEntries(cached.entries, cached.nodes)
      entriesLoading.value = false
    } else {
      entries.value = []
      entriesLoading.value = true
    }
  }
  const stillHere = () =>
    props.owner === owner &&
    currentPath.value === path &&
    (latestOnly || selectedId.value === snapshot)
  try {
    if (latestOnly) {
      const result = await api.repoTree(owner, path)
      if (!stillHere()) return
      const next: Entry[] = result.entries || []
      const nextNodes: TreeNode[] = result.nodes || []
      folderCache.set(key, { entries: next, nodes: nextNodes })
      applyEntries(next, nextNodes)
      entriesError.value = ''
      empty.value = false
      locked.value = false
    } else {
      if (!snapshot) return
      const result = await api.repoLs(owner, snapshot, path)
      if (!stillHere()) return
      const next: Entry[] = result.entries || []
      folderCache.set(key, { entries: next })
      applyEntries(next)
      entriesError.value = ''
    }
  } catch (err: any) {
    if (isLocked(err)) {
      markLocked()
      return
    }
    if (!stillHere()) return
    if (silent) return
    if (err?.status === 404) {
      folderCache.delete(key)
      entries.value = []
      if (!path) empty.value = true
    } else {
      entriesError.value = err.message
    }
  } finally {
    if (!silent && stillHere()) entriesLoading.value = false
  }
}

function openFolder(entry: Entry) {
  if (entry.kind !== 'dir') return
  currentPath.value = entryTargetPath(entry)
  if (searchActive.value) {
    searchQuery.value = ''
    typeFilter.value = 'all'
    sizeFilter.value = 'any'
  }
  if (!fullTreeReady.value) loadEntries()
}

function goTo(path: string) {
  if (path === currentPath.value) return
  currentPath.value = path
  if (searchActive.value) {
    searchQuery.value = ''
    typeFilter.value = 'all'
    sizeFilter.value = 'any'
  }
  if (!fullTreeReady.value) loadEntries()
}

function clearSearch() {
  searchQuery.value = ''
  typeFilter.value = 'all'
  sizeFilter.value = 'any'
}

function toggleSortDir() {
  sortDir.value = sortDir.value === 'asc' ? 'desc' : 'asc'
}

function selectSnapshot(id: string) {
  if (id === selectedId.value) return
  selectedId.value = id
  currentPath.value = ''
  loadEntries()
}

function fileHref(entry: Entry): string {
  const path = entryTargetPath(entry)
  if (props.latestOnly) {
    return repoTreeFileUrl(props.owner, path)
  }
  return repoFileUrl(props.owner, selectedId.value, path)
}

function clearUploadNotice() {
  if (uploadNoticeTimer) {
    window.clearTimeout(uploadNoticeTimer)
    uploadNoticeTimer = undefined
  }
  uploadStatus.value = ''
}

function pickUploadFiles() {
  if (uploading.value || loading.value || locked.value) return
  uploadError.value = ''
  clearUploadNotice()
  uploadInput.value?.click()
}

async function onUploadPicked(event: Event) {
  const input = event.target as HTMLInputElement
  const picked = input.files ? Array.from(input.files) : []
  input.value = ''
  if (!picked.length) return
  await uploadFiles(
    picked.map((file) => ({ file, relativePath: file.name })),
    currentPath.value,
  )
}

function pickUploadFolder() {
  if (uploading.value || loading.value || locked.value) return
  uploadError.value = ''
  clearUploadNotice()
  uploadFolderInput.value?.click()
}

async function onUploadFolderPicked(event: Event) {
  const input = event.target as HTMLInputElement
  const picked = input.files ? Array.from(input.files) : []
  input.value = ''
  if (!picked.length) return
  const items = picked.map((file) => {
    const relativePath = String((file as any).webkitRelativePath || file.name).replace(/\\/g, '/')
    return { file, relativePath }
  })
  await uploadFiles(items, currentPath.value)
}

function hasFileDrag(event: DragEvent): boolean {
  if (!props.latestOnly || locked.value) return false
  const types = event.dataTransfer?.types
  return types ? Array.from(types).includes('Files') : false
}

function onAtriumDragEnter(event: DragEvent) {
  if (!hasFileDrag(event)) return
  event.preventDefault()
  draggingFiles.value = true
}

function onAtriumDragOver(event: DragEvent) {
  if (!hasFileDrag(event)) return
  event.preventDefault()
  if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy'
}

function onAtriumDragLeave(event: DragEvent) {
  if (!props.latestOnly) return
  const root = event.currentTarget as Node | null
  if (root && event.relatedTarget instanceof Node && root.contains(event.relatedTarget)) {
    return
  }
  draggingFiles.value = false
  dropHoverFolder.value = null
}

function entryDropTarget(entry: Entry): string {
  return entryTargetPath(entry)
}

function onFolderDragEnter(event: DragEvent, entry: Entry) {
  if (entry.kind !== 'dir' || !hasFileDrag(event)) return
  event.preventDefault()
  event.stopPropagation()
  draggingFiles.value = true
  dropHoverFolder.value = entryDropTarget(entry)
}

function onFolderDragOver(event: DragEvent, entry: Entry) {
  if (entry.kind !== 'dir' || !hasFileDrag(event)) return
  event.preventDefault()
  event.stopPropagation()
  if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy'
  draggingFiles.value = true
  dropHoverFolder.value = entryDropTarget(entry)
}

function onFolderDragLeave(event: DragEvent, entry: Entry) {
  if (entry.kind !== 'dir' || !props.latestOnly) return
  const row = event.currentTarget as Node | null
  if (row && event.relatedTarget instanceof Node && row.contains(event.relatedTarget)) {
    return
  }
  if (dropHoverFolder.value === entryDropTarget(entry)) {
    dropHoverFolder.value = null
  }
}

async function readDroppedEntry(entry: any, prefix: string, out: UploadItem[]): Promise<void> {
  if (!entry) return
  if (entry.isFile) {
    const file: File | null = await new Promise((resolve) =>
      entry.file(
        (f: File) => resolve(f),
        () => resolve(null),
      ),
    )
    if (file) out.push({ file, relativePath: prefix ? `${prefix}/${file.name}` : file.name })
    return
  }
  if (entry.isDirectory) {
    const reader = entry.createReader()
    const children: any[] = []
    // readEntries returns batches (often 100) until an empty batch.
    for (;;) {
      const batch: any[] | null = await new Promise((resolve) =>
        reader.readEntries(
          (items: any[]) => resolve(items),
          () => resolve(null),
        ),
      )
      if (!batch || batch.length === 0) break
      children.push(...batch)
    }
    const childPrefix = prefix ? `${prefix}/${entry.name}` : entry.name
    for (const child of children) {
      await readDroppedEntry(child, childPrefix, out)
    }
  }
}

async function collectDroppedItems(dt: DataTransfer): Promise<UploadItem[]> {
  const items: UploadItem[] = []
  const entries: any[] = []
  for (const item of Array.from(dt.items || [])) {
    if (item.kind !== 'file') continue
    const getAsEntry = (item as any).webkitGetAsEntry
    if (typeof getAsEntry === 'function') {
      const entry = getAsEntry.call(item)
      if (entry) entries.push(entry)
    }
  }
  if (entries.length) {
    for (const entry of entries) await readDroppedEntry(entry, '', items)
    if (items.length) return items
  }
  for (const file of Array.from(dt.files || [])) {
    items.push({ file, relativePath: file.name })
  }
  return items
}

async function handleDroppedFiles(dt: DataTransfer | null, destination: string) {
  if (!dt) return
  if (uploading.value || loading.value || locked.value) {
    uploadError.value = uploading.value ? 'An upload is already in progress.' : ''
    return
  }
  let items: UploadItem[] = []
  try {
    items = await collectDroppedItems(dt)
  } catch (err: any) {
    uploadError.value = `Could not read dropped files: ${err?.message || 'unknown error'}`
    return
  }
  if (!items.length) {
    uploadError.value = 'No files were found in the drop.'
    return
  }
  await uploadFiles(items, destination)
}

async function onAtriumDrop(event: DragEvent) {
  if (!hasFileDrag(event)) return
  event.preventDefault()
  draggingFiles.value = false
  dropHoverFolder.value = null
  await handleDroppedFiles(event.dataTransfer, currentPath.value)
}

async function onFolderDrop(event: DragEvent, entry: Entry) {
  if (entry.kind !== 'dir' || !hasFileDrag(event)) return
  event.preventDefault()
  event.stopPropagation()
  draggingFiles.value = false
  dropHoverFolder.value = null
  await handleDroppedFiles(event.dataTransfer, entryDropTarget(entry))
}

async function uploadFiles(items: UploadItem[], destination = currentPath.value) {
  if (uploading.value || !props.owner || !items.length) return
  const destinationLabel = destination ? `/${destination}` : '/'
  const destinationKey = folderKey(props.owner, selectedId.value, destination)
  uploadError.value = ''
  clearUploadNotice()
  uploadFolder.value = destinationLabel
  uploading.value = true
  uploadTotal.value = items.length
  uploadIndex.value = 0
  uploadPercent.value = 0
  uploadCurrent.value = ''
  let uploaded = 0
  const failures: string[] = []
  try {
    for (let i = 0; i < items.length; i++) {
      const item = items[i]
      uploadIndex.value = i + 1
      uploadCurrent.value = item.relativePath
      uploadPercent.value = 0
      const path = joinPath(destination, item.relativePath)
      try {
        await uploadRepoTreeFile(props.owner, path, item.file, (loaded, total) => {
          uploadPercent.value =
            total > 0 ? Math.min(100, Math.round((loaded / total) * 100)) : 100
        })
        uploaded += 1
      } catch (err: any) {
        if (isLocked(err)) {
          markLocked()
          failures.push(`${item.relativePath}: ${err?.message || 'upload failed'}`)
          break
        }
        failures.push(`${item.relativePath}: ${err?.message || 'upload failed'}`)
      }
    }
  } finally {
    uploading.value = false
    uploadCurrent.value = ''
    uploadPercent.value = 0
  }
  if (uploaded > 0) {
    if (currentPath.value === destination) {
      await loadEntries(true)
    } else {
      folderCache.delete(destinationKey)
    }
    if (props.latestOnly && fullTreeReady.value) await loadFullTree(true)
    uploadStatus.value =
      `${uploaded} ${uploaded === 1 ? 'file' : 'files'} uploaded to ${destinationLabel}` +
      (failures.length ? ` (${failures.length} failed)` : '')
    if (window.setTimeout) {
      uploadNoticeTimer = window.setTimeout(() => {
        uploadStatus.value = ''
      }, 8000)
    }
  }
  if (failures.length) uploadError.value = failures.join('; ')
}
watch(
  () => props.owner,
  (next, prev) => {
    if (prev && prev !== next) clearTreeCache(prev)
    rootNotice.value = ''
    uploadError.value = ''
    clearUploadNotice()
    if (props.latestOnly) void loadRoots()
    void loadSnapshots()
  },
  { immediate: true },
)

// The Atrium page is a live view: every node backs up in the background, so
// poll the logical tree (and catch up immediately when the tab is focused)
// instead of making the user refresh the page.
let pollTimer: ReturnType<typeof setInterval> | null = null
let lastPoll = 0
let pollInFlight = false

async function pollTree() {
  if (!props.latestOnly || !props.owner) return
  if (loading.value || entriesLoading.value || uploading.value || locked.value || pollInFlight)
    return
  if (typeof document !== 'undefined' && document.hidden) return
  if (!fullTreeReady.value && !fullTreeFallback.value) return
  lastPoll = Date.now()
  pollInFlight = true
  try {
    if (fullTreeReady.value) await loadFullTree(true)
    else await loadEntries(true)
  } finally {
    pollInFlight = false
  }
}

function onVisibility() {
  if (typeof document !== 'undefined' && !document.hidden && Date.now() - lastPoll > 2000) {
    pollTree()
  }
}

onMounted(() => {
  if (!props.latestOnly) return
  void loadRoots()
  pollTimer = setInterval(pollTree, 2000)
  document.addEventListener('visibilitychange', onVisibility)
  window.addEventListener('focus', onVisibility)
  window.addEventListener('keydown', onRootModalKeydown)
})

onUnmounted(() => {
  if (pollTimer) clearInterval(pollTimer)
  if (rootNoticeTimer) window.clearTimeout(rootNoticeTimer)
  if (uploadNoticeTimer) window.clearTimeout(uploadNoticeTimer)
  document.removeEventListener('visibilitychange', onVisibility)
  window.removeEventListener('focus', onVisibility)
  window.removeEventListener('keydown', onRootModalKeydown)
})
</script>

<template>
  <section
    :class="[latestOnly ? 'browser-flat' : 'card', { 'atrium-dragging': latestOnly && draggingFiles }]"
    @dragenter="onAtriumDragEnter"
    @dragover="onAtriumDragOver"
    @dragleave="onAtriumDragLeave"
    @drop="onAtriumDrop"
  >
    <div v-if="latestOnly && draggingFiles" class="atrium-drop-overlay" aria-hidden="true">
      <div class="atrium-drop-card">
        <strong>Drop to upload</strong>
        <span v-if="dropHoverFolder">
          to /{{ dropHoverFolder }} <em>(hovering folder)</em>
        </span>
        <span v-else>
          to {{ currentPath ? `/${currentPath}` : 'the root Atrium' }}
          <template v-if="fullTreeReady || entries.length"> · hover a folder to upload there</template>
        </span>
      </div>
    </div>
    <div v-if="!latestOnly" class="card-head">
      <div>
        <h2 class="card-title">{{ title }}</h2>
        <p class="card-desc">{{ description }}</p>
      </div>
    </div>

    <div v-if="locked" class="banner warn locked-banner">
      <span>Encryption is locked for this session. Sign out and sign in again to unlock it automatically.</span>
    </div>
    <div v-else-if="error" class="banner bad">{{ error }}</div>
    <div v-if="rootNotice" class="banner ok">{{ rootNotice }}</div>

    <template v-if="!locked">
      <input
        ref="uploadInput"
        class="upload-input"
        type="file"
        multiple
        tabindex="-1"
        aria-hidden="true"
        @change="onUploadPicked"
      />
      <input
        ref="uploadFolderInput"
        class="upload-input"
        type="file"
        webkitdirectory
        multiple
        tabindex="-1"
        aria-hidden="true"
        @change="onUploadFolderPicked"
      />
      <div v-if="latestOnly && (uploading || uploadError || uploadStatus)" class="upload-feedback">
        <div v-if="uploading" class="upload-progress">
          <div class="progress-meta">
            <span>
              Uploading {{ uploadCurrent }} ({{ uploadIndex }} of {{ uploadTotal }}) to
              {{ uploadFolder }}
            </span>
            <span>{{ uploadPercent }}%</span>
          </div>
          <div class="progress">
            <div :style="{ width: uploadPercent + '%' }"></div>
          </div>
        </div>
        <div v-if="uploadError" class="banner bad">{{ uploadError }}</div>
        <div v-else-if="uploadStatus" class="banner ok">{{ uploadStatus }}</div>
      </div>
      <div
        v-if="
          latestOnly &&
          rootsAvailable &&
          rootsLoaded &&
          !hasAnyRoot &&
          entries.length === 0 &&
          !loading &&
          !entriesError
        "
        class="card setup-root-card"
      >
        <h2 class="card-title">Set up your Atrium</h2>
        <p class="card-desc">
          Choose a folder on this computer for your Atrium. The folder is created if it doesn't
          exist; files in it appear here and are backed up when storage is available.
        </p>
        <div v-if="rootError" class="banner bad">{{ rootError }}</div>
        <form @submit.prevent="saveRoot">
          <div class="form-grid">
            <div class="field span-2">
              <label for="atrium-setup-root">Atrium folder</label>
              <input
                id="atrium-setup-root"
                v-model.trim="rootPath"
                type="text"
                spellcheck="false"
                :placeholder="rootSuggested"
                required
              />
              <span class="hint">
                Suggested: <code>{{ rootSuggested }}</code>. You can point it at any folder on this
                computer.
              </span>
            </div>
          </div>
          <button class="btn btn-primary" type="submit" :disabled="rootBusy || !rootPath">
            {{ rootBusy ? 'Setting up…' : 'Set up Atrium' }}
          </button>
        </form>
        <div class="btn-row upload-setup-row">
          <button
            class="btn"
            type="button"
            :disabled="uploading || loading"
            :title="uploadButtonTitle"
            @click="pickUploadFiles"
          >
            {{ uploadButtonLabel }}
          </button>
          <button
            class="btn"
            type="button"
            :disabled="uploading || loading"
            :title="uploadFolderButtonTitle"
            @click="pickUploadFolder"
          >
            Upload folder
          </button>
          <span class="hint">
            Or upload files straight to the pool; they stay cloud-only until a node restores them.
          </span>
        </div>
      </div>
      <template v-else>
      <div v-if="loading" class="empty-state">Loading backups…</div>
      <div v-else-if="latestOnly && empty && entries.length === 0 && !entriesError" class="empty-state">
        <div>
          Nothing is backed up yet. Files you add to your Atrium roots appear here after the first backup.
        </div>
        <div class="btn-row" style="margin-top: 8px; justify-content: center">
          <button
            class="btn btn-primary"
            type="button"
            :disabled="uploading || loading"
            :title="uploadButtonTitle"
            @click="pickUploadFiles"
          >
            {{ uploadButtonLabel }}
          </button>
          <button
            class="btn"
            type="button"
            :disabled="uploading || loading"
            :title="uploadFolderButtonTitle"
            @click="pickUploadFolder"
          >
            Upload folder
          </button>
          <button
            class="btn"
            type="button"
            :disabled="loading || uploading"
            @click="openRootManager"
          >
            Manage Atrium roots
          </button>
          <button
            class="btn"
            type="button"
            :disabled="loading || uploading"
            @click="loadSnapshots"
          >
            Check again
          </button>
        </div>
      </div>
      <div v-else-if="!latestOnly && snapshots.length === 0" class="empty-state">
        <div>No snapshots yet. The first backup adds one.</div>
        <button class="btn" type="button" style="margin-top: 8px" :disabled="loading" @click="loadSnapshots">
          Check again
        </button>
      </div>

      <!-- The Atrium page: the logical tree (newest backup of every node) as a plain table. -->
      <template v-else-if="latestOnly">
        <div class="atrium-toolbar">
          <div class="crumbs">
            <template v-for="(crumb, index) in crumbs" :key="crumb.path || 'root'">
              <span v-if="index > 0" class="crumb-sep">/</span>
              <button
                class="crumb"
                type="button"
                :disabled="crumb.path === currentPath"
                @click="goTo(crumb.path)"
              >
                {{ crumb.label }}
              </button>
            </template>
          </div>
          <div class="atrium-meta">
            <button
              class="btn btn-primary btn-xs"
              type="button"
              :disabled="uploading || loading"
              :title="uploadButtonTitle"
              @click="pickUploadFiles"
            >
              {{ uploadButtonLabel }}
            </button>
            <button
              class="btn btn-xs"
              type="button"
              :disabled="uploading || loading"
              :title="uploadFolderButtonTitle"
              @click="pickUploadFolder"
            >
              Upload folder
            </button>
            <button
              class="link-btn"
              type="button"
              :disabled="loading || fullTreeBusy || uploading"
              @click="openRootManager"
            >
              Manage Atrium roots
            </button>
            <button
              class="link-btn"
              type="button"
              :disabled="loading || fullTreeBusy || uploading"
              @click="loadSnapshots"
            >
              Refresh
            </button>
          </div>
        </div>

        <div class="explorer-controls">
          <div class="explorer-search-row">
            <input
              v-model="searchQuery"
              class="explorer-search"
              type="search"
              placeholder="Search names, paths, types, or size:>10mb"
              aria-label="Search your Atrium"
              spellcheck="false"
              :disabled="explorerDisabled"
              :title="
                explorerDisabled
                  ? explorerDisabledReason
                  : 'Search file and folder names, paths, extensions/types, or sizes (e.g. size:>10mb, size:10mb..100mb)'
              "
            />
            <button
              class="btn btn-xs"
              type="button"
              :disabled="explorerDisabled || !searchActive"
              :title="explorerDisabled ? explorerDisabledReason : 'Clear search and filters'"
              @click="clearSearch"
            >
              Clear
            </button>
          </div>
          <div class="explorer-filter-row">
            <label class="explorer-filter">
              <span>Type</span>
              <select
                v-model="typeFilter"
                :disabled="explorerDisabled"
                :title="explorerDisabled ? explorerDisabledReason : 'Filter by file type'"
              >
                <option v-for="option in TYPE_FILTERS" :key="option.value" :value="option.value">
                  {{ option.label }}
                </option>
              </select>
            </label>
            <label class="explorer-filter">
              <span>Size</span>
              <select
                v-model="sizeFilter"
                :disabled="explorerDisabled"
                :title="explorerDisabled ? explorerDisabledReason : 'Filter by file size'"
              >
                <option v-for="option in SIZE_FILTERS" :key="option.value" :value="option.value">
                  {{ option.label }}
                </option>
              </select>
            </label>
            <label class="explorer-filter">
              <span>Sort</span>
              <select
                v-model="sortField"
                :disabled="loading"
                :title="loading ? 'Loading your Atrium…' : 'Sort entries by'"
              >
                <option v-for="option in SORT_FIELDS" :key="option.value" :value="option.value">
                  {{ option.label }}
                </option>
              </select>
            </label>
            <button
              class="btn btn-xs explorer-sort-dir"
              type="button"
              :disabled="loading"
              :aria-label="sortDir === 'asc' ? 'Sort ascending' : 'Sort descending'"
              :title="
                loading
                  ? 'Loading your Atrium…'
                  : sortDir === 'asc'
                    ? 'Sort ascending (click for descending)'
                    : 'Sort descending (click for ascending)'
              "
              @click="toggleSortDir"
            >
              {{ sortDir === 'asc' ? 'Asc ↑' : 'Desc ↓' }}
            </button>
          </div>
          <div v-if="showSearchResults" class="hint explorer-hint">
            {{ explorerResultSummary }}
          </div>
          <div
            v-else-if="fullTreeTruncated || (!fullTreeReady && !loading && !fullTreeBusy)"
            class="hint explorer-hint"
          >
            {{
              fullTreeTruncated
                ? 'This Atrium is too large for whole-tree search. Browse folders below.'
                : 'Whole-tree search is unavailable right now. Browse folders below.'
            }}
          </div>
        </div>

        <div v-if="entriesError" class="banner bad">{{ entriesError }}</div>
        <div v-else class="tree-table-wrap">
        <table class="file-table">
          <thead>
            <tr>
              <th rowspan="2" scope="col">Name</th>
              <th v-if="showSearchResults" rowspan="2" scope="col">Path</th>
              <th rowspan="2" scope="col">Type</th>
              <th rowspan="2" scope="col" class="num">Size</th>
              <th rowspan="2" scope="col" class="num">Modified</th>
              <th rowspan="2" scope="col" class="num replicas-head">Replicas</th>
              <th :colspan="nodeSpan" scope="colgroup" class="nodes-group-head">Nodes</th>
              <th rowspan="2" scope="col" class="num" aria-label="Actions"></th>
            </tr>
            <tr>
              <template v-if="treeNodes.length">
                <th
                  v-for="node in treeNodes"
                  :key="'head:' + node.id"
                  scope="col"
                  class="node-subhead"
                  :class="{ offline: node.online === false }"
                  :title="nodeLabel(node) + (node.online === false ? ' (offline)' : '')"
                  :aria-label="nodeLabel(node) + (node.online === false ? ' (offline)' : '')"
                >
                  {{ node.name || node.id }}
                  <span v-if="node.online === false" class="offline-tag">offline</span>
                </th>
              </template>
              <th v-else scope="col" class="node-subhead muted">—</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="entry in visibleEntries"
              :key="(entry.kind === 'dir' ? 'dir:' : 'file:') + entry.path"
              class="file-row"
              :class="{
                'folder-row': entry.kind === 'dir',
                'folder-drop-available':
                  latestOnly && draggingFiles && entry.kind === 'dir',
                'folder-drop-target':
                  latestOnly &&
                  entry.kind === 'dir' &&
                  dropHoverFolder === entryTargetPath(entry),
              }"
              @click="entry.kind === 'dir' && openFolder(entry)"
              @dragenter="onFolderDragEnter($event, entry)"
              @dragover="onFolderDragOver($event, entry)"
              @dragleave="onFolderDragLeave($event, entry)"
              @drop="onFolderDrop($event, entry)"
            >
              <td class="file-name">
                <button
                  v-if="entry.kind === 'dir'"
                  class="link-btn file-open"
                  type="button"
                  :title="'Open ' + entryTargetPath(entry)"
                  @click.stop="openFolder(entry)"
                >
                  {{ entryName(entry) }}/
                </button>
                <span v-else>{{ entryName(entry) }}</span>
              </td>
              <td v-if="showSearchResults" class="file-path muted">
                {{ entry.path }}{{ entry.kind === 'dir' ? '/' : '' }}
              </td>
              <td class="muted">{{ explorerTypeLabel(entry) }}</td>
              <td class="num muted">
                {{ entry.kind === 'dir' ? '—' : formatBytes(entry.size || 0) }}
              </td>
              <td class="num muted">{{ formatEntryDate(entry) }}</td>
              <td class="num replicas-cell">
                <span
                  v-if="(entry.copies || 0) > 0"
                  class="copy-badge"
                  :class="copyClass(entry.copies)"
                  :title="copyTitle(entry.copies)"
                >{{ copyLabel(entry.copies) }}</span>
                <span v-else class="muted replicas-empty" title="No replica count yet">—</span>
              </td>
              <template v-for="node in treeNodes" :key="'entry-node:' + entry.path + ':' + node.id">
                <td class="node-status-cell" :title="nodeStatusTitle(entry, node)">
                  <span
                    v-if="nodeStatus(entry, node)"
                    role="img"
                    :aria-label="nodeStatusTitle(entry, node)"
                    class="node-status"
                    :class="'node-status-' + nodeStatus(entry, node)"
                  >
                    <svg v-if="nodeStatus(entry, node) === 'local'" viewBox="0 0 16 16" aria-hidden="true">
                      <ellipse cx="8" cy="3.6" rx="4.8" ry="2.1" />
                      <path d="M3.2 3.6v4.1c0 1.16 2.15 2.1 4.8 2.1s4.8-.94 4.8-2.1V3.6" />
                      <path d="M3.2 7.7v4.1c0 1.16 2.15 2.1 4.8 2.1s4.8-.94 4.8-2.1V7.7" />
                    </svg>
                    <svg v-else-if="nodeStatus(entry, node) === 'synced'" viewBox="0 0 16 16" aria-hidden="true">
                      <path d="M2 8a6 6 0 0 1 6-6 6.5 6.5 0 0 1 4.49 1.83L14 5.33" />
                      <path d="M14 2v3.33h-3.33" />
                      <path d="M14 8a6 6 0 0 1-6 6 6.5 6.5 0 0 1-4.49-1.83L2 10.67" />
                      <path d="M5.33 10.67H2v3.33" />
                    </svg>
                    <svg v-else viewBox="0 0 16 16" aria-hidden="true">
                      <path d="M4.7 12.2h6.9a2.5 2.5 0 0 0 .35-4.97 3.75 3.75 0 0 0-7.2-.9 2.85 2.85 0 0 0-.05 5.87z" />
                    </svg>
                  </span>
                </td>
              </template>
              <td v-if="!treeNodes.length" class="node-status-cell muted">—</td>
              <td class="num">
                <a
                  v-if="entry.kind === 'file' && entry.downloadable !== false"
                  class="link-btn"
                  :href="fileHref(entry)"
                  :download="entryName(entry)"
                >
                  Download
                </a>
              </td>
            </tr>
            <tr v-if="entriesLoading">
              <td :colspan="tableColspan" class="muted">Loading folder…</td>
            </tr>
            <tr v-else-if="visibleEntries.length === 0">
              <td :colspan="tableColspan" class="muted">
                {{ showSearchResults ? 'No files or folders match your search.' : 'This folder is empty.' }}
              </td>
            </tr>
          </tbody>
        </table>
        </div>
      </template>

      <!-- Snapshot history (used outside the Atrium page). -->
      <template v-else>
        <div class="snap-list">
          <button
            v-for="snap in snapshots"
            :key="snap.id"
            class="snap-row snap-pick"
            :class="{ active: snap.id === selectedId }"
            type="button"
            @click="selectSnapshot(snap.id)"
          >
            <span class="snap-name">{{ formatTime(snap.time) }}</span>
            <span class="snap-meta">
              <code>{{ snap.id.slice(0, 12) }}</code>
              <span>{{ snap.files ?? 0 }} file(s)</span>
              <span>{{ formatBytes(snap.bytes || 0) }}</span>
              <span v-if="!compact && snap.host">{{ snap.host }}</span>
            </span>
          </button>
        </div>

        <div v-if="selected" class="snap-browser">
          <div class="crumbs">
            <template v-for="(crumb, index) in crumbs" :key="crumb.path || 'root'">
              <span v-if="index > 0" class="crumb-sep">/</span>
              <button
                class="crumb"
                type="button"
                :disabled="crumb.path === currentPath"
                @click="goTo(crumb.path)"
              >
                {{ crumb.label }}
              </button>
            </template>
          </div>

          <div v-if="entriesError" class="banner bad">{{ entriesError }}</div>
          <div v-else-if="entriesLoading" class="empty-state">Loading folder…</div>
          <div v-else-if="folders.length === 0 && files.length === 0" class="empty-state">
            This folder is empty.
          </div>
          <template v-else>
            <button
              v-for="entry in folders"
              :key="'dir:' + entry.path"
              class="snap-row snap-folder"
              type="button"
              @click="openFolder(entry)"
            >
              <span class="snap-name">▸ {{ entry.path }}/</span>
              <span class="snap-meta">
                <span>folder</span>
                <span
                  v-if="(entry.copies || 0) > 0"
                  class="copy-badge"
                  :class="copyClass(entry.copies)"
                  :title="copyTitle(entry.copies)"
                >{{ copyLabel(entry.copies) }}</span>
              </span>
            </button>
            <div v-for="entry in files" :key="'file:' + entry.path" class="snap-row">
              <span class="snap-name">{{ entry.path }}</span>
              <span class="snap-meta">
                <span>{{ entry.kind === 'file' ? formatBytes(entry.size || 0) : entry.kind }}</span>
                <span
                  v-if="(entry.copies || 0) > 0"
                  class="copy-badge"
                  :class="copyClass(entry.copies)"
                  :title="copyTitle(entry.copies)"
                >{{ copyLabel(entry.copies) }}</span>
                <a
                  v-if="entry.kind === 'file'"
                  class="btn snap-download"
                  :href="fileHref(entry)"
                  :download="entry.path"
                >
                  Download
                </a>
              </span>
            </div>
          </template>
        </div>
      </template>
      </template>
    </template>

    <div v-if="latestOnly && rootOpen" class="modal-backdrop" @click.self="closeRootManager">
      <div class="modal">
        <form class="modal-form" @submit.prevent="saveRoot">
          <div class="modal-head">
            <h2 class="card-title">Atrium roots</h2>
            <button class="btn" type="button" @click="startNewRoot">New Root</button>
          </div>
          <div class="modal-body">
            <div v-if="rootError" class="banner bad">{{ rootError }}</div>
            <div v-if="rootNewOpen" class="field">
              <label for="atrium-new-root">New root folder</label>
              <input
                id="atrium-new-root"
                ref="rootInput"
                v-model.trim="rootPath"
                type="text"
                spellcheck="false"
                :placeholder="rootSuggested"
                required
              />
              <span class="hint">
                The folder is created if it doesn't exist. Files inside are backed up from this
                client when storage is available; existing files are never changed.
              </span>
            </div>
            <div class="atrium-roots-list">
              <div v-if="roots.length === 0" class="hint">No Atrium roots yet.</div>
              <div v-for="root in roots" :key="root.path" class="atrium-root-row">
                <div class="atrium-root-info">
                  <strong>{{ root.name }}</strong>
                  <code>{{ root.path }}</code>
                  <span v-if="root.exists === false" class="hint">Folder is missing</span>
                </div>
                <button
                  class="btn btn-xs btn-danger"
                  type="button"
                  :disabled="rootBusy || rootRemoveBusy === root.path"
                  @click="removeRoot(root)"
                >
                  {{ rootRemoveBusy === root.path ? 'Removing…' : 'Remove' }}
                </button>
              </div>
            </div>
          </div>
          <div class="modal-foot">
            <span></span>
            <div class="modal-actions">
              <button class="btn" type="button" :disabled="rootBusy" @click="closeRootManager">
                Cancel
                <span class="dialog-shortcut"><span class="dialog-dot">·</span> ESC</span>
              </button>
              <button
                class="btn btn-primary"
                type="submit"
                :disabled="rootBusy || rootRemoveBusy !== '' || (rootNewOpen && !rootPath)"
              >
                {{ rootBusy ? (rootNewOpen ? 'Adding…' : 'Working…') : rootNewOpen ? 'Add Root' : 'Done' }}
                <span class="dialog-shortcut">
                  <span class="dialog-dot">·</span>
                  <svg class="dialog-return-icon" viewBox="0 0 16 16" aria-hidden="true">
                    <path d="M9 4 4 8l5 4" />
                    <path d="M4 8h6a3 3 0 0 1 3 3v1" />
                  </svg>
                </span>
              </button>
            </div>
          </div>
        </form>
      </div>
    </div>
  </section>
</template>

<style scoped>
.snap-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
  max-height: 260px;
  overflow-y: auto;
  margin-bottom: 14px;
}

.snap-browser {
  border-top: 1px solid var(--border);
  padding-top: 12px;
}

.snap-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  width: 100%;
  padding: 7px 10px;
  border-radius: 10px;
  border: 1px solid transparent;
  background: rgba(2, 6, 23, 0.35);
  color: inherit;
  font-size: 13px;
  text-align: left;
}

.snap-pick,
.snap-folder {
  cursor: pointer;
}

.snap-pick.active {
  border-color: var(--accent);
  background: rgba(99, 102, 241, 0.16);
}

.snap-folder {
  font-family: var(--mono);
}

.snap-name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.snap-meta {
  display: flex;
  align-items: center;
  gap: 10px;
  color: var(--muted);
  font-size: 12px;
  flex-shrink: 0;
}

.snap-download {
  padding: 3px 10px;
  font-size: 12px;
}

.crumbs {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 4px;
  margin-bottom: 10px;
  font-size: 12px;
}

.crumb {
  border: none;
  background: none;
  color: var(--accent-strong);
  font-family: var(--mono);
  font-size: 12px;
  cursor: pointer;
  padding: 2px 4px;
}

.crumb:disabled {
  color: var(--muted);
  cursor: default;
}

.crumb-sep {
  color: var(--faint);
}
.tree-table-wrap {
  overflow-x: auto;
}

.nodes-group-head {
  text-align: center;
}

.offline-tag {
  display: block;
  font-size: 9px;
  font-weight: 500;
  color: var(--muted);
  text-transform: uppercase;
  letter-spacing: 0.03em;
}

.replicas-empty {
  font-size: 11px;
}

.node-subhead {
  padding: 4px 8px 8px;
  font-size: 11px;
  font-weight: 600;
  color: var(--muted);
  text-align: center;
  white-space: nowrap;
}

.node-subhead.offline {
  opacity: 0.55;
}

.node-status-cell {
  width: 36px;
  padding-left: 6px;
  padding-right: 6px;
  text-align: center;
}

.node-status {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 19px;
  height: 19px;
  border-radius: 50%;
  vertical-align: middle;
}

.node-status svg {
  width: 13px;
  height: 13px;
  fill: none;
  stroke: currentColor;
  stroke-width: 1.6;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.node-status-local {
  color: var(--bad);
  background: var(--bad-soft);
}

.node-status-synced {
  color: var(--good);
  background: var(--good-soft);
}

.node-status-cloud {
  color: #3b82f6;
  background: rgba(59, 130, 246, 0.14);
}

:global([data-theme='dark'] .node-status-cloud) {
  color: #60a5fa;
  background: rgba(96, 165, 250, 0.14);
}

.locked-banner {
  flex-wrap: wrap;
  align-items: center;
}

.browser-flat {
  position: relative;
}

.atrium-drop-overlay {
  position: absolute;
  inset: 0;
  z-index: 30;
  display: grid;
  place-items: start center;
  padding: 14px 24px 24px;
  background: rgba(59, 130, 246, 0.07);
  border: 2px dashed #3b82f6;
  border-radius: var(--radius);
  pointer-events: none;
}

.atrium-drop-card {
  display: grid;
  gap: 4px;
  max-width: 480px;
  padding: 10px 18px;
  border: 1px solid var(--border-strong);
  border-radius: var(--radius);
  background: var(--panel-strong);
  color: var(--text);
  text-align: center;
  box-shadow: var(--shadow);
}

.atrium-drop-card em {
  color: var(--muted);
  font-style: normal;
}

.atrium-drop-card span {
  color: var(--muted);
  font-size: 12.5px;
}

.folder-row.folder-drop-available {
  background: rgba(59, 130, 246, 0.14) !important;
  box-shadow: inset 0 0 0 1px rgba(59, 130, 246, 0.45);
}

.folder-row.folder-drop-available .file-name {
  color: #3b82f6;
}

.folder-row.folder-drop-target {
  background: rgba(37, 99, 235, 0.32) !important;
  outline: 2px solid #2563eb;
  outline-offset: -2px;
  box-shadow: inset 0 0 0 1px rgba(37, 99, 235, 0.7);
}

.folder-row.folder-drop-target .file-name {
  color: #60a5fa;
}

[data-theme='dark'] .folder-row.folder-drop-available {
  background: rgba(96, 165, 250, 0.16) !important;
  box-shadow: inset 0 0 0 1px rgba(96, 165, 250, 0.5);
}

[data-theme='dark'] .folder-row.folder-drop-target {
  background: rgba(37, 99, 235, 0.42) !important;
  outline-color: #60a5fa;
}

.upload-input {
  position: fixed;
  top: 0;
  left: -9999px;
  width: 1px;
  height: 1px;
  opacity: 0;
  overflow: hidden;
  pointer-events: none;
}

.atrium-roots-list {
  display: grid;
  gap: 8px;
  margin-top: 10px;
}

.atrium-root-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 8px 10px;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--bg-soft);
}

.atrium-root-info {
  display: grid;
  gap: 2px;
  min-width: 0;
}

.atrium-root-info code {
  color: var(--muted);
  font-size: 11.5px;
  overflow-wrap: anywhere;
}

.atrium-root-info .hint {
  margin: 0;
  color: var(--warn);
  font-size: 11px;
}

.upload-feedback {
  margin-bottom: 14px;
}

.upload-feedback .banner {
  margin-bottom: 0;
}

.upload-progress {
  padding: 10px 12px;
  border: 1px solid var(--border);
  border-radius: var(--radius-sm);
  background: var(--bg-soft);
}

.upload-progress .progress {
  margin-bottom: 0;
}

.upload-setup-row {
  align-items: center;
  margin-top: 14px;
}

.upload-setup-row .hint {
  font-size: 12px;
  color: var(--faint);
  line-height: 1.4;
}

.locked-unlock {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.locked-copy {
  flex-basis: 100%;
}

.locked-guide {
  flex-basis: 100%;
  font-size: 12px;
  line-height: 1.45;
  opacity: 0.92;
}

.locked-unlock input {
  min-width: 200px;
}

.locked-error {
  flex-basis: 100%;
  color: #fecaca;
}
.replicas-cell {
  width: 88px;
}

.file-table .replicas-head,
.file-table .replicas-cell {
  text-align: center;
}

.copy-badge {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 17px;
  height: 17px;
  border-radius: 50%;
  border: 1px solid currentColor;
  font-size: 10px;
  font-weight: 700;
  line-height: 1;
  vertical-align: middle;
}

.copy-badge.copy-1 {
  color: var(--bad);
  background: var(--bad-soft);
}

.copy-badge.copy-2 {
  color: var(--warn);
  background: var(--warn-soft);
}

.copy-badge.copy-3 {
  color: var(--good);
  background: var(--good-soft);
}

.explorer-controls {
  display: grid;
  gap: 8px;
  margin-bottom: 10px;
}

.explorer-search-row {
  display: flex;
  align-items: center;
  gap: 8px;
}

.explorer-search {
  flex: 1;
  min-width: 0;
  width: 100%;
  padding: 10px 12px;
  border-radius: var(--radius-sm);
  border: 1px solid var(--border);
  background: var(--input-bg, rgba(2, 6, 23, 0.45));
  color: var(--text);
  outline: none;
  transition: border-color 0.15s, box-shadow 0.15s;
}

.explorer-search:focus {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-soft, rgba(99, 102, 241, 0.2));
}

.explorer-search:disabled {
  opacity: 0.55;
  cursor: not-allowed;
}

.explorer-filter-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}

.explorer-filter {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
  color: var(--muted);
}

.explorer-filter select {
  width: auto;
  padding: 5px 8px;
  font-size: 12px;
}

.explorer-filter select:disabled {
  opacity: 0.55;
  cursor: not-allowed;
}

.explorer-sort-dir {
  white-space: nowrap;
}

.explorer-hint {
  font-size: 12px;
}

.file-path {
  font-family: var(--mono);
  font-size: 12px;
  max-width: 420px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.file-open {
  font-family: inherit;
  text-align: left;
  color: inherit;
}

.file-open:hover {
  color: var(--accent);
}
</style>
