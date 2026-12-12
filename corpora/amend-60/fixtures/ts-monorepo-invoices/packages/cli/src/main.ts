import {readFileSync} from 'node:fs'
import {readInvoice, renderInvoice} from './index.ts'

const [command, file] = process.argv.slice(2)
if (command !== 'render' || !file) {
  process.stderr.write('usage: invoice render <file.json>\n')
  process.exit(2)
}
try {
  process.stdout.write(`${renderInvoice(readInvoice(readFileSync(file, 'utf8')))}\n`)
} catch (error) {
  process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`)
  process.exit(1)
}
