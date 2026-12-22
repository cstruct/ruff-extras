import pytest

from shop.cart import Cart
from shop.db import connect


@pytest.fixture
def db():
    return connect()


@pytest.fixture
def cart(db):
    return Cart(db)
