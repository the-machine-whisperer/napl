# ts-web-tasks

A small task board served by `node:http`. `GET /` renders the board as HTML, and `/api/tasks` is a JSON API.

- `GET /api/tasks?filter=all|open|done` lists tasks.
- `POST /api/tasks` with `{"title": "..."}` creates a task. Titles are trimmed and must not be empty.
- `PATCH /api/tasks/:id` with `{"done": true}` marks a task done or open.
- `DELETE /api/tasks/:id` removes a task.

Run `npm start` (port 3000, or `PORT`). Run `npm test` for the tests.
