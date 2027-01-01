from logging import getLogger


def validate_email(email: str):
    logger = getLogger(__name__)
    logger.info("validating email")
    return "@" in email
