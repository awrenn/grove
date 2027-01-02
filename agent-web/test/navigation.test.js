import { Fleet } from '../public/model.js'
import test from 'node:test'
import assert from 'node:assert/strict'
import { navigationStore } from '../public/preferences.js'
import {
  loadNavigation,
  selection,
  resume,
  restoreField,
  visibleRows,
} from '../public/navigation.js'

import { readFile } from 'node:fs/promises'

await loadNavigation(await readFile(new URL('../public/navigation.wasm', import.meta.url)))

test('scope preferences to the account and discard sensitive or malformed data', () => {
  const map = new Map()
  const storage = () => ({ getItem: (k) => map.get(k), setItem: (k, v) => map.set(k, v) })
  const alice = navigationStore('alice', storage)
  alice.save({
    view: 'tree',
    uid: 'a',
    folded: ['b', null],
    top: -3,
    show: 'yes',
    draft: 'private',
    secret: 'private',
    query: 'private',
  })
  assert.equal(navigationStore('bob', storage).load(), undefined)
  assert.equal(navigationStore(undefined, storage), undefined)
  assert.equal(alice.load().uid, 'a')
  assert.equal(alice.load().show, false)
  assert.equal(alice.load().top, 0)
  assert.deepEqual(alice.load().folded, ['b'])
  assert(![...map.values()][0].includes('private'))
  for (const raw of ['{', 'null', '{"view":"invalid"}']) {
    map.set([...map.keys()][0], raw)
    assert.equal(alice.load(), undefined)
  }
  const blocked = navigationStore('alice', () => {
    throw new Error('Disabled')
  })
  assert.equal(blocked.load(), undefined)
  blocked.save({ view: 'tree' })
})

test('selection follows the exact run, then a run for the same agent', () => {
  const rows = ['b', 'a', 'a'].map((uid, i) => ({ agent: { uid }, run: { uid: String(i) } }))
  assert.equal(selection(rows, 'runs', 'a', '2'), rows[2])
  assert.equal(selection(rows, 'runs', 'a', '0'), rows[1])
  assert.equal(selection(rows, 'runs', 'a', 'gone'), rows[1])
  assert.equal(selection(rows, 'runs', 'c', 'gone'), rows[0])
  assert.equal(selection([], 'runs', 'c', 'gone'), undefined)
})

test('follow sleep changes but never reopen a different or suspended agent mailbox', () => {
  const saved = { uid: 'old', cave: true, mailbox: true, inspect: true }
  const agent = { uid: 'old', name: 'fern' }
  const agents = new Map([[agent.uid, agent]])
  assert.equal(
    restoreField(saved, agents, () => false),
    false
  )
  assert.equal(resume(saved, { agent }).mailbox, true)
  agent.state = 'Suspended'
  assert.equal(
    restoreField(saved, agents, () => false),
    true
  )
  assert.equal(resume(saved, { agent }).mailbox, false)
  assert.deepEqual(resume(saved, { agent: { uid: 'new', name: 'fern' } }), {})
})

test('sleep transitions, live work and visibility are independent of rendering', () => {
  const f = new Fleet()
  const a = { kind: 'agent', name: 'ash', uid: 'a', created: 1, last_run: 10, state: 'Enabled' }
  const b = { ...a, uid: 'b', name: 'birch', state: 'Suspended' }
  f.apply({ updated: [a, b] }, true)
  const field = { view: 'field', cave: false, show: false, query: '' }
  const now = 1810000
  const before = visibleRows(f, field, now - 1)
  assert.equal(before.deadline, now)
  assert.equal(before.rows.length, 1)
  assert.equal(visibleRows(f, field, now).rows.length, 0)
  assert.equal(visibleRows(f, { ...field, cave: true, show: true }, now).rows.length, 2)
  assert.equal(f.phase(a, now), 'Sleeping')
  f.apply({ updated: [{ kind: 'run', uid: 'r', phase: 'Running', agent: 'a' }] })
  assert.equal(f.phase(a, now), 'Running')
  assert.equal(visibleRows(f, field, now).rows[0].agent.uid, 'a')
  f.apply({ removed: ['r'] })
  assert.equal(f.phase(a, now), 'Sleeping')
})
