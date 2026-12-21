import pytest

from lib.testing import ApiClient

pytestmark = pytest.mark.anyio


async def pair(client: ApiClient) -> tuple[ApiClient, int]:
    return client, 1


async def test_unpacked(session):
    client, token = session
    assert token == "secret"
    assert (await client.delete("/items/1")).json()["deleted"]


async def test_indexed(session):
    assert (await session[0].put("/items/1")).json()["replaced"]


async def test_returned(base_client):
    client, item = await pair(base_client)
    assert (await client.delete(f"/items/{item}")).json()["deleted"]
