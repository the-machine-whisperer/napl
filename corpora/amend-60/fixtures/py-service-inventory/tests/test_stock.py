import unittest

from inventory.stock import Stock, StockError, add_item, list_items, release, reserve


class StockTest(unittest.TestCase):
    def setUp(self):
        self.stock = Stock()
        add_item(self.stock, "BOLT-10", "Bolt 10 mm", 50)

    def test_reserve_reduces_available(self):
        item = reserve(self.stock, "BOLT-10", 20)
        self.assertEqual(item.available, 30)

    def test_reserve_refuses_more_than_available(self):
        with self.assertRaises(StockError) as caught:
            reserve(self.stock, "BOLT-10", 51)
        self.assertEqual(caught.exception.code, "insufficient-stock")

    def test_release_returns_stock(self):
        reserve(self.stock, "BOLT-10", 5)
        self.assertEqual(release(self.stock, "BOLT-10", 5).available, 50)

    def test_release_refuses_more_than_reserved(self):
        with self.assertRaises(StockError):
            release(self.stock, "BOLT-10", 1)

    def test_duplicate_and_negative_items_are_refused(self):
        with self.assertRaises(StockError) as duplicate:
            add_item(self.stock, "BOLT-10", "again", 1)
        self.assertEqual(duplicate.exception.code, "duplicate-sku")
        with self.assertRaises(StockError) as negative:
            add_item(self.stock, "NUT-4", "Nut", -1)
        self.assertEqual(negative.exception.code, "negative-quantity")

    def test_list_is_sorted_by_sku(self):
        add_item(self.stock, "ANCHOR-2", "Anchor", 3)
        self.assertEqual([item.sku for item in list_items(self.stock)], ["ANCHOR-2", "BOLT-10"])


if __name__ == "__main__":
    unittest.main()
