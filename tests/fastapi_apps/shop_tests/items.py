import pytest
from fastapi import FastAPI

from lib.testing import ApiClient
from shop.rates import fetch_rates
from shop_tests.util import item_url, login

pytestmark = pytest.mark.anyio


async def test_read_item(client):
    assert (await client.get(item_url(1))).json() == {"id": 1, "shop": True}


async def test_patch_item(client):
    response = await client.with_token("other").patch("/items/1")
    assert response.json()["patched"]


async def test_sessions(base_client):
    owner = await login(base_client)
    for session in (owner, base_client):
        assert (await session.get("/health")).status_code == 200


async def test_local_app():
    app = FastAPI()

    @app.get("/items/{item_id}")
    def read_item(item_id: int):
        return {"id": item_id, "local": True}

    async with ApiClient(app) as client:
        assert (await client.get("/items/1")).json()["local"]


def test_rates():
    assert fetch_rates.__name__ == "fetch_rates"
