from fastapi import APIRouter

router = APIRouter()


@router.get("/{order_id}", name="order-detail")
def read_order(order_id: int):
    return {"id": order_id}


@router.post("/")
def create_order():
    return {"id": 1}
