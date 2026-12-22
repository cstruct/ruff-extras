from store.service import service


def summarize(key):
    return service.read(key)
