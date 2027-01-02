import { isIP } from 'node:net'
// The browser never selects a gateway, raw channel, role or bearer.
import tls from 'node:tls'
import http from 'node:http'
import { once } from 'node:events'
import { pipeline } from 'node:stream/promises'

export function gateway({ host, port = 443, ca, servername = host }) {
  async function open(tag, signal) {
    const socket = tls.connect({
      host,
      port,
      servername: isIP(servername) ? undefined : servername,
      ca,
      signal,
    })
    socket.setTimeout(12000, () => socket.destroy(new Error('Gateway timeout')))
    await once(socket, 'secureConnect')
    socket.on('error', () => {}) // stream reads and HTTP requests surface connection errors
    socket.write(tag)
    return socket
  }
  return {
    async exchange(request) {
      const socket = await open('GRE1')
      try {
        const data = Buffer.from(JSON.stringify(request))
        const header = Buffer.alloc(4)
        header.writeUInt32BE(data.length)
        socket.write(Buffer.concat([header, data]))
        let size = 0,
          length
        const chunks = []
        for await (const chunk of socket) {
          chunks.push(chunk)
          size += chunk.length
          if (length === undefined && size >= 4) {
            length = Buffer.concat(chunks).readUInt32BE()
            if (length > 12 * 1024 * 1024) throw new Error('Oversize response')
          }
          if (size === length + 4) return JSON.parse(Buffer.concat(chunks).subarray(4))
          if (size > length + 4) throw new Error('Invalid frame')
        }
        throw new Error('No gateway response')
      } finally {
        socket.destroy()
      }
    },
    async fleet(token, out, signal) {
      const socket = await open('GRH1', signal)
      try {
        const header = Buffer.alloc(2)
        header.writeUInt16BE(Buffer.byteLength(token))
        socket.write(Buffer.concat([header, Buffer.from(token)]))
        const request = http.request({
          path: '/v1/fleet',
          headers: { Host: 'localhost', Accept: 'text/event-stream' },
          createConnection: () => socket,
          signal,
        })
        const response = once(request, 'response')
        request.end()
        const [res] = await response
        if (res.statusCode !== 200 || res.headers['content-type'] !== 'text/event-stream')
          throw new Error('Fleet unavailable ' + res.statusCode + ' ' + res.headers['content-type'])
        socket.setTimeout(45000)
        out.writeHead(200, { 'Content-Type': 'text/event-stream', 'X-Accel-Buffering': 'no' })
        out.flushHeaders()
        await pipeline(res, out, { signal })
      } finally {
        socket.destroy()
      }
    },
  }
}
