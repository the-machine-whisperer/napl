import json
import threading
import unittest
import urllib.error
import urllib.request

from inventory.server import make_server
from inventory.stock import Stock


def call(base: str, method: str, path: str, body=None):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    request = urllib.request.Request(base + path, data=data, method=method)
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read())


class ServerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = make_server(Stock(), 0)
        cls.base = "http://127.0.0.1:%d" % cls.server.server_address[1]
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def test_flow(self):
        status, _ = call(self.base, "POST", "/items", {"sku": "GEAR-1", "name": "Gear", "on_hand": 10})
        self.assertEqual(status, 201)
        status, body = call(self.base, "POST", "/items/GEAR-1/reserve", {"quantity": 4})
        self.assertEqual((status, body["reserved"]), (200, 4))
        status, body = call(self.base, "GET", "/items/GEAR-1/available")
        self.assertEqual((status, body["available"]), (200, 6))
        status, body = call(self.base, "POST", "/items/GEAR-1/reserve", {"quantity": 7})
        self.assertEqual((status, body["error"]), (409, "insufficient-stock"))

    def test_unknown_sku_is_404(self):
        status, body = call(self.base, "GET", "/items/NOPE/available")
        self.assertEqual((status, body["error"]), (404, "unknown-sku"))


if __name__ == "__main__":
    unittest.main()
