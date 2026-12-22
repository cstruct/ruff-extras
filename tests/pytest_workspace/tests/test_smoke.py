from billing.invoice import invoice_total
from shop.cart import Cart


def test_checkout(settings):
    cart = Cart()
    cart.add(100)
    assert invoice_total(cart.total()) == 125
