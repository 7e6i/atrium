import assert from 'node:assert/strict'
import test from 'node:test'
import {
  describeMapSource,
  formatAccuracy,
  isApproximateSource,
  validateMapPosition,
} from './mapPosition.ts'
import { normalizeMapPostalCode } from './postal.ts'

test('normalizeMapPostalCode accepts ZIP and ZIP+4 and rejects invalid values', () => {
  assert.equal(normalizeMapPostalCode('10001'), '10001')
  assert.equal(normalizeMapPostalCode('10001-1234'), '10001-1234')
  assert.equal(normalizeMapPostalCode('10001 1234'), '10001-1234')
  assert.equal(normalizeMapPostalCode('10001-1234, US'), '10001-1234')
  assert.equal(normalizeMapPostalCode('k1a0b1'), 'K1A 0B1')
  for (const bad of ['', 'laptop', '10001-123', '40.7, -73.9']) {
    assert.equal(normalizeMapPostalCode(bad), null, String(bad))
  }
})

test('validateMapPosition allows empty and validates ZIP codes', () => {
  assert.equal(validateMapPosition(''), '')
  assert.equal(validateMapPosition('  '), '')
  assert.equal(validateMapPosition('10001'), '')
  assert.equal(validateMapPosition('10001-1234'), '')
  assert.match(validateMapPosition('laptop'), /valid ZIP/)
  assert.match(validateMapPosition('40.7, -73.9'), /valid ZIP/)
})

test('formatting helpers describe accuracy', () => {
  assert.equal(formatAccuracy(12.4), '±12 m')
  assert.equal(formatAccuracy(1250), '±1.3 km')
  assert.equal(formatAccuracy(null), '')
})

test('map source labels mark geocoded sources approximate', () => {
  assert.match(describeMapSource('postal'), /approximate/)
  assert.match(describeMapSource('geocode'), /approximate/)
  assert.equal(isApproximateSource('postal'), true)
  assert.equal(isApproximateSource('geocode'), true)
  assert.equal(isApproximateSource('mixed'), false)
})
