import assert from 'node:assert/strict'
import test from 'node:test'
import {
  isNewerRelease,
  isReleaseVersion,
  parseReleaseVersion,
  reloadAttemptKey,
  reloadTargetVersion,
} from './versionRefresh.ts'

test('release versions are numeric and compare component-wise', () => {
  assert.equal(isReleaseVersion('2026.12.24.108'), true)
  assert.equal(isReleaseVersion('v1.2.3'), true)
  assert.equal(isReleaseVersion('dev-abc123'), false)
  assert.deepEqual(parseReleaseVersion('v1.2'), [1, 2])
  assert.equal(isNewerRelease('2026.12.24.108', '2026.12.24.99'), true)
  assert.equal(isNewerRelease('2026.12.24.99', '2026.12.24.108'), false)
  assert.equal(isNewerRelease('2026.12.24.1', '2026.12.23.999'), true)
})

test('reload target is the newest pool or server version newer than this UI', () => {
  assert.equal(
    reloadTargetVersion('2026.12.24.100', { version: '2026.12.24.100', pool_version: '2026.12.24.105' }),
    '2026.12.24.105',
  )
  assert.equal(
    reloadTargetVersion('2026.12.24.100', { version: '2026.12.24.108', pool_version: '2026.12.24.105' }),
    '2026.12.24.108',
  )
  assert.equal(
    reloadTargetVersion('2026.12.24.108', { version: '2026.12.24.108', pool_version: '2026.12.24.105' }),
    null,
  )
  assert.equal(reloadTargetVersion('dev-abc', { version: '2026.12.24.108' }), null)
})

test('reload attempt key changes when the serving node catches up', () => {
  const stale = reloadAttemptKey('2026.12.24.100', { version: '2026.12.24.100' }, '2026.12.24.105')
  const updated = reloadAttemptKey('2026.12.24.100', { version: '2026.12.24.105' }, '2026.12.24.105')
  assert.notEqual(stale, updated)
  assert.match(stale, /100->2026\.12\.24\.105@server:2026\.12\.24\.100/)
})
