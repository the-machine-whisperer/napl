import {createServer} from 'node:http'
import {createApp} from './app.ts'
import {createBook} from './slots.ts'

const port = Number(process.env.PORT ?? 3001)
const today = (): string => new Date().toISOString().slice(0, 10)
createServer(createApp(createBook(), today)).listen(port, () => {
  process.stdout.write(`bookings listening on http://localhost:${port}\n`)
})
