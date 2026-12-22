from fastapi import APIRouter, HTTPException

from shopapi import services

router = APIRouter(prefix="/items")


@router.get("")
def list_items():
    return services.item_names()


@router.get("/{item_id}")
def read_item(item_id: int):
    item = services.find_item(item_id)
    if item is None:
        raise HTTPException(status_code=404)
    return {"id": item_id, "name": item}


@router.post("", status_code=201)
def create_item(name: str):
    return {"name": name}


@router.delete("/{item_id}", status_code=204)
def delete_item(item_id: int):
    return None
