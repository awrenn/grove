// Loopback HTTPS fixture, using the ephemeral TLS key from network_cli_enrollment.
import { createServer } from 'node:https'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { app } from './server.js'
import { gateway } from './gateway.js'

const origin = process.env.GROVE_PASSKEY_ORIGIN
const [host, port] = process.env.GROVE_GATEWAY.split(':')
if (host !== '127.0.0.1' || new URL(origin).hostname !== 'localhost')
  throw Error('Local tests only')
const cert = readFileSync(process.env.GROVE_GATEWAY_CA)
const key = readFileSync(join(dirname(process.env.GROVE_GATEWAY_CA), 'tls.key'))
const web = app({ origin, bridge: gateway({ host, port: Number(port), ca: cert }), passkeys: true })
createServer({ cert, key }, web.listeners('request')[0]).listen(
  Number(new URL(origin).port),
  host,
  () => console.log('ready')
)
