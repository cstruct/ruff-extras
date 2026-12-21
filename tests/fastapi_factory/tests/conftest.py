from collections.abc import Iterator

import pytest
from api_client import ApiClient

from app.factory import create_app


@pytest.fixture
def app():
    return create_app()


@pytest.fixture
def client(app) -> Iterator[ApiClient]:
    with ApiClient(app) as client:
        yield client
