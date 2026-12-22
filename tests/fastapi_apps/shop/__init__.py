from lib.api import BaseApi
from shop import items

app = BaseApi()
app.include_router(items.router)


@app.post("/login")
def login():
    return {"token": "secret"}


@app.get("/health")
def health():
    return {"status": "ok"}
