"""The thin `cua-cli` wheel: downloads the CLI of its own release, checks the
SHA-256 the wheel carries, and caches it; overrides work offline."""

from __future__ import annotations

import hashlib
import importlib.util
import io
import os
import subprocess
import sys
import tarfile
import threading
import zipfile
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest

SRC = Path(__file__).resolve().parents[1] / "cli" / "src" / "cua_cli" / "__init__.py"


@pytest.fixture()
def cli(monkeypatch, tmp_path):
    """The source cua_cli module (not an installed wheel), with a private cache."""
    spec = importlib.util.spec_from_file_location("cua_cli_src", SRC)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    monkeypatch.setenv(mod.CACHE_ENV, str(tmp_path / "cache"))
    for env in (mod.BINARY_ENV, mod.BASE_ENV):
        monkeypatch.delenv(env, raising=False)
    monkeypatch.setattr(mod, "HERE", tmp_path / "pkg")
    return mod


def archive(dest: Path, key: str, members: dict[str, bytes]) -> Path:
    if key.startswith("windows"):
        path = dest / f"cua-cli-9.9.9-{key}.zip"
        with zipfile.ZipFile(path, "w") as z:
            for name, data in members.items():
                z.writestr(name, data)
    else:
        path = dest / f"cua-cli-9.9.9-{key}.tar.gz"
        with tarfile.open(path, "w:gz") as t:
            for name, data in members.items():
                info = tarfile.TarInfo(name)
                info.size = len(data)
                t.addfile(info, io.BytesIO(data))
    return path


def manifest_for(cli, path: Path, base: str) -> dict:
    data = path.read_bytes()
    return {
        "version": "9.9.9",
        "base_url": base,
        "assets": {cli.platform_key(): {"name": path.name, "size": len(data), "sha256": hashlib.sha256(data).hexdigest()}},
    }


def served(cli, tmp_path, members=None):
    mirror = tmp_path / "mirror"
    mirror.mkdir()
    netgw = "cua-netgw.exe" if os.name == "nt" else "cua-netgw"
    default_members = {cli.EXE: b"#!/bin/sh\necho cua 9.9.9\n", "cua-vz": b"vz", netgw: b"gw"}
    path = archive(mirror, cli.platform_key(), members or default_members)
    return path, manifest_for(cli, path, mirror.as_uri() + "/")


def test_first_use_downloads_verifies_and_caches(cli, tmp_path, capsys):
    path, manifest = served(cli, tmp_path)
    exe = cli.fetch(manifest)
    netgw = "cua-netgw.exe" if os.name == "nt" else "cua-netgw"
    assert exe.read_bytes().startswith(b"#!/bin/sh")
    assert (exe.parent / "cua-vz").read_bytes() == b"vz"
    assert (exe.parent / netgw).read_bytes() == b"gw"
    if os.name != "nt":
        assert os.access(exe, os.X_OK)
        assert os.access(exe.parent / netgw, os.X_OK)
    assert "downloading the cua CLI 9.9.9" in capsys.readouterr().err
    # Second use: no download (the archive can even be gone).
    path.unlink()
    assert cli.fetch(manifest) == exe


def test_a_tampered_archive_is_refused(cli, tmp_path):
    path, manifest = served(cli, tmp_path)
    data = bytearray(path.read_bytes())
    data[-1] ^= 0xFF
    path.write_bytes(bytes(data))
    with pytest.raises(cli.FetchError, match="does not match"):
        cli.fetch(manifest)
    assert not (Path(os.environ[cli.CACHE_ENV]) / "9.9.9" / cli.platform_key() / cli.EXE).exists()


def test_path_entries_are_refused(cli, tmp_path):
    _, manifest = served(cli, tmp_path, {"../evil": b"x", cli.EXE: b"x"})
    with pytest.raises(cli.FetchError, match="unexpected entry"):
        cli.fetch(manifest)
    assert not (tmp_path / "cache" / "9.9.9" / "evil").exists()


def test_a_mirror_overrides_the_release_url(cli, tmp_path, monkeypatch):
    path, manifest = served(cli, tmp_path)
    manifest["base_url"] = "https://invalid.example/never/"
    monkeypatch.setenv(cli.BASE_ENV, path.parent.as_uri())
    assert cli.fetch(manifest, quiet=True).is_file()


def test_an_explicit_binary_wins_and_never_downloads(cli, monkeypatch, tmp_path):
    monkeypatch.setenv(cli.BINARY_ENV, str(tmp_path / "my-cua"))
    monkeypatch.setattr(cli, "fetch", lambda *a, **k: pytest.fail("downloaded"))
    assert cli.binary() == tmp_path / "my-cua"


