from fastapi import APIRouter

router = APIRouter(prefix="/items")


@router.get("/{item_id}")
def read_item(item_id: int):
    return {"id": item_id, "shop": True}


@router.patch("/{item_id}")
def patch_item(item_id: int):
    return {"id": item_id, "patched": True}


@router.delete("/{item_id}")
def delete_item(item_id: int):
    return {"id": item_id, "deleted": True}


@router.put("/{item_id}")
def put_item(item_id: int):
    return {"id": item_id, "replaced": True}


@router.get("/{item_id}/tags")
def read_tags(item_id: int):
    return []


@router.get("/{item_id}/price")
def read_price(item_id: int):
    return 1


@router.get("/{item_id}/stock")
def read_stock(item_id: int):
    return 2
