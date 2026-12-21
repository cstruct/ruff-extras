import pytest

from shop.config import load_settings

pytest_plugins = ["shop.testing"]


@pytest.fixture
def settings():
    return load_settings()
