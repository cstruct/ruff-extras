from fastapi import FastAPI

from shopapi.config import API_PREFIX
from shopapi.routers import items, users

app = FastAPI()
app.include_router(items.router)
app.include_router(users.router, prefix=API_PREFIX)


@app.get("/health")
def health():
    return {"status": "ok"}


@app.middleware("http")
async def add_header(request, call_next):
    response = await call_next(request)
    response.headers["x-shop"] = "1"
    return response
