import pytest

from lib.testing import ApiClient
from shop import app
from shop_tests.util import login


@pytest.fixture
def anyio_backend():
    return "asyncio"


@pytest.fixture
async def base_client():
    async with ApiClient(app) as client:
        yield client


@pytest.fixture(name="client")
async def signed_in(base_client: ApiClient) -> ApiClient:
    return await login(base_client)


@pytest.fixture
async def session(base_client: ApiClient) -> tuple[ApiClient, str]:
    return base_client, "secret"
