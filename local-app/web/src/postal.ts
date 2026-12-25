// ZIP / postal-code normalization mirrored from the backend
// (crates/atrium-control/src/geocode.rs) so edit hints and suggestions match
// the Map page grouping.

function usZipBase(raw: string): string | null {
  const trimmed = raw.trim()
  if (/^\d{5}-\d{4}$/.test(trimmed)) return trimmed.slice(0, 5)
  const parts = trimmed.split(/\s+/).filter(Boolean)
  if (parts.length === 2 && /^\d{5}$/.test(parts[0]) && /^\d{4}$/.test(parts[1])) {
    return parts[0]
  }
  return null
}

function formatAlphanumericPostal(code: string): string {
  if (/^[A-Z]\d[A-Z]\d[A-Z]\d$/.test(code)) {
    return `${code.slice(0, 3)} ${code.slice(3)}`
  }
  if (/^\d{4}[A-Z]{2}$/.test(code)) {
    return `${code.slice(0, 4)} ${code.slice(4)}`
  }
  if (code.length >= 5 && /\d/.test(code[code.length - 3])) {
    return `${code.slice(0, -3)} ${code.slice(-3)}`
  }
  return code
}

export function normalizeMapPostalCode(raw: string): string | null {
  const trimmed = String(raw || '').trim()
  if (!trimmed || !/^[\x20-\x7e]*$/.test(trimmed)) return null
  const parts = trimmed
    .split(',')
    .map((part) => part.trim())
    .filter(Boolean)
  if (!parts.length || parts.length > 2) return null
  const codePart = parts[0]
  let country: string | null = null
  if (parts.length === 2) {
    const candidate = parts[1].toUpperCase()
    if (!/^[A-Z]{2}$/.test(candidate)) return null
    country = candidate
  }
  if (country && country !== 'US') return normalizePostalCode(raw)
  const exact = codePart.trim()
  const noSpace = exact.replace(/\s+/g, '')
  let match = exact.match(/^(\d{5})-(\d{4})$/) || noSpace.match(/^(\d{5})-(\d{4})$/)
  if (!match) {
    const spaced = exact.split(/\s+/).filter(Boolean)
    if (spaced.length === 2 && /^\d{5}$/.test(spaced[0]) && /^\d{4}$/.test(spaced[1])) {
      match = [spaced.join('-'), spaced[0], spaced[1]] as any
    }
  }
  if (match) return `${match[1]}-${match[2]}`
  if (/^\d{5}$/.test(noSpace)) return noSpace
  return normalizePostalCode(raw)
}

export function normalizePostalCode(raw: string): string | null {
  const trimmed = String(raw || '').trim()
  if (!trimmed || !/^[\x20-\x7e]*$/.test(trimmed)) return null
  const parts = trimmed
    .split(',')
    .map((part) => part.trim())
    .filter(Boolean)
  if (!parts.length || parts.length > 2) return null
  const codePart = parts[0]
  let country: string | null = null
  if (parts.length === 2) {
    const candidate = parts[1].toUpperCase()
    if (!/^[A-Z]{2}$/.test(candidate)) return null
    country = candidate
  }

  const noSpace = codePart.replace(/\s+/g, '')
  const base = usZipBase(codePart) || usZipBase(noSpace)
  if (base) {
    if (!country || country === 'US') return base
    return null
  }

  const compact = codePart.replace(/[\s-]+/g, '')
  if (!compact || !/^[A-Za-z0-9]+$/.test(compact)) return null
  const upper = compact.toUpperCase()
  if (/^\d+$/.test(upper)) {
    if (upper.length < 3 || upper.length > 6) return null
    if (country) {
      if (country === 'US') return upper.length === 5 ? upper : null
      return `${upper}, ${country}`
    }
    return upper
  }

  if (country === 'US') return null
  if (upper.length < 5 || upper.length > 8) return null
  const digits = (upper.match(/\d/g) || []).length
  const letters = (upper.match(/[A-Z]/g) || []).length
  if (digits < 2 || letters < 1) return null
  let letterRun = 0
  for (const ch of upper) {
    if (/[A-Z]/.test(ch)) {
      letterRun += 1
      if (letterRun >= 3) return null
    } else {
      letterRun = 0
    }
  }
  const formatted = formatAlphanumericPostal(upper)
  return country ? `${formatted}, ${country}` : formatted
}

export function canonicalLocation(raw: string): string {
  const trimmed = String(raw || '').trim()
  if (!trimmed) return 'default'
  return normalizePostalCode(trimmed) || trimmed
}
