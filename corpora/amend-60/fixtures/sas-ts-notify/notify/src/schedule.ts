export type Request = {
  minute: number
  urgent: boolean
}

export type Decision = {deliver: true; atMinute: number; deferred: boolean} | {deliver: false; reason: 'daily-limit'}

export const quietStart = 22 * 60
export const quietEnd = 7 * 60
export const dailyLimit = 3

export const inQuietHours = (minute: number): boolean => minute >= quietStart || minute < quietEnd

export const deliveryMinute = (request: Request): number => {
  if (request.urgent || !inQuietHours(request.minute)) {
    return request.minute
  }
  return quietEnd
}

export const decide = (request: Request, sentToday: number): Decision => {
  if (!request.urgent && sentToday >= dailyLimit) {
    return {deliver: false, reason: 'daily-limit'}
  }
  const atMinute = deliveryMinute(request)
  return {deliver: true, atMinute, deferred: atMinute !== request.minute}
}
