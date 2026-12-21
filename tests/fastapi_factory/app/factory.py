from fastapi import APIRouter, FastAPI

from app import orders
from app.settings import settings

api = APIRouter(prefix="/api")
api.include_router(orders.router, prefix="/orders")


def create_app():
    app = FastAPI()
    app.include_router(api, prefix=settings.root)
    return app
