import type {Room} from './rooms.ts'
import {closingMinute, formatTime, openingMinute, type Booking} from './slots.ts'

const hourCells = (bookings: Booking[]): string => {
  const cells: string[] = []
  for (let minute = openingMinute; minute < closingMinute; minute += 60) {
    const taken = bookings.some((booking) => booking.start < minute + 60 && minute < booking.end)
    cells.push(`<td class="${taken ? 'taken' : 'free'}" title="${formatTime(minute)}"></td>`)
  }
  return cells.join('')
}

export const renderGrid = (date: string, rooms: Room[], bookingsOf: (room: string) => Booking[]): string => {
  const header: string[] = []
  for (let minute = openingMinute; minute < closingMinute; minute += 60) {
    header.push(`<th>${formatTime(minute)}</th>`)
  }
  const rows = rooms.map((room) => `<tr><th>${room.name} (${room.seats})</th>${hourCells(bookingsOf(room.id))}</tr>`)
  return [
    '<!doctype html>',
    '<html lang="en">',
    `<head><meta charset="utf-8"><title>Rooms on ${date}</title></head>`,
    `<body><h1>Rooms on ${date}</h1><table><tr><th></th>${header.join('')}</tr>${rows.join('')}</table></body>`,
    '</html>',
  ].join('\n')
}
