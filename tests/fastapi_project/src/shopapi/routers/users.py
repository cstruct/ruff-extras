from fastapi import APIRouter

router = APIRouter(prefix="/users")


@router.post("/login")
def login():
    return {"token": "secret"}


@router.get("/{user_id}")
def read_user(user_id: int):
    return {"id": user_id}


@router.get("/{user_id}/orders")
def read_user_orders(user_id: int):
    return []
