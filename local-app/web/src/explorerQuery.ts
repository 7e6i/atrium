// Search, filter and sort helpers for the Atrium explorer. Pure functions so
// the component only has to wire state and rendering.

export type ExplorerEntry = {
  path: string
  kind: string
  size?: number
  mtime?: string | null
  mtime_ms?: number | null
  copies?: number
  downloadable?: boolean
  nodes?: Record<string, string>
}

export type TypeFilter =
  | 'all'
  | 'folders'
  | 'files'
  | 'images'
  | 'documents'
  | 'audio'
  | 'video'
  | 'code'
  | 'archives'
  | 'other'

export type SizeFilter = 'any' | 'empty' | 'small' | 'medium' | 'large' | 'huge'
export type SortField = 'name' | 'type' | 'size' | 'date' | 'kind'
export type SortDir = 'asc' | 'desc'

const MB = 1024 * 1024

export const TYPE_FILTERS: { value: TypeFilter; label: string }[] = [
  { value: 'all', label: 'All types' },
  { value: 'folders', label: 'Folders' },
  { value: 'files', label: 'All files' },
  { value: 'images', label: 'Images' },
  { value: 'documents', label: 'Documents' },
  { value: 'audio', label: 'Audio' },
  { value: 'video', label: 'Video' },
  { value: 'code', label: 'Code' },
  { value: 'archives', label: 'Archives' },
  { value: 'other', label: 'Other' },
]

export const SIZE_FILTERS: { value: SizeFilter; label: string }[] = [
  { value: 'any', label: 'Any size' },
  { value: 'empty', label: 'Empty (0 B)' },
  { value: 'small', label: 'Small (< 1 MB)' },
  { value: 'medium', label: 'Medium (1–10 MB)' },
  { value: 'large', label: 'Large (10–100 MB)' },
  { value: 'huge', label: 'Huge (100 MB+)' },
]

export const SORT_FIELDS: { value: SortField; label: string }[] = [
  { value: 'kind', label: 'Kind (folders first)' },
  { value: 'name', label: 'Name' },
  { value: 'type', label: 'Type' },
  { value: 'size', label: 'Size' },
  { value: 'date', label: 'Date modified' },
]

const CATEGORY_EXTENSIONS: Record<string, string[]> = {
  images: ['jpg', 'jpeg', 'png', 'gif', 'webp', 'svg', 'bmp', 'tif', 'tiff', 'heic', 'heif', 'avif', 'ico', 'raw'],
  documents: ['txt', 'md', 'markdown', 'pdf', 'doc', 'docx', 'xls', 'xlsx', 'ppt', 'pptx', 'odt', 'ods', 'odp', 'rtf', 'csv', 'tsv', 'epub'],
  audio: ['mp3', 'wav', 'flac', 'ogg', 'oga', 'm4a', 'aac', 'wma', 'opus', 'mid', 'midi'],
  video: ['mp4', 'mkv', 'mov', 'avi', 'webm', 'm4v', 'mpg', 'mpeg', 'wmv', 'flv', '3gp'],
  code: ['js', 'jsx', 'ts', 'tsx', 'vue', 'py', 'rs', 'go', 'java', 'c', 'cc', 'cpp', 'h', 'hpp', 'cs', 'rb', 'php', 'sh', 'bash', 'zsh', 'fish', 'ps1', 'sql', 'html', 'htm', 'css', 'scss', 'sass', 'less', 'json', 'yaml', 'yml', 'toml', 'xml', 'ini', 'cfg', 'conf', 'lock', 'dockerfile'],
  archives: ['zip', 'tar', 'gz', 'tgz', 'bz2', 'xz', '7z', 'rar', 'zst', 'lz4', 'jar', 'iso', 'dmg'],
}

const EXTENSION_TO_CATEGORY = new Map<string, string>()
for (const [category, extensions] of Object.entries(CATEGORY_EXTENSIONS)) {
  for (const ext of extensions) EXTENSION_TO_CATEGORY.set(ext, category)
}

export function baseName(path: string): string {
  const clean = path.replace(/[\\/]+$/, '')
  const parts = clean.split(/[\\/]/)
  return parts[parts.length - 1] || clean
}

export function fileExtension(entry: ExplorerEntry): string {
  if (entry.kind === 'dir') return ''
  const name = baseName(entry.path).toLowerCase()
  const dot = name.lastIndexOf('.')
  if (dot <= 0 || dot === name.length - 1) return ''
  return name.slice(dot + 1)
}

