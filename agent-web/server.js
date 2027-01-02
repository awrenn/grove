import { createServer } from 'node:http'
import { readFileSync } from 'node:fs'
import { randomBytes } from 'node:crypto'
import { pathToFileURL } from 'node:url'
import { gateway } from './gateway.js'

function check(ok, status = 400) {
  if (!ok) throw Object.assign(new Error('Rejected'), { status })
}

export function command(path, input) {
  const { name, uid, after = 0, body, conversation, cutoff = 0, cursor = '' } = input
  if (path === '/api/history') {
    check(typeof cursor === 'string' && cursor.length <= 8192)
    return { identity: 'agent', action: 'history', cursor }
  }
  check(
    typeof name === 'string' &&
      /^[a-z0-9-]{1,63}$/.test(name) &&
      typeof uid === 'string' &&
      /^[a-zA-Z0-9-]{1,128}$/.test(uid)
  )
  if (path === '/api/mail') {
    check([after, cutoff].every((n) => Number.isSafeInteger(n) && n >= 0))
    check(
      body === undefined ||
        (typeof body === 'string' && body.trim() && Buffer.byteLength(body) <= 32768)
    )
    check(
      conversation === undefined ||
        (typeof conversation === 'string' && /^[a-f0-9]{32}$/.test(conversation))
    )
    const { track } = input
    check(track === undefined || (body === undefined && Number.isSafeInteger(track) && track > 0))
    return { name, uid, after, cutoff, conversation, body, track }
  }
  if (path === '/api/resources') return { identity: 'agent', action: 'resources', name, uid }
  if (path === '/api/setResources') {
    for (const value of [input.resources, input.previous]) {
      if (value === null) continue
      check(typeof value?.gpu === 'boolean' && Object.keys(value).length === 3)
      for (const size of [value.agent, value.tools]) {
        check(
          size &&
            Object.keys(size).length === 2 &&
            [size.cpuMillis, size.memoryMiB].every(
              (n) => Number.isSafeInteger(n) && n > 0 && n <= 4294967295
            )
        )
      }
    }
    return {
      identity: 'agent',
      action: 'setResources',
      name,
      uid,
      previous: input.previous,
      resources: input.resources,
    }
  }
  check(['/api/suspend', '/api/resume', '/api/retire'].includes(path), 404)
  if (path === '/api/retire') check(input.confirm === name)
  return { identity: 'agent', action: path.slice(5), name, uid }
}

