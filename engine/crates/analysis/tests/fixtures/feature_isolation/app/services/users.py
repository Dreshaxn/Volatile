from app.models.user import User
from app.repositories.users import UserRepository
from app.services.email import validate_email


class UserService:
    def create_user(self, payload: User):
        validate_email(payload.email)
        repository = UserRepository()
        return repository.save(payload)

    def delete_user(self, user_id: int):
        return user_id