export function categoryOf(entry: ExplorerEntry): string {
  if (entry.kind === 'dir') return 'folders'
  const ext = fileExtension(entry)
  const category = ext ? EXTENSION_TO_CATEGORY.get(ext) : undefined
  return category || 'other'
}

export function entryTypeLabel(entry: ExplorerEntry): string {
  if (entry.kind === 'dir') return 'Folder'
  const ext = fileExtension(entry)
  if (ext) return ext.toUpperCase()
  return entry.kind || 'file'
}

/** Parse a human size like `10mb`, `500k`, `1.5GB`, `2048`. Returns bytes. */
export function parseSize(raw: string): number | null {
  const value = raw.trim().toLowerCase()
  if (!value) return null
  const match = /^(\d+(?:\.\d+)?)\s*(b|k|kb|kib|m|mb|mib|g|gb|gib|t|tb|tib)?$/.exec(value)
  if (!match) return null
  const number = Number(match[1])
  if (!Number.isFinite(number)) return null
  const unit = match[2] || 'b'
  const factor = unit.startsWith('t')
    ? 1024 ** 4
    : unit.startsWith('g')
      ? 1024 ** 3
      : unit.startsWith('m')
        ? 1024 ** 2
        : unit.startsWith('k')
          ? 1024
          : 1
  return Math.round(number * factor)
}

export type SizeBounds = {
  min?: number
  minExclusive?: boolean
  max?: number
  maxExclusive?: boolean
  hasBound: boolean
}

type ParsedSearch = {
  textTerms: string[]
  bounds: SizeBounds
}

function parseSizeToken(token: string): SizeBounds | null {
  let raw = token.trim().toLowerCase()
  if (raw.startsWith('size:')) raw = raw.slice(5)
  if (!raw) return null
  // Range: size:10mb..50mb or size:10mb-50mb
  const range = /^(.+?)(?:\.\.|-)(.+)$/.exec(raw)
  if (range && !/^[<>]=?/.test(raw)) {
    const low = parseSize(range[1])
    const high = parseSize(range[2])
    if (low != null && high != null) {
      return { min: low, max: high, minExclusive: false, maxExclusive: false, hasBound: true }
    }
  }
  const op = /^(>=|<=|>|<|=)?\s*(.+)$/.exec(raw)
  if (!op) return null
  const bytes = parseSize(op[2])
  if (bytes == null) return null
  if (!op[1] || op[1] === '=') {
    return { min: bytes, max: bytes, minExclusive: false, maxExclusive: false, hasBound: true }
  }
  if (op[1] === '>') return { min: bytes, minExclusive: true, hasBound: true }
  if (op[1] === '>=') return { min: bytes, minExclusive: false, hasBound: true }
  if (op[1] === '<') return { max: bytes, maxExclusive: true, hasBound: true }
  return { max: bytes, maxExclusive: false, hasBound: true }
}

function parseSearch(query: string): ParsedSearch {
  const textTerms: string[] = []
  let bounds: SizeBounds = { hasBound: false }
  const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean)
  for (const token of tokens) {
    const looksLikeSize = token.startsWith('size:') || /^(>=|<=|>|<)/.test(token)
    if (looksLikeSize) {
      const parsed = parseSizeToken(token)
      if (parsed) {
        const next: SizeBounds = { ...bounds }
        if (parsed.min != null) {
          if (next.min == null || parsed.min > next.min) {
            next.min = parsed.min
            next.minExclusive = !!parsed.minExclusive
          } else if (parsed.min === next.min) {
            next.minExclusive = !!next.minExclusive || !!parsed.minExclusive
          }
        }
        if (parsed.max != null) {
          if (next.max == null || parsed.max < next.max) {
            next.max = parsed.max
            next.maxExclusive = !!parsed.maxExclusive
          } else if (parsed.max === next.max) {
            next.maxExclusive = !!next.maxExclusive || !!parsed.maxExclusive
          }
        }
        next.hasBound = true
        bounds = next
        continue
      }
    }
    textTerms.push(token)
  }
  return { textTerms, bounds }
}

function withinBounds(size: number, bounds: SizeBounds): boolean {
  if (!bounds.hasBound) return true
  if (bounds.min != null) {
    if (bounds.minExclusive ? !(size > bounds.min) : !(size >= bounds.min)) return false
  }
  if (bounds.max != null) {
    if (bounds.maxExclusive ? !(size < bounds.max) : !(size <= bounds.max)) return false
  }
  return true
}

