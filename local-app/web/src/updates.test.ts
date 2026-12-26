import assert from 'node:assert/strict'
import test from 'node:test'
import { availableUpdate, cleanVersion, hasNewerBuild, type ClientUpdateInfo } from './updates.ts'

function info(overrides: Partial<ClientUpdateInfo> = {}): ClientUpdateInfo {
  return {
    current: '2026.12.24.100',
    preferred_channel: 'stable',
    stable: {
      channel: 'stable',
      current: '2026.12.24.100',
      latest: '2026.12.24.101',
      update_available: true,
      checked: true,
    },
    dev: {
      channel: 'dev',
      current: '2026.12.24.100',
      latest: '2026.12.24.105',
      update_available: true,
      checked: true,
    },
    ...overrides,
  }
}

test('cleanVersion strips v prefix and whitespace', () => {
  assert.equal(cleanVersion(' v2026.12.24.100 '), '2026.12.24.100')
  assert.equal(cleanVersion(null), '')
})

test('hasNewerBuild compares release versions and replaces dev builds', () => {
  assert.equal(hasNewerBuild('2026.12.24.100', '2026.12.24.101'), true)
  assert.equal(hasNewerBuild('2026.12.24.100', '2026.12.24.100'), false)
  assert.equal(hasNewerBuild('2026.12.24.100', '2026.12.23.999'), false)
  assert.equal(hasNewerBuild('dev-abc123', '2026.12.24.101'), true)
})

test('availableUpdate respects pre-release preference and picks newest enabled build', () => {
  assert.deepEqual(availableUpdate(info(), false), {
    channel: 'stable',
    version: '2026.12.24.101',
  })
  assert.deepEqual(availableUpdate(info(), true), {
    channel: 'dev',
    version: '2026.12.24.105',
  })
  const upToDate = info({
    stable: {
      channel: 'stable',
      current: '2026.12.24.100',
      latest: '2026.12.24.100',
      update_available: false,
      checked: true,
    },
  })
  assert.equal(availableUpdate(upToDate, false), null)
})
