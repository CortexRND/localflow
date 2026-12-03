import os
import secrets
from pathlib import Path

from localflow.config import config_dir


def token_path() -> Path:
    return config_dir() / "api-token"


def read() -> str | None:
    try:
        return token_path().read_text(encoding="utf-8").strip() or None
    except OSError:
        return None


def load() -> str:
    """Read the issued token without rotating it, or return empty if missing."""
    try:
        return token_path().read_text(encoding="utf-8").strip()
    except OSError:
        return ""


def _private_opener(path, flags):
    """Open the token file mode 0600 before anything is written: a new file is
    created private, and an existing (perhaps 0644) one is narrowed first."""
    fd = os.open(path, flags, 0o600)
    if os.name == "posix":
        try:
            os.fchmod(fd, 0o600)
        except OSError:
            pass
    return fd


def load_or_create() -> str:
    token = secrets.token_urlsafe(32)
    path = token_path()
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        with open(path, "w", encoding="utf-8", opener=_private_opener) as handle:
            handle.write(token + "\n")
        try:
            path.chmod(0o600)
        except OSError:
            pass
    except OSError:
        pass
    return token
