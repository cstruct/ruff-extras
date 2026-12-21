from app.deps import get_db


def test_pure():
    assert 1 + 1 == 2


def test_direct():
    assert get_db() == "db"
