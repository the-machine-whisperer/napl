# py-service-inventory

A warehouse stock service on the Python standard library (`http.server`). No third-party packages.

- `GET /items` lists items with `sku`, `name`, `on_hand` and `reserved`.
- `POST /items` with `{"sku", "name", "on_hand"}` adds an item.
- `POST /items/<sku>/reserve` with `{"quantity"}` reserves stock for an order.
- `POST /items/<sku>/release` with `{"quantity"}` releases a reservation.
- `GET /items/<sku>/available` returns `on_hand - reserved`.

Run `python3 -m inventory.server` (port 8080, or `PORT`). Run `python3 -m unittest discover -s tests -t .` for the tests.
