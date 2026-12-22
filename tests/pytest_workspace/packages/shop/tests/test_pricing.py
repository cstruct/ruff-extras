import pytest

from shop.pricing import tax


@pytest.mark.parametrize("rate", ["standard", "reduced"])
def test_tax(rate):
    assert tax(100, rate) > 0


def test_discount():
    from shop.pricing import apply_discount

    assert apply_discount(100, 10) == 90
