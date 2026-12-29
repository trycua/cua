"""API keys and passwords stay out of other users' reach and out of logs."""

from __future__ import annotations

import os
import stat

import pytest
from cua_sandbox import _auth, _config
from cua_sandbox.runtime.base import RuntimeInfo

posix_only = pytest.mark.skipif(os.name != "posix", reason="POSIX file modes")


@pytest.fixture
def cua_dir(tmp_path, monkeypatch):
    monkeypatch.setattr(_auth, "_cua_dir", lambda: tmp_path / "cua")
    return tmp_path / "cua"


@posix_only
def test_the_key_is_never_in_a_file_others_can_read(cua_dir, monkeypatch):
    modes = []
    write = _auth.Path.write_text

    def write_text(path, *args, **kwargs):
        result = write(path, *args, **kwargs)
        modes.append(stat.S_IMODE(path.stat().st_mode))
        return result

    monkeypatch.setattr(_auth.Path, "write_text", write_text)
    old = os.umask(0o022)
    try:
        _auth._save_credentials(api_key="sk-secret")
    finally:
        os.umask(old)

    assert modes == [0o600]
    credentials = cua_dir / "credentials"
    assert credentials.read_text() == "api_key=sk-secret\n"
    assert stat.S_IMODE(credentials.stat().st_mode) == 0o600


@posix_only
def test_a_link_in_place_of_the_file_is_replaced_not_followed(cua_dir, tmp_path):
    elsewhere = tmp_path / "elsewhere"
    elsewhere.write_text("untouched")
    cua_dir.mkdir()
    (cua_dir / "credentials").symlink_to(elsewhere)

    _auth._save_credentials(api_key="sk-secret")

    assert elsewhere.read_text() == "untouched"
    assert (cua_dir / "credentials").read_text() == "api_key=sk-secret\n"


def test_secrets_are_not_in_the_repr():
    assert "s3cret" not in repr(_config._Config(api_key="s3cret"))
    info = RuntimeInfo(
        host="127.0.0.1",
        api_port=1,
        api_key="s3cret",
        ssh_password="s3cret",
        vnc_password="s3cret",
        env_token="s3cret",
    )
    assert "s3cret" not in repr(info)
    assert "127.0.0.1" in repr(info)
