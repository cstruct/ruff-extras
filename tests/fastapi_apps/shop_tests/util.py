from typing import cast

from lib.testing import ApiClient


async def login(client: ApiClient) -> ApiClient:
    token = (await client.post("/login")).json()["token"]
    client = client.with_token(token)
    return cast(ApiClient, client)


def item_url(item_id):
    return f"/items/{item_id}"
