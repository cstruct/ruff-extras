DATA = {}


def lookup(key):
    return DATA.get(key)


def save(key, value):
    DATA[key] = value
