import httpx
import pytest
from fastapi.testclient import TestClient

from shopapi.main import app

client = TestClient(app)


def test_health():
    assert client.get("/health").json() == {"status": "ok"}


@pytest.mark.parametrize("path", "/health /items".split())
def test_any_path(path):
    assert client.get(path).status_code == 200


class Api:
    def __init__(self, http):
        self.http = http

    def health(self):
        return self.http.get("/health")


def test_wrapped():
    assert Api(client).health().status_code == 200


def test_no_request():
    assert httpx.URL("https://example.com/items").path == "/items"


def test_other_host():
    transport = httpx.MockTransport(lambda request: httpx.Response(200))
    with httpx.Client(transport=transport) as external:
        response = external.get("https://example.com/items")
    assert response.status_code == 200
