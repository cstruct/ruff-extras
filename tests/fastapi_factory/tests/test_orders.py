import unittest

from api_client import ApiClient

from app.factory import create_app


def fetch(http: ApiClient, order_id):
    return http.get("/v1/api/orders/{}".format(order_id))


def test_read(client):
    assert client.get("/v1/api/orders/5").json() == {"id": 5}


def test_named(client, app):
    url = app.url_path_for("order-detail", order_id=5)
    assert client.get(app.url_path_for("order-detail", order_id=5)).json() == {"id": 5}
    assert url == "/v1/api/orders/5"


def test_typed(client):
    assert fetch(client, 5).status_code == 200


def test_custom_method(client):
    assert client.create_order().json() == {"id": 1}


def test_unknown_route(client):
    assert client.get("/v1/api/users/5").status_code == 404


class TestUnittest(unittest.TestCase):
    def setUp(self):
        self.client = ApiClient(create_app())

    def test_read(self):
        self.assertEqual(self.client.get("/v1/api/orders/5").status_code, 200)
