export type Room = {
  id: string
  name: string
  seats: number
}

export const rooms: Room[] = [
  {id: 'atlas', name: 'Atlas', seats: 4},
  {id: 'borealis', name: 'Borealis', seats: 8},
  {id: 'cygnus', name: 'Cygnus', seats: 12},
]

export const findRoom = (id: string): Room | undefined => rooms.find((room) => room.id === id)
