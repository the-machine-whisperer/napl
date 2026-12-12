import {request as httpRequest, createServer, type IncomingMessage, type Server} from 'node:http'
import type {Socket} from 'node:net'

export type RequestKind = 'cas' | 'put' | 'read'

export type RequestMeta = {client: string; kind: RequestKind; method: string; path: string}

export type Proxy = {
  url: string
  setBlackhole: (ms: number) => void
  onRequest: (listener: (meta: RequestMeta) => void) => void
  stats: () => {forwarded: number; held: number; blackholes: number}
  close: () => Promise<void>
}

function pathOf(url: string): string {
  return url.split('?')[0] ?? url
}

function kindOf(method: string, url: string): RequestKind {
  if (method === 'POST' && pathOf(url).endsWith(':cas')) return 'cas'
  return method === 'PUT' ? 'put' : 'read'
}

function classify(request: IncomingMessage): RequestMeta {
  const method = request.method ?? 'GET'
  const path = request.url ?? '/'
  const clientHeader = request.headers['x-rig-client']
  return {client: typeof clientHeader === 'string' ? clientHeader : 'unknown', kind: kindOf(method, path), method, path}
}

export function startProxy(upstream: string): Promise<Proxy> {
  const target = new URL(upstream)
  const listeners: ((meta: RequestMeta) => void)[] = []
  const sockets = new Set<Socket>()
  const held = new Set<Socket>()
  const counters = {forwarded: 0, held: 0, blackholes: 0}
  let blackholed = false
  let timer: NodeJS.Timeout | null = null

  const server: Server = createServer((request, response) => {
    const meta = classify(request)
    for (const listener of listeners) listener(meta)
    const clientSocket = request.socket
    if (blackholed) {
      held.add(clientSocket)
      counters.held += 1
      request.resume()
      return
    }
    counters.forwarded += 1
    const forward = httpRequest(
      {
        host: target.hostname,
        port: Number(target.port),
        method: request.method,
        path: request.url,
        headers: {...request.headers, connection: 'close'},
      },
      (upstreamResponse) => {
        if (blackholed) {
          held.add(clientSocket)
          counters.held += 1
          upstreamResponse.resume()
          return
        }
        response.writeHead(upstreamResponse.statusCode ?? 502, {...upstreamResponse.headers, connection: 'close'})
        upstreamResponse.pipe(response)
      },
    )
    forward.on('error', () => clientSocket.destroy())
    request.pipe(forward)
  })
  server.on('connection', (socket) => {
    sockets.add(socket)
    socket.on('close', () => sockets.delete(socket))
  })

  const setBlackhole = (ms: number): void => {
    counters.blackholes += 1
    blackholed = true
    if (timer !== null) clearTimeout(timer)
    timer = setTimeout(() => {
      blackholed = false
      for (const socket of held) socket.destroy()
      held.clear()
    }, ms)
  }

  return new Promise((resolve, reject) => {
    server.on('error', reject)
    server.listen(0, '127.0.0.1', () => {
      const address = server.address()
      if (typeof address !== 'object' || address === null) {
        reject(new Error('proxy has no address'))
        return
      }
      resolve({
        url: `http://127.0.0.1:${address.port}`,
        setBlackhole,
        onRequest: (listener) => {
          listeners.push(listener)
        },
        stats: () => ({...counters}),
        close: () =>
          new Promise<void>((done) => {
            if (timer !== null) clearTimeout(timer)
            for (const socket of sockets) socket.destroy()
            server.close(() => done())
          }),
      })
    })
  })
}
