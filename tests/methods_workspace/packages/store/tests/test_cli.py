def test_version():
    from store import cli as tool

    assert tool.version() == "1"


def test_whole():
    from store import cli

    assert vars(cli)["VERSION"] == "1"
