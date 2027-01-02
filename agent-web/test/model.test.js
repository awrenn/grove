import test from 'node:test'
import assert from 'node:assert/strict'
import { Fleet, mergePaper, confirmed } from '../public/model.js'

test('deltas preserve neighbors, pin identities and discard stale history', () => {
  const f = new Fleet()
  const a = { kind: 'agent', uid: '1', name: 'root' },
    b = { kind: 'agent', uid: '2', name: 'leaf', owner: '1' }
  f.apply({ updated: [a, b] }, true)
  f.archive = [{ uid: 'a', agent: '2' }]
  f.apply({ removed: ['2'], updated: [{ ...b, uid: '3' }] })
  assert.equal(f.agents.get('1'), a)
  assert.equal(f.agents.has('2'), false)
  assert.equal(f.archive.length, 0)
  assert.deepEqual(
    f.tree(new Set(['1'])).map((x) => x.agent.name),
    ['root']
  )
  f.apply({ updated: [b] }, true)
  assert.equal(f.tree()[0].depth, 0)
})
test('manual edits win and a receipt alone is not creation', () => {
  const draft = { name: 'fern', access: 'user', instructions: 'old', capabilities: '' }
  const suggestion = {
    name: 'moss',
    instructions: 'new',
    access: 'none',
    capabilities: ['message.send'],
  }
  assert.deepEqual(mergePaper({ ...draft, name: 'ash' }, draft, suggestion), {
    ...suggestion,
    name: 'ash',
    capabilities: 'message.send',
  })
  const agents = new Map([['u', { name: 'ash', owner: 'a' }]])
  assert(!confirmed('Created ash · u · b', 'ash', agents))
  assert(!confirmed('Created oak · u · a', 'ash', agents))
  assert(confirmed('Created ash · u · a', 'ash', agents))
})

test('a run changing owner updates only the affected indices', () => {
  const f = new Fleet()
  const job = { kind: 'run', uid: 'r', agent: 'a' }
  f.apply({ updated: [job, { kind: 'schedule', uid: 's', agent: 'b' }] }, true)
  assert.deepEqual(f.owned('a', 'run'), [job])
  assert.deepEqual(f.apply({ updated: [{ ...job, agent: 'b' }] }), new Set(['a', 'b']))
  assert.equal(f.owned('a', 'run').length, 0)
  assert.equal(f.owned('b', 'run').length, 1)
  assert.deepEqual(f.apply({ removed: ['r'] }), new Set(['b']))
  assert.equal(f.owned('b', 'schedule').length, 1)
  assert.equal(f.owned('b', 'run').length, 0)
})
