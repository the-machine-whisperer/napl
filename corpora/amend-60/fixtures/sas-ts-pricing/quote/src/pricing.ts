import {lineBasisPoints, lookupPromo} from './discounts.ts'

export type OrderLine = {
  sku: string
  unitCents: number
  quantity: number
}

export type QuoteInput = {
  lines: OrderLine[]
  promoCode: string | null
  orderDate: string
}

export type Quote = {
  subtotalCents: number
  discountCents: number
  shippingCents: number
  vatCents: number
  totalCents: number
  promoError: string | null
}

export const freeShippingThresholdCents = 10000
export const flatShippingCents = 490
export const vatBasisPoints = 2000

export const applyBasisPoints = (cents: number, basisPoints: number): number =>
  Math.round((cents * basisPoints) / 10000)

export const quote = (input: QuoteInput): Quote => {
  const promo = input.promoCode === null ? null : lookupPromo(input.promoCode, input.orderDate)
  const promoBasisPoints = promo !== null && promo.ok ? promo.basisPoints : 0
  const gross = input.lines.reduce((total, line) => total + line.unitCents * line.quantity, 0)
  const discountCents = input.lines.reduce(
    (total, line) =>
      total + applyBasisPoints(line.unitCents * line.quantity, lineBasisPoints(line.quantity, promoBasisPoints)),
    0,
  )
  const discounted = gross - discountCents
  const shippingCents = input.lines.length === 0 || discounted >= freeShippingThresholdCents ? 0 : flatShippingCents
  const vatCents = applyBasisPoints(discounted + shippingCents, vatBasisPoints)
  return {
    subtotalCents: gross,
    discountCents,
    shippingCents,
    vatCents,
    totalCents: discounted + shippingCents + vatCents,
    promoError: promo !== null && !promo.ok ? promo.error : null,
  }
}
