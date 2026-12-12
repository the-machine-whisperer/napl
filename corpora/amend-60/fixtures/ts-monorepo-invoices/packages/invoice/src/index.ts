import {add, money, multiply, sum, type Money} from '@invoices/money'

export type LineItem = {
  description: string
  quantity: number
  unitPrice: Money
  taxRate: number
}

export type Invoice = {
  number: string
  customer: string
  currency: string
  lines: LineItem[]
}

export type Totals = {
  subtotal: Money
  tax: Money
  total: Money
}

export const lineNet = (line: LineItem): Money => multiply(line.unitPrice, line.quantity)

export const lineTax = (line: LineItem): Money => multiply(lineNet(line), line.taxRate)

export const validate = (invoice: Invoice): string[] => {
  const problems: string[] = []
  if (!/^INV-\d{4,}$/.test(invoice.number)) {
    problems.push('number must look like INV-0001')
  }
  if (invoice.lines.length === 0) {
    problems.push('an invoice needs at least one line')
  }
  invoice.lines.forEach((line, index) => {
    if (!Number.isInteger(line.quantity) || line.quantity <= 0) {
      problems.push(`line ${index + 1}: quantity must be a positive integer`)
    }
    if (line.taxRate < 0 || line.taxRate > 1) {
      problems.push(`line ${index + 1}: tax rate must be between 0 and 1`)
    }
    if (line.unitPrice.currency !== invoice.currency) {
      problems.push(`line ${index + 1}: currency must be ${invoice.currency}`)
    }
  })
  return problems
}

export const totals = (invoice: Invoice): Totals => {
  const subtotal = sum(invoice.lines.map(lineNet), invoice.currency)
  const tax = sum(invoice.lines.map(lineTax), invoice.currency)
  return {subtotal, tax, total: add(subtotal, tax)}
}

export const emptyTotals = (currency: string): Totals => ({
  subtotal: money(0, currency),
  tax: money(0, currency),
  total: money(0, currency),
})
