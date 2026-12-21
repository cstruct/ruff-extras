def add_item(client, name):
    return client.post("/items", params={"name": name})
