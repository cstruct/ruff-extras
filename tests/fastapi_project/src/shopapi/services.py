ITEMS = {1: "hammer", 2: "nails"}


def find_item(item_id):
    return ITEMS.get(item_id)


def item_names():
    return sorted(ITEMS.values())
