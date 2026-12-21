import pytest


@pytest.fixture
def db(db):
    return {**db, "unit": True}


@pytest.fixture(autouse=True)
def isolate():
    yield
