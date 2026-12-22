import pytest

from admin import app
from lib.testing import ApiClient


@pytest.fixture
def anyio_backend():
    return "asyncio"


@pytest.fixture
async def client():
    async with ApiClient(app) as client:
        yield client


@pytest.fixture
async def session(client):
    return client, "secret"