function matchesSizeFilter(size: number, filter: SizeFilter): boolean {
  if (filter === 'any') return true
  if (filter === 'empty') return size === 0
  if (filter === 'small') return size > 0 && size < MB
  if (filter === 'medium') return size >= MB && size < 10 * MB
  if (filter === 'large') return size >= 10 * MB && size < 100 * MB
  return size >= 100 * MB
}

function searchableText(entry: ExplorerEntry): string {
  const name = baseName(entry.path).toLowerCase()
  const ext = fileExtension(entry)
  const category = categoryOf(entry)
  const kind = entry.kind === 'dir' ? 'folder dir directory' : 'file'
  const categoryWords =
    category === 'images'
      ? 'images image photo picture'
      : category === 'documents'
        ? 'documents document doc'
        : category === 'audio'
          ? 'audio music sound'
          : category === 'video'
            ? 'video movie'
            : category === 'code'
              ? 'code source'
              : category === 'archives'
                ? 'archives archive compressed'
                : 'other'
  return `${entry.path.toLowerCase()} ${name} ${ext} ${category} ${categoryWords} ${kind}`
}

export function createEntryMatcher(
  query: string,
  typeFilter: TypeFilter,
  sizeFilter: SizeFilter,
): (entry: ExplorerEntry) => boolean {
  const parsed = parseSearch(query)
  const sizeActive = sizeFilter !== 'any' || parsed.bounds.hasBound
  const terms = parsed.textTerms
  return (entry: ExplorerEntry) => {
    if (typeFilter === 'folders' && entry.kind !== 'dir') return false
    if (typeFilter !== 'all' && typeFilter !== 'folders' && entry.kind === 'dir') return false
    if (typeFilter !== 'all' && typeFilter !== 'folders' && typeFilter !== 'files') {
      if (categoryOf(entry) !== typeFilter) return false
    }
    if (sizeActive) {
      if (entry.kind === 'dir') return false
      const size = entry.size || 0
      if (!matchesSizeFilter(size, sizeFilter)) return false
      if (!withinBounds(size, parsed.bounds)) return false
    }
    if (terms.length) {
      const haystack = searchableText(entry)
      for (const term of terms) {
        if (!haystack.includes(term)) return false
      }
    }
    return true
  }
}

export function matchesQuery(
  entry: ExplorerEntry,
  query: string,
  typeFilter: TypeFilter,
  sizeFilter: SizeFilter,
): boolean {
  return createEntryMatcher(query, typeFilter, sizeFilter)(entry)
}

function entryDate(entry: ExplorerEntry): number {
  if (entry.mtime_ms != null && entry.mtime_ms > 0) return entry.mtime_ms
  if (entry.mtime) {
    const parsed = Date.parse(entry.mtime)
    if (!Number.isNaN(parsed)) return parsed
  }
  return 0
}

function compareName(a: ExplorerEntry, b: ExplorerEntry): number {
  const an = baseName(a.path)
  const bn = baseName(b.path)
  const byName = an.localeCompare(bn, undefined, { numeric: true, sensitivity: 'base' })
  if (byName !== 0) return byName
  return a.path.localeCompare(b.path, undefined, { numeric: true, sensitivity: 'base' })
}

export function sortEntries(
  entries: ExplorerEntry[],
  field: SortField,
  direction: SortDir,
): ExplorerEntry[] {
  const sorted = [...entries]
  sorted.sort((a, b) => {
    let result = 0
    if (field === 'name') {
      result = compareName(a, b)
    } else if (field === 'type') {
      const at = `${categoryOf(a)}:${fileExtension(a)}`
      const bt = `${categoryOf(b)}:${fileExtension(b)}`
      result = at.localeCompare(bt, undefined, { numeric: true, sensitivity: 'base' }) || compareName(a, b)
    } else if (field === 'size') {
      result = (a.size || 0) - (b.size || 0) || compareName(a, b)
    } else if (field === 'date') {
      result = entryDate(a) - entryDate(b) || compareName(a, b)
    } else {
      const ad = a.kind === 'dir' ? 0 : 1
      const bd = b.kind === 'dir' ? 0 : 1
      result = ad - bd || compareName(a, b)
    }
    return direction === 'desc' ? -result : result
  })
  return sorted
}
