import pytest


@pytest.mark.usefixtures("customer")
def test_registered():
    assert True
