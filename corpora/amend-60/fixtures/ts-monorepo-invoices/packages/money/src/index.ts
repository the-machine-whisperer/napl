export type Money = {
  cents: number
  currency: string
}

export const money = (cents: number, currency: string): Money => {
  if (!Number.isInteger(cents)) {
    throw new Error(`cents must be an integer, got ${cents}`)
  }
  return {cents, currency}
}

export const parseAmount = (text: string, currency: string): Money => {
  const match = /^(-)?(\d+)(?:\.(\d{1,2}))?$/.exec(text.trim())
  if (!match) {
    throw new Error(`not an amount: ${text}`)
  }
  const cents = Number(match[2]) * 100 + Number((match[3] ?? '0').padEnd(2, '0'))
  return money(match[1] ? -cents : cents, currency)
}

const sameCurrency = (a: Money, b: Money): void => {
  if (a.currency !== b.currency) {
    throw new Error(`currency mismatch: ${a.currency} and ${b.currency}`)
  }
}

export const add = (a: Money, b: Money): Money => {
  sameCurrency(a, b)
  return money(a.cents + b.cents, a.currency)
}

export const multiply = (amount: Money, factor: number): Money =>
  money(Math.round(amount.cents * factor), amount.currency)

export const sum = (amounts: Money[], currency: string): Money =>
  amounts.reduce((total, amount) => add(total, amount), money(0, currency))

export const format = (amount: Money): string => {
  const sign = amount.cents < 0 ? '-' : ''
  const absolute = Math.abs(amount.cents)
  const units = Math.floor(absolute / 100)
  const cents = String(absolute % 100).padStart(2, '0')
  return `${sign}${units}.${cents} ${amount.currency}`
}
