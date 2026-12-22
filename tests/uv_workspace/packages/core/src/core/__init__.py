import logging

from .math import add, multiply

__all__ = ["add", "multiply"]

logging.getLogger(__name__).addHandler(logging.NullHandler())
