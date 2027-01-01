from app.models.post import Post
from app.routes.posts import create_post


def test_create_post():
    return create_post(Post())
