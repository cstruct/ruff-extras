from shop.pricing import apply_discount, round_price


class Cart:
    def __init__(self, db=None):
        self.db = db
        self.items = []

    def add(self, price):
        self.items.append(price)

    def total(self, discount=0):
        return round_price(apply_discount(sum(self.items), discount))


def empty_cart():
    return Cart()
