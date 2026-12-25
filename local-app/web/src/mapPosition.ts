// Shared helpers for the node edit form's map-position controls and the Map
// page. Kept dependency-free so `node --test` can import it directly (Node
// strips the TypeScript types).

import { normalizeMapPostalCode } from './postal.ts'

export type MapPositionSource = 'postal' | 'geocode' | 'mixed'

/**
 * Validate the map-position ZIP / ZIP+4 field. Empty means "no explicit map
 * position"; otherwise the value must be a valid ZIP or postal code.
 */
export function validateMapPosition(postalInput: unknown): string {
  const raw = String(postalInput ?? '').trim()
  if (!raw) return ''
  if (!normalizeMapPostalCode(raw)) {
    return 'Enter a valid ZIP code such as 10001 or 10001-1234, or clear the field.'
  }
  return ''
}

export function formatAccuracy(accuracyM: number | null | undefined): string {
  if (accuracyM == null || !Number.isFinite(Number(accuracyM))) return ''
  const value = Number(accuracyM)
  if (value >= 1000) return `±${(value / 1000).toFixed(1)} km`
  return `±${Math.round(value)} m`
}

export function describeMapSource(source: string | null | undefined): string {
  switch (source) {
    case 'postal':
      return 'Map position ZIP (approximate)'
    case 'geocode':
      return 'ZIP geocode (approximate)'
    case 'mixed':
      return 'Mixed sources'
    default:
      return 'Unknown source'
  }
}

export function isApproximateSource(source: string | null | undefined): boolean {
  return source === 'geocode' || source === 'postal'
}
