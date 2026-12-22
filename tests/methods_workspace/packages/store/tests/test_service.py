from store.service import Fields, Handler, Plugin, Service, service


def test_read():
    assert service.read("missing") is None


def test_read_twice():
    assert service.read_twice("missing") == [None, None]


def test_write():
    service.write("key", 1)


def test_write_again():
    service.write_again("key", 2)


def test_size():
    assert service.size == 0


def test_created():
    assert Service().name == "service"


def test_patched(monkeypatch):
    monkeypatch.setattr(service, "describe", lambda: "patched")
    assert service.name == "service"


def test_named(name="describe"):
    assert getattr(service, name)() == "SERVICE"


def test_plugin():
    assert Plugin() is not None


def test_handler():
    assert Handler() is not None


def test_fields():
    assert Fields().call("first") == "first"
