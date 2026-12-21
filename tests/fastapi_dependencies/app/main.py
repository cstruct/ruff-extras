from fastapi import Depends, FastAPI

from app import items, other
from app.deps import verify_app, verify_include

app = FastAPI(dependencies=[Depends(verify_app)])
app.include_router(items.router, dependencies=[Depends(verify_include)])
app.include_router(other.router)
