import pytest

pytestmark = pytest.mark.anyio


async def test_read_item(client):
    assert (await client.get("/items/1")).json() == {"id": 1, "admin": True}


@pytest.mark.parametrize("method", ["get", "head"])
async def test_methods(client, method):
    send = {"get": client.get, "head": client.head}
    assert (await send[method]("/health")).status_code in (200, 405)
