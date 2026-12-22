import pytest

pytestmark = pytest.mark.anyio


async def test_kept(session):
    sessions = [session]
    assert sessions[0][1] == "secret"
