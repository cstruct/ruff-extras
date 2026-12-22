from helpers import add_item


def test_list_items(client):
    assert client.get("/items").json() == ["hammer", "nails"]


def test_read_item(client):
    response = client.get("/items/1")
    assert response.json()["name"] == "hammer"


def test_missing_item(client):
    item_id = 99
    assert client.get(f"/items/{item_id}").status_code == 404


def test_create_item(client):
    assert add_item(client, "saw").status_code == 201


class TestDelete:
    def test_delete_item(self, client):
        url = "/items/2"
        assert client.request("DELETE", url).status_code == 204