export function app({ origin, bridge, demo = false, passkeys = false }) {
  const url = new URL(origin)
  const secure = url.protocol === 'https:'
  check(secure || (url.protocol === 'http:' && ['localhost', '127.0.0.1'].includes(url.hostname)))
  check(url.origin === origin && (demo ? !bridge : !!bridge))
  const cookie = secure ? '__Host-grove' : 'grove-local'
  const sessions = new Map()
  const assets = new Map(
    [
      'index.html',
      'app.js',
      'passkeys.js',
      'style.css',
      'model.js',
      'navigation.js',
      'navigation.wasm',
      'preferences.js',
      'art.js',
      'chat.js',
      'tree.svg',
      ...(demo ? ['demo.js'] : []),
    ].map((name) => ['/' + name, readFileSync(new URL('./public/' + name, import.meta.url))])
  )
  function end(id) {
    const session = sessions.get(id)
    if (!session) return
    sessions.delete(id)
    clearTimeout(session.timer)
    for (const stream of session.streams) stream.abort()
  }
  const server = createServer(async (req, res) => {
    res.setHeader('Cache-Control', 'no-store')
    res.setHeader('X-Content-Type-Options', 'nosniff')
    res.setHeader('Referrer-Policy', 'no-referrer')
    res.setHeader(
      'Content-Security-Policy',
      "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
    )
    const json = (data, status = 200) => {
      res.writeHead(status, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(data))
    }
    const setCookie = (value, ttl) =>
      res.setHeader(
        'Set-Cookie',
        cookie +
          '=' +
          value +
          '; Path=/; HttpOnly; SameSite=Strict; Max-Age=' +
          ttl +
          (secure ? '; Secure' : '')
      )
    try {
      check(req.headers.host === url.host, 403)
      const path = req.url === '/' ? '/index.html' : req.url
      if (req.method === 'GET' && assets.has(path)) {
        res.setHeader(
          'Content-Type',
          {
            wasm: 'application/wasm',
            js: 'text/javascript',
            html: 'text/html',
            css: 'text/css',
            svg: 'image/svg+xml',
          }[path.split('.').pop()]
        )
        return res.end(assets.get(path))
      }
      const id = req.headers.cookie
        ?.split(/;\s*/)
        .find((p) => p.startsWith(cookie + '='))
        ?.slice(cookie.length + 1)
      const session = sessions.get(id)
      if (req.method === 'GET' && path === '/api/session')
        return json({
          demo,
          passkeys: passkeys || undefined,
          user: session?.user,
          view: session?.view,
        })
      check(!demo, 404)
      if (path.startsWith('/api/fleet?view=') && req.method === 'GET') {
        check(session && path === '/api/fleet?view=' + session.view, 401)
        check(session.streams.size < 8, 429)
        const abort = new AbortController()
        session.streams.add(abort)
        res.once('close', () => abort.abort())
        try {
          await bridge.fleet(session.token, res, abort.signal)
        } finally {
          session.streams.delete(abort)
        }
        return
      }
      check(
        req.method === 'POST' &&
          req.headers.origin === origin &&
          req.headers['content-type'] === 'application/json',
        403
      )
      const chunks = []
      let size = 0
      for await (const part of req) {
        size += part.length
        check(size <= 65536, 413)
        chunks.push(part)
      }
      let input
      try {
        input = JSON.parse(Buffer.concat(chunks))
      } catch {
        check(false)
      }
      check(input && typeof input === 'object')
      const passkeyLogin = passkeys && path === '/api/passkey-login'
      if (passkeys && path === '/api/passkey-challenge') {
        const reply = await bridge.exchange({ identity: 'challenge-passkey' })
        check(reply.challenge && reply.publicKey, 502)
        return json({ challenge: reply.challenge, publicKey: reply.publicKey })
      }
      if (path !== '/api/login' && !passkeyLogin)
        check(session && req.headers['x-grove-view'] === session.view, 401)
      if (path === '/api/logout') {
        end(id)
        setCookie('', 0)
        return json({})
      }
      if (path === '/api/login' || passkeyLogin) {
        if (!passkeyLogin)
          check(typeof input.key === 'string' && input.key.length > 0 && input.key.length <= 4096)
        check(sessions.size < 1024, 429)
        const auth = await bridge.exchange(
          passkeyLogin
            ? {
                identity: 'login-passkey',
                challenge: input.challenge,
                credential: input.credential,
              }
            : { identity: 'login-api', secret: input.key }
        )
        const ttl = Math.min(86400, auth.expires - Math.floor(Date.now() / 1000))
        check(
          typeof auth.session === 'string' &&
            auth.session.length <= 4096 &&
            typeof auth.user === 'string' &&
            ttl > 0,
          401
        )
        end(id)
        const sid = randomBytes(32).toString('hex')
        const view = randomBytes(16).toString('hex')
        sessions.set(sid, {
          view,
          user: auth.user,
          token: auth.session,
          streams: new Set(),
          timer: setTimeout(() => end(sid), ttl * 1000).unref(),
        })
        setCookie(sid, ttl)
        return json({ user: auth.user, view })
      }
      check(session, 401)
      let request
      if (passkeys && path === '/api/passkey-register') request = { identity: 'register-passkey' }
      else if (passkeys && path === '/api/passkey-link')
        request = {
          identity: 'link-passkey',
          challenge: input.challenge,
          credential: input.credential,
        }
      else request = command(path, input)
      const reply = await bridge.exchange({ ...request, bearer: session.token })
      check(sessions.get(id) === session, 401)
      if (reply.error) {
        if (/session expired|unregistered/i.test(reply.error)) {
          end(id)
          check(false, 401)
        }
        return json(
          {
            error:
              reply.error === 'changed'
                ? 'Conversation changed. Reopen chat.'
                : 'Request denied or unavailable.',
          },
          403
        )
      }
      if (request.action && request.action !== 'history') check(reply.uid === request.uid, 502)
      json(reply)
    } catch (e) {
      if (res.headersSent || res.destroyed) return res.destroy()
      const status = e.status || 502
      json(
        {
          error:
            {
              401:
                req.url === '/api/login'
                  ? 'Grove couldn’t verify the API key. Paste the full key or use a passkey.'
                  : req.url === '/api/passkey-login'
                  ? 'Grove couldn’t verify the passkey. Choose the passkey saved for this site or use your API key.'
                  : 'Your session ended or changed. Sign in again.',
              403: 'Access denied.',
              429: 'Too many sessions.',
              502: 'Gateway unavailable. Check delivery before retrying.',
            }[status] || 'Invalid request.',
        },
        status
      )
    }
  })
  server.once('close', () => {
    for (const id of sessions.keys()) end(id)
  })
  return server
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const {
    PORT = 4173,
    HOST = '127.0.0.1',
    GROVE_ORIGIN = 'http://127.0.0.1:' + PORT,
    GROVE_GATEWAY,
    GROVE_GATEWAY_CA,
    GROVE_GATEWAY_SERVER_NAME,
  } = process.env
  const demo = process.argv.includes('--demo')
  if (!demo && !GROVE_GATEWAY) throw new Error('Set GROVE_GATEWAY=host[:port] or run npm run demo')
  const [host, port] = GROVE_GATEWAY?.split(':') || []
  if (!['127.0.0.1', 'localhost'].includes(HOST) && !GROVE_ORIGIN.startsWith('https://'))
    throw new Error('Configure HTTPS origin')
  const bridge = demo
    ? null
    : gateway({
        host,
        servername: GROVE_GATEWAY_SERVER_NAME,
        port: port ? Number(port) : 443,
        ca: GROVE_GATEWAY_CA && readFileSync(GROVE_GATEWAY_CA),
      })
  app({
    origin: GROVE_ORIGIN,
    bridge,
    demo,
    passkeys: !demo && process.env.GROVE_PASSKEYS === 'true',
  }).listen(Number(PORT), HOST, () => console.log('Grove ' + (demo ? 'demo ' : '') + GROVE_ORIGIN))
}
