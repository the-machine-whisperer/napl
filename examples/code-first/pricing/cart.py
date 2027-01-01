def total(items):
    return sum(price for _, price in items)


def discount(amount, percent):
    return amount - amount * percent / 100
