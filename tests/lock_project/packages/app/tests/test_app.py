from app.dates import use_dates
from app.images import use_images
from app.plain import plain
from app.toolkit import use_toolkit


def test_toolkit():
    assert use_toolkit is not None


def test_dates():
    assert use_dates is not None


def test_images():
    assert use_images is not None


def test_plain():
    assert plain() == 1
