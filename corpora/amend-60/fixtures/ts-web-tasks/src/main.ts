import {createServer} from 'node:http'
import {createHandler} from './server.ts'
import {createStore} from './tasks.ts'

const port = Number(process.env.PORT ?? 3000)
const server = createServer(createHandler(createStore()))
server.listen(port, () => {
  process.stdout.write(`tasks listening on http://localhost:${port}\n`)
})
