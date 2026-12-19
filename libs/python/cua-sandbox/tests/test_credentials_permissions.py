"""Regression tests: a failing chmod(2) must not leave a credential readable.

Both credential writers created their file with the process umask and only
then tried ``chmod(0o600)`` inside ``except OSError: pass``. On a ``$CUA_HOME``
that cannot apply the mode (root-squashed NFS, CIFS/SMB, a FUSE or container
volume, a file owned by another user) the API key in
``$CUA_HOME/credentials`` and the spacesd token in
``$CUA_HOME/sandboxes/<name>.json`` stayed at the umask default, where another
local principal could read and use them.

The writers must fail closed: remove what they wrote and raise. The success
path keeps writing the same content with the same owner-only mode.
"""

from __future__ import annotations

import errno
import os
import stat

import pytest

from cua_sandbox import _auth, _config, sandbox_state
from cua_sandbox.runtime import native

SECRET = "sk-cua-regression-key"
TOKEN = "spacesd-regression-token"


@pytest.fixture(autouse=True)
def _isolated_cua_home(tmp_path, monkeypatch):
    """Keep every case off the real ~/.cua and off an ambient CUA_API_KEY."""
    monkeypatch.setenv("CUA_HOME", str(tmp_path))
    monkeypatch.delenv("CUA_API_KEY", raising=False)
    monkeypatch.setattr(_config._global_config, "api_key", None)


class _ChmodFails:
    """Turn ``os.chmod`` into EPERM for one path, like a chmod-less CUA_HOME."""

    def __init__(self, suffix: str) -> None:
        self._suffix = suffix
        self._real_chmod = os.chmod
        self.calls = 0

    def __enter__(self) -> "_ChmodFails":
        def failing_chmod(path, mode, *args, **kwargs):
            if os.fspath(path).endswith(self._suffix):
                self.calls += 1
                raise OSError(errno.EPERM, "Operation not permitted", os.fspath(path))
            return self._real_chmod(path, mode, *args, **kwargs)

        os.chmod = failing_chmod
        return self

    def __exit__(self, *exc_info) -> None:
        os.chmod = self._real_chmod


def _save_sandbox_state(name: str = "sbx1") -> None:
    sandbox_state.save(
        name,
        runtime_type="container",
        image={"registry": "ghcr.io/trycua/linux:24.04"},
        host="127.0.0.1",
        api_port=3211,
    )


def test_save_credentials_fails_closed_when_chmod_fails(tmp_path):
    with _ChmodFails("credentials") as fault:
        with pytest.raises(OSError) as raised:
            _auth._save_credentials(api_key=SECRET)

    assert fault.calls == 1
    assert raised.value.errno == errno.EPERM
    # What could not be protected must not survive the failure.
    assert not (tmp_path / "credentials").exists()
    assert _config.get_api_key() is None


def test_login_reports_the_failure_instead_of_success(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(_auth.webbrowser, "open", lambda url: True)
    monkeypatch.setattr("builtins.input", lambda prompt="": SECRET)

    with _ChmodFails("credentials"):
        with pytest.raises(OSError):
            _auth.login()

    assert "Credentials saved" not in capsys.readouterr().out
    assert not (tmp_path / "credentials").exists()
    assert _config.get_api_key() is None


def test_remember_token_fails_closed_when_chmod_fails(tmp_path):
    _save_sandbox_state()
    state_path = tmp_path / "sandboxes" / "sbx1.json"
    assert state_path.exists()

    with _ChmodFails("sbx1.json") as fault:
        with pytest.raises(OSError) as raised:
            native._remember_token("sbx1", TOKEN)

    assert fault.calls == 1
    assert raised.value.errno == errno.EPERM
    assert not state_path.exists()


def test_success_path_keeps_the_api_key_owner_only(tmp_path):
    _auth._save_credentials(api_key=SECRET)

    credentials = tmp_path / "credentials"
    assert stat.S_IMODE(credentials.stat().st_mode) == 0o600
    assert credentials.read_text() == f"api_key={SECRET}\n"
    assert _config.get_api_key() == SECRET


def test_success_path_keeps_the_token_owner_only(tmp_path):
    _save_sandbox_state()
    native._remember_token("sbx1", TOKEN)

    state_path = tmp_path / "sandboxes" / "sbx1.json"
    assert stat.S_IMODE(state_path.stat().st_mode) == 0o600
    assert sandbox_state.load("sbx1")["env_token"] == TOKEN
