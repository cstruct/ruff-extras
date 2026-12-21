from typing import Annotated

from fastapi import APIRouter, Depends

from app import deps
from app.deps import Pagination, get_db, get_settings, get_user, verify_route, verify_router

router = APIRouter(prefix="/items", dependencies=[Depends(verify_router)])

SettingsDep = Annotated[str, Depends(get_settings)]


@router.get("/{item_id}", dependencies=[Depends(verify_route)])
def read_item(item_id: int, settings: SettingsDep, db=Depends(get_db), user=Depends(get_user)):
    return {"id": item_id}


@router.get("")
def list_items(page: Pagination = Depends()):
    return []
