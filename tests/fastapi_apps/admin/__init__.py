from lib.api import BaseApi

app = BaseApi()


@app.get("/items/{item_id}")
def read_item(item_id: int):
    return {"id": item_id, "admin": True}


@app.get("/health")
def health():
    return {"status": "ok"}
