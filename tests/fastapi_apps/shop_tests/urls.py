import pytest
from pytest_lazy_fixtures import lf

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


def price_url():
    return "/items/1/price"


async def fetch(client, url):
    return await client.get(url)


async def fetch_first(client, url):
    return (await fetch(client, url)).json()


async def test_conditional(base_client, cheap=True):
    path = "/items/1/price" if cheap else "/items/1/stock"
    assert (await base_client.get(path)).status_code == 200


async def test_helper_url(base_client):
    assert await fetch_first(base_client, TAGS) == []


@pytest.mark.parametrize(("method", "url"), [("get", TAGS), ("get", price_url())])
async def test_parametrized_constants(base_client, method, url):
    send = {"get": base_client.get, "head": base_client.head}
    assert (await send[method](url)).status_code == 200


@pytest.mark.parametrize("client", [None, 1])
def test_not_a_fixture(client):
    assert str(client) in ("None", "1")


@pytest.mark.parametrize("session", [lf("base_client")])
async def test_lazy_fixture(session):
    assert (await session.get("/items/1/stock")).json() == 2


def built(*segments):
    return "/".join(["", *segments])


async def test_asserted_start(base_client):
    path = built("items", "1", "price")
    assert path.startswith("/items/1/pr")
    assert (await base_client.get(path)).json() == 1


async def test_asserted_equal(base_client):
    path = built("items", "1", "stock")
    assert path == "/items/1/stock"
    assert (await base_client.get(path)).json() == 2
