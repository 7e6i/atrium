const UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB']

export function formatBytes(bytes, digits = 1) {
  const value = Number(bytes)
  if (!Number.isFinite(value) || value < 0) return '—'
  if (value < 1024) return `${Math.round(value)} B`
  let unit = 0
  let n = value
  while (n >= 1024 && unit < UNITS.length - 1) {
    n /= 1024
    unit += 1
  }
  return `${n.toFixed(n >= 100 ? 0 : digits)} ${UNITS[unit]}`
}

export function formatEta(bytes) {
  return formatBytes(bytes, 2)
}
