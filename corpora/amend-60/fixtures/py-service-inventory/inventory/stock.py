from dataclasses import dataclass, field


class StockError(Exception):
    def __init__(self, code: str):
        super().__init__(code)
        self.code = code


@dataclass
class Item:
    sku: str
    name: str
    on_hand: int
    reserved: int = 0

    @property
    def available(self) -> int:
        return self.on_hand - self.reserved

    def as_dict(self) -> dict:
        return {"sku": self.sku, "name": self.name, "on_hand": self.on_hand, "reserved": self.reserved}


@dataclass
class Stock:
    items: dict = field(default_factory=dict)


def add_item(stock: Stock, sku: str, name: str, on_hand: int) -> Item:
    if not sku or not sku.strip():
        raise StockError("sku-required")
    if sku in stock.items:
        raise StockError("duplicate-sku")
    if on_hand < 0:
        raise StockError("negative-quantity")
    item = Item(sku=sku.strip(), name=name.strip(), on_hand=on_hand)
    stock.items[item.sku] = item
    return item


def get_item(stock: Stock, sku: str) -> Item:
    item = stock.items.get(sku)
    if item is None:
        raise StockError("unknown-sku")
    return item


def reserve(stock: Stock, sku: str, quantity: int) -> Item:
    item = get_item(stock, sku)
    if quantity <= 0:
        raise StockError("bad-quantity")
    if quantity > item.available:
        raise StockError("insufficient-stock")
    item.reserved += quantity
    return item


def release(stock: Stock, sku: str, quantity: int) -> Item:
    item = get_item(stock, sku)
    if quantity <= 0 or quantity > item.reserved:
        raise StockError("bad-quantity")
    item.reserved -= quantity
    return item


def list_items(stock: Stock) -> list:
    return [stock.items[sku] for sku in sorted(stock.items)]
