export type PromoCode = {
  code: string
  basisPoints: number
  validUntil: string | null
}

export type PromoResult = {ok: true; basisPoints: number} | {ok: false; error: 'unknown-code' | 'expired-code'}

export const promoCodes: PromoCode[] = [
  {code: 'SPRING10', basisPoints: 1000, validUntil: '2026-05-31'},
  {code: 'WELCOME5', basisPoints: 500, validUntil: null},
]

export const volumeBasisPoints = (quantity: number): number => {
  if (quantity >= 50) {
    return 1000
  }
  if (quantity >= 10) {
    return 500
  }
  return 0
}

export const lookupPromo = (input: string, orderDate: string): PromoResult => {
  const normalized = input.trim().toUpperCase()
  const promo = promoCodes.find((candidate) => candidate.code === normalized)
  if (!promo) {
    return {ok: false, error: 'unknown-code'}
  }
  if (promo.validUntil !== null && orderDate > promo.validUntil) {
    return {ok: false, error: 'expired-code'}
  }
  return {ok: true, basisPoints: promo.basisPoints}
}

export const lineBasisPoints = (quantity: number, promoBasisPoints: number): number =>
  Math.max(volumeBasisPoints(quantity), promoBasisPoints)
