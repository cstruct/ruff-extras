import pytest
from fastapi.testclient import TestClient
from httpx import ASGITransport, AsyncClient

from shopapi.main import app


@pytest.fixture
def anyio_backend():
    return "asyncio"


@pytest.fixture
def client():
    return TestClient(app)


@pytest.fixture
async def async_client():
    transport = ASGITransport(app=app)
    async with AsyncClient(transport=transport, base_url="http://test") as client:
        yield client


@pytest.fixture
def auth_client(client):
    token = client.post("/api/users/login").json()["token"]
    client.headers["authorization"] = token
    return client
