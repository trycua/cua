import pytest
from worker_helpers import TOKEN


@pytest.fixture(autouse=True)
def worker_environment(monkeypatch, tmp_path_factory):
    """Give each test its own worker settings, away from the user's runtime directory."""
    for name in ("OSGYM_ALLOWED_HOSTS", "OSGYM_ALLOWED_IPS", "OSGYM_TASK_ROOTS"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.delenv("OSGYM_WORKER_PORT", raising=False)
    monkeypatch.delenv("OSGYM_WORKER_TOKEN", raising=False)
    monkeypatch.setenv("OSGYM_RUNTIME_DIR", str(tmp_path_factory.mktemp("runtime")))


@pytest.fixture
def server_token(monkeypatch):
    """Configure the in-process server with the token make_client() sends."""
    monkeypatch.setenv("OSGYM_WORKER_TOKEN", TOKEN)
    return TOKEN
