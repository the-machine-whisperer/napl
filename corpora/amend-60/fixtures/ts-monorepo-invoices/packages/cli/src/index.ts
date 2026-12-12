import {totals, validate, type Invoice, type LineItem} from '@invoices/invoice'
import {format, parseAmount} from '@invoices/money'

type RawLine = {description: string; quantity: number; unitPrice: string; taxRate: number}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value)

const readLine = (raw: unknown, currency: string): LineItem => {
  if (!isRecord(raw)) {
    throw new Error('each line must be an object')
  }
  const line: RawLine = {
    description: String(raw.description ?? ''),
    quantity: Number(raw.quantity),
    unitPrice: String(raw.unitPrice ?? ''),
    taxRate: Number(raw.taxRate ?? 0),
  }
  return {...line, unitPrice: parseAmount(line.unitPrice, currency)}
}

export const readInvoice = (json: string): Invoice => {
  const raw: unknown = JSON.parse(json)
  if (!isRecord(raw) || !Array.isArray(raw.lines)) {
    throw new Error('an invoice is an object with a lines array')
  }
  const currency = String(raw.currency ?? 'EUR')
  return {
    number: String(raw.number ?? ''),
    customer: String(raw.customer ?? ''),
    currency,
    lines: raw.lines.map((line) => readLine(line, currency)),
  }
}

export const renderInvoice = (invoice: Invoice): string => {
  const problems = validate(invoice)
  if (problems.length > 0) {
    throw new Error(problems.join('\n'))
  }
  const sums = totals(invoice)
  const lines = invoice.lines.map(
    (line) => `${line.description.padEnd(24)} ${String(line.quantity).padStart(4)} x ${format(line.unitPrice)}`,
  )
  return [
    `Invoice ${invoice.number}`,
    `Bill to: ${invoice.customer}`,
    '',
    ...lines,
    '',
    `Subtotal: ${format(sums.subtotal)}`,
    `Tax: ${format(sums.tax)}`,
    `Total: ${format(sums.total)}`,
  ].join('\n')
}
