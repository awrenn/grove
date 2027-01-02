// Called only by test/local-gateway.sh under the Rust fixture's clean environment.
import { readFileSync } from 'node:fs'
import assert from 'node:assert/strict'
import { gateway } from './gateway.js'
import { Writable } from 'node:stream'

const [host, port] = process.env.GROVE_GATEWAY.split(':')
assert.equal(host, '127.0.0.1')
const peer = gateway({ host, port: Number(port), ca: readFileSync(process.env.GROVE_GATEWAY_CA) })
const { session, user } = await peer.exchange({
  identity: 'login-api',
  secret: process.env.GROVE_API_KEY,
})
assert.equal(user, 'human:alice')
const history = await peer.exchange({
  identity: 'agent',
  action: 'history',
  cursor: '',
  bearer: session,
})
assert(Array.isArray(history.runs))
let data = ''
const abort = new AbortController()
const out = new Writable({
  write(chunk, enc, done) {
    data += chunk
    if (data.includes('\n\n')) abort.abort()
    done()
  },
})
out.writeHead = (status) => assert.equal(status, 200)
out.flushHeaders = () => {}
try {
  await peer.fleet(session, out, abort.signal)
} catch (e) {
  if (!abort.signal.aborted) throw e
}
assert(data.includes('event: fleet.snapshot'))
const change = JSON.parse(data.split('data: ')[1].split('\n')[0])
assert(Array.isArray(change.updated))
const agent = change.updated.find((row) => row.kind === 'agent' && row.name === 'shepherd')
assert(agent?.uid)
const mail = await peer.exchange({
  name: agent.name,
  uid: agent.uid,
  after: 0,
  cutoff: 0,
  bearer: session,
})
assert.equal(mail.human, user)
assert(Array.isArray(mail.messages))
