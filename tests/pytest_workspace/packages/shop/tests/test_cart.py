from helpers import make_prices

from shop.cart import empty_cart


def test_empty():
    assert empty_cart().items == []


def test_total(cart):
    for price in make_prices(2):
        cart.add(price)
    assert cart.total() == 20


def test_currency(settings):
    assert settings["currency"] == "SEK"


class TestDiscount:
    percent = 50

    def test_half(self, cart):
        cart.add(10)
        assert cart.total(self.percent) == 5

    def test_none(self):
        assert empty_cart().total() == 0
