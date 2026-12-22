from app import greet, part


def test_greet():
    assert greet("Ada") == "Hello Ada"


def test_part():
    assert part("Ada") == "Bye Ada"
