import logging

from store.backend import lookup, save
from store.decorators import logged, registered, retried


class Reads:
    def read(self, key):
        return lookup(key)

    def read_twice(self, key):
        return [self.read(key), self.read(key)]


class Writes:
    @logged
    def write(self, key, value):
        save(key, value)

    @retried(2)
    def write_again(self, key, value):
        save(key, value)

    @property
    def size(self):
        return 0


class Service(Reads, Writes):
    def __init__(self):
        self.name = "service"

    def describe(self):
        return self.name.upper()


class Plugin:
    @registered
    def run(self):
        return "ran"

    def stop(self):
        return "stopped"


class Handler(logging.Handler):
    def emit(self, record):
        return None

    def flush_all(self):
        return None


class Fields:
    start = 1

    def call(self, name):
        return getattr(self, name)()

    def first(self):
        return "first"


service = Service()
