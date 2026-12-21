def test_read(client):
    assert client.get("/items/1").status_code == 200


def test_list(client):
    assert client.get("/items").status_code == 200


def test_other(client):
    assert client.get("/other").status_code == 200


def test_ping(client):
    assert client.get("/other/ping").json() == {"ping": "pong"}


def test_missing(client):
    assert client.get("/missing").status_code == 404


def test_no_request(client):
    assert client.headers["user-agent"] == "testclient"
