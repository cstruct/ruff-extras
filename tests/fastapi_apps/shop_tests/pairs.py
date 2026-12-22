import pytest

from lib.testing import ApiClient
from shop_tests.util import login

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


async def test_looped(base_client):
    for client, item in ((await login(base_client), 1), (base_client, 2)):
        assert (await client.put(f"/items/{item}")).json()["replaced"]
