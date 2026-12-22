from fastapi import APIRouter

router = APIRouter(prefix="/other")


@router.get("")
def other():
    return {}


def ping():
    return {"ping": "pong"}


router.add_api_route("/ping", ping)
