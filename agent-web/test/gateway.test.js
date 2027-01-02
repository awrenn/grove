import assert from 'node:assert/strict'
import { test } from 'node:test'
import { once } from 'node:events'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import tls from 'node:tls'
import { gateway } from '../gateway.js'
import { app, command } from '../server.js'

test('only mailbox and reviewed agent actions cross the boundary', () => {
  const target = { name: 'fern', uid: 'abc' }
  assert.throws(() => command('/api/retire', target))
  assert.throws(() => command('/api/raw', { ...target, identity: 'list' }))
  assert.throws(() => command('/api/mail', { ...target, conversation: 'main' }))
  assert.equal(command('/api/mail', { ...target, track: 7 }).track, 7)
  assert.throws(() => command('/api/mail', { ...target, track: -1 }))
  assert.throws(() => command('/api/mail', { ...target, track: 7, body: 'hi' }))
  assert.throws(() => command('/api/mail', { ...target, body: '🌿'.repeat(9000) }))
  assert.deepEqual(command('/api/resume', { ...target, bearer: 'other', action: 'retire' }), {
    ...target,
    identity: 'agent',
    action: 'resume',
  })
})

test('real TLS framing, browser sessions, authorization and streamed deltas', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'grove-web-test-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  execFileSync(
    'openssl',
    [
      'req',
      '-x509',
      '-newkey',
      'rsa:2048',
      '-nodes',
      '-days',
      '1',
      '-subj',
      '/CN=localhost',
      '-addext',
      'subjectAltName=DNS:localhost',
      '-keyout',
      'key',
      '-out',
      'cert',
    ],
    { cwd: dir, stdio: 'ignore' }
  )
  const ca = readFileSync(join(dir, 'cert')),
    received = []
  const upstream = tls.createServer({ cert: ca, key: readFileSync(join(dir, 'key')) }, (socket) => {
    socket.on('error', () => {})
    let buf = Buffer.alloc(0)
    socket.on('data', (chunk) => {
      buf = Buffer.concat([buf, chunk])
      if (buf.length < 8) return
      const tag = buf.toString('ascii', 0, 4)
      if (tag === 'GRH1') {
        const n = buf.readUInt16BE(4)
        if (!buf.includes('\r\n\r\n')) return
        assert.equal(buf.toString('utf8', 6, 6 + n), 'alice-bearer')
        assert.match(buf.toString('ascii', 6 + n), /^GET \/v1\/fleet HTTP\/1.1/)
        socket.end(
          'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: fleet.snapshot\ndata: {"updated":[],"removed":[]}\n\nevent: fleet.changed\ndata: {"updated":[],"removed":["old"]}\n\n'
        )
        return
      }
      assert.equal(tag, 'GRE1')
      if (buf.length < 8 + buf.readUInt32BE(4)) return
      const data = JSON.parse(buf.subarray(8))
      received.push(data)
      const out = Buffer.from(
        JSON.stringify(
          data.identity === 'login-api'
            ? {
                session: data.secret + '-bearer',
                user: data.secret,
                expires: Math.floor(Date.now() / 1000) + 120,
              }
            : { messages: [], enabled: true, human: 'person' }
        )
      )
      const len = Buffer.alloc(4)
      len.writeUInt32BE(out.length)
      socket.write(len.subarray(0, 1))
      socket.end(Buffer.concat([len.subarray(1), out]))
    })
  })
  upstream.listen(0, '127.0.0.1')
  await once(upstream, 'listening')
  t.after(() => upstream.close())
  const bridge = gateway({
    host: '127.0.0.1',
    servername: 'localhost',
    port: upstream.address().port,
    ca,
  })
  const origin = 'https://grove.example.org'
  const server = app({ origin, bridge })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => server.close())
  const base = 'http://127.0.0.1:' + server.address().port
  // Use node:http to supply the Host header a TLS reverse proxy preserves.
  const http = await import('node:http')
  async function call(path, data, s = {}, from = origin) {
    const headers = {
      host: 'grove.example.org',
      origin: from,
      'content-type': 'application/json',
      cookie: s.cookie || '',
      'x-grove-view': s.view || '',
    }
    const req = http.request(base + '/api/' + path, { headers, method: data ? 'POST' : 'GET' })
    const result = once(req, 'response')
    req.end(data ? JSON.stringify(data) : undefined)
    const [res] = await result
    let text = ''
    for await (const chunk of res) text += chunk
    return { status: res.statusCode, text, cookie: res.headers['set-cookie']?.[0] }
  }
  assert.equal((await call('login', { key: 'alice' }, {}, 'https://other.example.org')).status, 403)
  assert.equal(received.length, 0)
  async function login(key) {
    const result = await call('login', { key })
    assert.equal(result.status, 200)
    assert.match(result.cookie, /HttpOnly; SameSite=Strict;.*; Secure/)
    assert(!result.text.includes('bearer'))
    return { cookie: result.cookie.split(';')[0], view: JSON.parse(result.text).view }
  }
  const a = await login('alice'),
    b = await login('bob')
  const mail = { name: 'oak', uid: 'uid-1', identity: 'login-api', bearer: 'untrusted' }
  assert.equal((await call('mail', mail, { ...b, view: a.view })).status, 401)
  for (const s of [a, b]) {
    assert.equal((await call('mail', mail, s)).status, 200)
    assert.deepEqual(received.at(-1), {
      name: 'oak',
      uid: 'uid-1',
      after: 0,
      cutoff: 0,
      bearer: s === a ? 'alice-bearer' : 'bob-bearer',
    })
  }
  const stream = await call('fleet?view=' + a.view, null, a)
  assert.match(stream.text, /fleet.snapshot[\s\S]*fleet.changed/)
  await call('logout', {}, a)
  const expired = await call('mail', mail, a)
  assert.equal(expired.status, 401)
  assert.match(JSON.parse(expired.text).error, /session ended or changed/)
  assert.equal((await call('mail', mail, b)).status, 200)
})

test('resource editor only forwards typed allocations for the pinned agent', () => {
  const target = { name: 'fern', uid: '123' }
  const resources = {
    agent: { cpuMillis: 500, memoryMiB: 2048 },
    tools: { cpuMillis: 200, memoryMiB: 512 },
    gpu: false,
  }
  const request = { ...target, resources, previous: null }
  assert.deepEqual(command('/api/setResources', { ...request, secure: false, action: 'delete' }), {
    ...request,
    identity: 'agent',
    action: 'setResources',
  })
  assert.throws(() => command('/api/setResources', { ...target, resources }))
  assert.throws(() =>
    command('/api/setResources', { ...request, resources: { ...resources, secure: false } })
  )
  assert.throws(() =>
    command('/api/setResources', {
      ...request,
      resources: { ...resources, agent: { cpuMillis: 0, memoryMiB: 1 } },
    })
  )
})
