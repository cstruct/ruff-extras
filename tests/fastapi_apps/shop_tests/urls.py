import pytest

pytestmark = pytest.mark.anyio

TAGS = "/items/1/tags"


async def test_comprehension(base_client):
    responses = [await client.get(TAGS) for client in (base_client, base_client)]
    assert [response.json() for response in responses] == [[], []]


async def test_constant_in_list(base_client):
    for path in (TAGS, "/items/1/price"):
        assert (await base_client.get(path)).status_code == 200
    path = "/items/1/stock"
    assert (await base_client.get(path)).json() == 2


async def test_indexed_list(base_client):
    paths = ["/items/1/price", "/items/1/stock"]
    for path in paths:
        assert (await base_client.get(path)).status_code == 200
    assert (await base_client.get(paths[0])).json() == 1
    assert len(paths) == 2
