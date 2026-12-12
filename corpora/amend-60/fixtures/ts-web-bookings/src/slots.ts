export type Booking = {
  id: number
  room: string
  date: string
  start: number
  end: number
  owner: string
}

export type BookingRequest = Omit<Booking, 'id'>

export const openingMinute = 8 * 60
export const closingMinute = 20 * 60
export const maxLengthMinutes = 4 * 60

export const parseTime = (text: string): number | null => {
  const match = /^([01]\d|2[0-3]):([0-5]\d)$/.exec(text)
  if (!match) {
    return null
  }
  return Number(match[1]) * 60 + Number(match[2])
}

export const formatTime = (minute: number): string => {
  const hours = String(Math.floor(minute / 60)).padStart(2, '0')
  const minutes = String(minute % 60).padStart(2, '0')
  return `${hours}:${minutes}`
}

export const overlaps = (a: {start: number; end: number}, b: {start: number; end: number}): boolean =>
  a.start < b.end && b.start < a.end

export const validateRequest = (request: BookingRequest, existing: Booking[]): string | null => {
  if (request.start >= request.end) {
    return 'start-after-end'
  }
  if (request.start < openingMinute || request.end > closingMinute) {
    return 'outside-opening-hours'
  }
  if (request.end - request.start > maxLengthMinutes) {
    return 'too-long'
  }
  if (request.owner.trim().length === 0) {
    return 'owner-required'
  }
  const clash = existing.find(
    (booking) => booking.room === request.room && booking.date === request.date && overlaps(booking, request),
  )
  return clash ? 'overlap' : null
}

export type BookingBook = {bookings: Booking[]; nextId: number}

export const createBook = (): BookingBook => ({bookings: [], nextId: 1})

export const book = (
  ledger: BookingBook,
  request: BookingRequest,
): {ok: true; booking: Booking} | {ok: false; error: string} => {
  const error = validateRequest(request, ledger.bookings)
  if (error) {
    return {ok: false, error}
  }
  const booking: Booking = {...request, owner: request.owner.trim(), id: ledger.nextId}
  ledger.bookings.push(booking)
  ledger.nextId += 1
  return {ok: true, booking}
}

export const bookingsFor = (ledger: BookingBook, room: string, date: string): Booking[] =>
  ledger.bookings.filter((booking) => booking.room === room && booking.date === date).sort((a, b) => a.start - b.start)
