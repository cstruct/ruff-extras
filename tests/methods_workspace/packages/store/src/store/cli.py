from store.service import service

VERSION = "1"


def version():
    return VERSION


def unused():
    return 2


if __name__ == "__main__":
    result = service.read("key")
    print(result)
