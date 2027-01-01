from fastapi import APIRouter

from app.models.user import User
from app.services.users import UserService

router = APIRouter()


@router.post("/users")
def create_user(payload: User):
    service = UserService()
    return service.create_user(payload)
