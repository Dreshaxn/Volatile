from fastapi import APIRouter

from app.models.post import Post
from app.services.posts import PostService

router = APIRouter()


@router.post("/posts")
def create_post(payload: Post):
    service = PostService()
    return service.create_post(payload)
