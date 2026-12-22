import pytest

from shopapi.config import API_PREFIX

pytestmark = pytest.mark.anyio


async def test_read_user(async_client):
    response = await async_client.get(f"{API_PREFIX}/users/7")
    assert response.json() == {"id": 7}


async def test_read_orders(async_client):
    response = await async_client.get(API_PREFIX + "/users/7/orders")
    assert response.json() == []


def test_authorized(auth_client):
    assert auth_client.get("/health").status_code == 200