def test_a_bundled_binary_wins_over_the_manifest(cli, tmp_path, monkeypatch):
    (tmp_path / "pkg" / "bin").mkdir(parents=True)
    (tmp_path / "pkg" / "bin" / cli.EXE).write_bytes(b"x")
    (tmp_path / "pkg" / "_release.json").write_text("{}")
    monkeypatch.setattr(cli, "fetch", lambda *a, **k: pytest.fail("downloaded"))
    assert cli.binary() == tmp_path / "pkg" / "bin" / cli.EXE


def test_unreachable_download_is_a_fetch_error(cli, tmp_path):
    _, manifest = served(cli, tmp_path)
    manifest["base_url"] = (tmp_path / "nowhere").as_uri() + "/"
    with pytest.raises(cli.FetchError, match="cannot download"):
        cli.fetch(manifest, quiet=True)


def test_a_truncated_download_is_a_fetch_error(cli, tmp_path):
    path, manifest = served(cli, tmp_path)
    data = path.read_bytes()

    class Truncates(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            self.wfile.write(b"%x\r\n" % len(data) + data[: len(data) // 2])

        def log_message(self, *args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Truncates)
    threading.Thread(target=server.handle_request, daemon=True).start()
    manifest["base_url"] = f"http://127.0.0.1:{server.server_port}/"
    try:
        with pytest.raises(cli.FetchError):
            cli.fetch(manifest, quiet=True)
    finally:
        server.server_close()


def test_a_mirror_password_is_refused_and_not_printed(cli, tmp_path, monkeypatch):
    _, manifest = served(cli, tmp_path)
    monkeypatch.setenv(cli.BASE_ENV, "https://user:hunter2@mirror.example/cua/")
    with pytest.raises(cli.FetchError) as error:
        cli.fetch(manifest, quiet=True)
    assert "hunter2" not in str(error.value)
    assert cli.BASE_ENV in str(error.value)


@pytest.mark.parametrize(
    "base",
    ["/srv/mirror", "mirror.example/cua", "http://[mirror/cua", "user:hunter2@mirror.example/cua"],
)
def test_a_mirror_that_is_not_a_url_is_a_fetch_error(cli, tmp_path, monkeypatch, base):
    _, manifest = served(cli, tmp_path)
    monkeypatch.setenv(cli.BASE_ENV, base)
    with pytest.raises(cli.FetchError) as error:
        cli.fetch(manifest, quiet=True)
    assert cli.BASE_ENV in str(error.value)
    assert "hunter2" not in str(error.value)


def test_the_copy_another_process_finished_first_is_used(cli, tmp_path, monkeypatch):
    _, manifest = served(cli, tmp_path)
    download = cli._download
    finished = []

    def slow_download(*args):
        download(*args)
        # The other process completes while this one is still working.
        monkeypatch.setattr(cli, "_download", download)
        finished.append(cli.fetch(manifest, quiet=True).stat().st_ino)

    monkeypatch.setattr(cli, "_download", slow_download)
    exe = cli.fetch(manifest, quiet=True)
    assert [exe.stat().st_ino] == finished
    assert [p.name for p in exe.parent.parent.iterdir()] == [exe.parent.name]


def test_an_incomplete_cached_copy_is_replaced(cli, tmp_path):
    _, manifest = served(cli, tmp_path)
    exe = cli.fetch(manifest, quiet=True)
    (exe.parent / cli.VERIFIED).unlink()
    exe.write_bytes(b"broken")
    assert cli.fetch(manifest, quiet=True).read_bytes().startswith(b"#!/bin/sh")


def test_an_unwritable_cache_is_a_fetch_error(cli, tmp_path, monkeypatch):
    _, manifest = served(cli, tmp_path)
    (tmp_path / "file").write_text("")
    monkeypatch.setenv(cli.CACHE_ENV, str(tmp_path / "file" / "cache"))
    with pytest.raises(cli.FetchError, match="cannot write"):
        cli.fetch(manifest, quiet=True)


def set_home(monkeypatch, home: Path) -> None:
    for name in ("HOME", "USERPROFILE"):
        monkeypatch.setenv(name, str(home))


@pytest.mark.parametrize("value", ["~/.cache/my-cua", "~"])
def test_a_tilde_cache_is_in_the_home_directory_and_downloaded_once(cli, tmp_path, monkeypatch, value):
    """A Dockerfile `ENV` or an MCP config passes `~` on unexpanded."""
    path, manifest = served(cli, tmp_path)
    set_home(monkeypatch, tmp_path / "home")
    monkeypatch.setenv(cli.CACHE_ENV, value)
    project, other = tmp_path / "project", tmp_path / "other"
    project.mkdir()
    other.mkdir()
    monkeypatch.chdir(project)
    exe = cli.fetch(manifest, quiet=True)
    assert exe == Path(value.replace("~", str(tmp_path / "home"))) / "9.9.9" / cli.platform_key() / cli.EXE
    path.unlink()  # a second download would fail
    monkeypatch.chdir(other)
    assert cli.fetch(manifest, quiet=True) == exe
    assert [*project.iterdir(), *other.iterdir()] == []


def test_a_cli_in_a_relative_cache_survives_a_change_of_directory(cli, tmp_path, monkeypatch):
    _, manifest = served(cli, tmp_path)
    monkeypatch.setattr(cli, "release", lambda: manifest)
    monkeypatch.setenv(cli.CACHE_ENV, "ci-cache")
    monkeypatch.chdir(tmp_path)
    fetched, found = cli.fetch(quiet=True), cli.installed()
    (tmp_path / "elsewhere").mkdir()
    monkeypatch.chdir(tmp_path / "elsewhere")
    assert fetched == found
    assert fetched.is_absolute() and fetched.is_file()


def test_an_explicit_binary_may_be_relative_or_in_the_home_directory(cli, tmp_path, monkeypatch):
    set_home(monkeypatch, tmp_path)
    monkeypatch.chdir(tmp_path)
    for value in ("~/bin/cua", os.path.join("bin", "cua")):
        monkeypatch.setenv(cli.BINARY_ENV, value)
        assert cli.binary() == cli.installed() == tmp_path / "bin" / "cua"


def test_no_home_directory_is_a_fetch_error(cli, tmp_path, monkeypatch):
    """A container user with no passwd entry and no HOME."""
    _, manifest = served(cli, tmp_path)
    monkeypatch.setattr(cli, "release", lambda: manifest)
    for name in (cli.CACHE_ENV, "XDG_CACHE_HOME", "LOCALAPPDATA"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(os.path, "expanduser", lambda path: path)
    with pytest.raises(cli.FetchError, match=cli.CACHE_ENV):
        cli.binary()
    assert cli.installed() is None


def test_platform_keys_match_the_release_archives(cli):
    sys.path.insert(0, str(SRC.parents[2]))
    try:
        import build_thin_wheel
    finally:
        sys.path.pop(0)
    assert cli.platform_key() in build_thin_wheel.PLATFORMS


@pytest.mark.parametrize("extra", ["?sig=hunter2", "#hunter2"])
def test_a_signed_mirror_url_is_refused_and_not_printed(cli, tmp_path, monkeypatch, extra):
    path, manifest = served(cli, tmp_path)
    monkeypatch.setenv(cli.BASE_ENV, (tmp_path / "nowhere").as_uri() + extra)
    with pytest.raises(cli.FetchError) as error:
        cli.fetch(manifest, quiet=True)
    assert cli.BASE_ENV in str(error.value)
    assert "hunter2" not in str(error.value)


def test_a_mirror_url_that_cannot_be_sent_is_a_fetch_error(cli, tmp_path, monkeypatch):
    _, manifest = served(cli, tmp_path)
    monkeypatch.setenv(cli.BASE_ENV, "http://127.0.0.1:9/\u00fc/")
    with pytest.raises(cli.FetchError, match="cannot download"):
        cli.fetch(manifest, quiet=True)


def test_an_unreadable_cached_copy_is_a_fetch_error(cli, tmp_path, monkeypatch):
    _, manifest = served(cli, tmp_path)
    cli.fetch(manifest, quiet=True)

    def denied(*_args):
        raise PermissionError(13, "Permission denied")

    monkeypatch.setattr(cli, "_verified", denied)
    with pytest.raises(cli.FetchError, match="cannot read"):
        cli.fetch(manifest, quiet=True)


def test_installed_never_downloads(cli, tmp_path, monkeypatch):
    _, manifest = served(cli, tmp_path)
    monkeypatch.setattr(cli, "release", lambda: manifest)
    download = cli._download
    monkeypatch.setattr(cli, "_download", lambda *a: pytest.fail("downloaded"))
    assert cli.installed() is None
    monkeypatch.setattr(cli, "_download", download)
    exe = cli.fetch(quiet=True)
    monkeypatch.setattr(cli, "_download", lambda *a: pytest.fail("downloaded"))
    assert cli.installed() == exe
    monkeypatch.setenv(cli.BINARY_ENV, str(tmp_path / "mine"))
    assert cli.installed() == tmp_path / "mine"


@pytest.mark.parametrize("command", ["fetch", "path"])
def test_the_module_command_fails_when_there_is_no_cli(tmp_path, command):
    """A Docker build that runs `python -m cua_cli fetch` must not pass without one."""
    env = {**os.environ, "PYTHONPATH": str(SRC.parents[1]), "PYTHONDONTWRITEBYTECODE": "1"}
    env["CUA_CLI_BINARY"] = str(tmp_path / "missing")
    out = subprocess.run(
        [sys.executable, "-m", "cua_cli", command], env=env, cwd=tmp_path, capture_output=True, text=True, timeout=60
    )
    assert out.returncode == 1
    assert out.stdout == "" and "missing" in out.stderr
