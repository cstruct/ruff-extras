from fastapi import Depends


def get_db():
    return "db"


def get_token():
    return "token"


def get_user(token=Depends(get_token)):
    return token


def verify_route():
    return "route"


def verify_router():
    return "router"


def verify_include():
    return "include"


def verify_app():
    return "app"


def get_settings():
    return "settings"


class Pagination:
    def __init__(self, limit: int = 10):
        self.limit = limit
