from app.models.user import User
from app.routes.users import create_user


def test_create_user():
    return create_user(User())
