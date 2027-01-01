from sqlalchemy.orm import Session

from app.models.user import User


class UserRepository:
    def save(self, user: User, session: Session = None):
        return user
