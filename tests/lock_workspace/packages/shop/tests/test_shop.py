from shop.client import fetch
from shop.config import load
from shop.names import shout


def test_fetch():
    assert fetch is not None


def test_load():
    assert load("a: 1") == {"a": 1}


def test_shout():
    assert shout("a") == "A"
