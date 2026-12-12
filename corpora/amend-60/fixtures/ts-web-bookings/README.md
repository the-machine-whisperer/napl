# ts-web-bookings

Meeting-room booking for one office, served by `node:http`.

- `GET /` renders today's availability grid as HTML.
- `GET /api/rooms` lists the rooms.
- `GET /api/rooms/:room/bookings?date=YYYY-MM-DD` lists a room's bookings for a day.
- `POST /api/bookings` with `{"room", "date", "start", "end", "owner"}` books a slot. Times are `HH:MM`.

Rules: a booking lies inside opening hours (08:00 to 20:00), starts before it ends, lasts at most 4 hours, and never
overlaps another booking of the same room. Run `npm test` for the tests.
