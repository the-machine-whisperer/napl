import json
import os
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from inventory.stock import Stock, StockError, add_item, get_item, list_items, release, reserve

STATUS_BY_CODE = {"unknown-sku": 404, "duplicate-sku": 409, "insufficient-stock": 409}
ACTION_PATH = re.compile(r"^/items/([A-Za-z0-9-]+)/(reserve|release|available)$")


def make_handler(stock: Stock):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def send_json(self, status: int, body) -> None:
            payload = json.dumps(body).encode("utf-8")
            self.send_response(status)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def read_json(self) -> dict:
            length = int(self.headers.get("content-length") or 0)
            raw = self.rfile.read(length) if length else b""
            try:
                body = json.loads(raw or b"{}")
            except json.JSONDecodeError:
                raise StockError("bad-json")
            if not isinstance(body, dict):
                raise StockError("bad-json")
            return body

        def fail(self, error: StockError) -> None:
            self.send_json(STATUS_BY_CODE.get(error.code, 400), {"error": error.code})

        def do_GET(self) -> None:
            if self.path == "/items":
                self.send_json(200, [item.as_dict() for item in list_items(stock)])
                return
            match = ACTION_PATH.match(self.path)
            if match and match.group(2) == "available":
                try:
                    item = get_item(stock, match.group(1))
                except StockError as error:
                    self.fail(error)
                    return
                self.send_json(200, {"sku": item.sku, "available": item.available})
                return
            self.send_json(404, {"error": "not-found"})

        def do_POST(self) -> None:
            try:
                body = self.read_json()
                if self.path == "/items":
                    item = add_item(stock, str(body.get("sku", "")), str(body.get("name", "")), int(body.get("on_hand", 0)))
                    self.send_json(201, item.as_dict())
                    return
                match = ACTION_PATH.match(self.path)
                if match and match.group(2) in ("reserve", "release"):
                    action = reserve if match.group(2) == "reserve" else release
                    item = action(stock, match.group(1), int(body.get("quantity", 0)))
                    self.send_json(200, item.as_dict())
                    return
            except StockError as error:
                self.fail(error)
                return
            except (TypeError, ValueError):
                self.send_json(400, {"error": "bad-request"})
                return
            self.send_json(404, {"error": "not-found"})

    return Handler


def make_server(stock: Stock, port: int) -> ThreadingHTTPServer:
    return ThreadingHTTPServer(("127.0.0.1", port), make_handler(stock))


if __name__ == "__main__":
    server = make_server(Stock(), int(os.environ.get("PORT", "8080")))
    server.serve_forever()
