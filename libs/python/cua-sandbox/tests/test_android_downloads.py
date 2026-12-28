"""The host tools of the Android runtime are pinned, and nothing of them is
unpacked or run before its digest matched the pin."""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import re
import stat
import subprocess
import urllib.request
import zipfile
from pathlib import Path

import pytest
from cua_sandbox.runtime import android_emulator as android
from cua_sandbox.runtime._twa_manifest import BUBBLEWRAP_VERSION


def _zip(files: dict[str, str]) -> bytes:
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as archive:
        for name, text in files.items():
            archive.writestr(name, text)
    return out.getvalue()


TOOLS = _zip({"cmdline-tools/bin/sdkmanager": "#!/bin/sh\n", "cmdline-tools/lib/a.jar": "jar"})


@pytest.fixture
def host(tmp_path, monkeypatch):
    """A Linux host without an SDK, whose network serves ``host.payload``."""

    class Host:
        sdk = tmp_path / "sdk"
        latest = sdk / "cmdline-tools" / "latest"
        payload = TOOLS
        urls: list[str] = []
        commands: list[list[str]] = []

        def pin(self, payload: bytes) -> None:
            self.payload = payload
            digest = hashlib.sha256(payload).hexdigest()
            monkeypatch.setitem(android._CMDLINE_TOOLS, "linux", ("linux", digest))

    host = Host()
    host.urls, host.commands = [], []

    def retrieve(url, path):
        host.urls.append(url)
        Path(path).write_bytes(host.payload)

    def run(argv, **kwargs):
        host.commands.append([str(arg) for arg in argv])
        return subprocess.CompletedProcess(argv, 0, "", "")

    monkeypatch.setattr(urllib.request, "urlretrieve", retrieve)
    monkeypatch.setattr(android, "_sdk_path", lambda: host.sdk)
    monkeypatch.setattr(android, "_java_env", dict)
    monkeypatch.setattr(android._plat, "system", lambda: "Linux")
    monkeypatch.setattr(android.subprocess, "run", run)
    return host


# -- the command-line tools ----------------------------------------------------


def test_every_platform_has_its_own_digest():
    assert set(android._CMDLINE_TOOLS) == {"darwin", "linux", "windows"}
    parts, digests = zip(*android._CMDLINE_TOOLS.values())
    assert set(parts) == {"mac", "linux", "win"}
    assert all(re.fullmatch(r"[0-9a-f]{64}", digest) for digest in digests)
    assert len(set(digests)) == 3
    assert re.fullmatch(r"[0-9a-f]{64}", android._BUBBLEWRAP_GRADLE_SHA256)


def test_the_pinned_tools_are_installed(host):
    host.pin(TOOLS)
    assert android._ensure_sdk() == host.sdk
    assert host.urls == [
        "https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip"
    ]
    assert (host.latest / "lib/a.jar").read_text() == "jar"
    if os.name == "posix":
        assert stat.S_IMODE((host.latest / "bin/sdkmanager").stat().st_mode) == 0o755
    assert {command[0] for command in host.commands} == {str(host.latest / "bin/sdkmanager")}
    # Nothing else is left: no archive, no staging directory.
    assert os.listdir(host.sdk) == ["cmdline-tools"]
    assert os.listdir(host.sdk / "cmdline-tools") == ["latest"]

    android._ensure_sdk()
    assert len(host.urls) == 1


def test_tools_with_another_digest_are_not_unpacked(host, monkeypatch):
    monkeypatch.setattr(android, "_extract_zip", lambda *a: pytest.fail("unpacked"))
    with pytest.raises(RuntimeError, match="does not match the pinned release"):
        android._ensure_sdk()  # the real pin
    assert host.commands == []
    assert os.listdir(host.sdk) == []


@pytest.mark.parametrize("system", ["FreeBSD", ""])
def test_an_unpinned_platform_is_refused(host, monkeypatch, system):
    monkeypatch.setattr(android._plat, "system", lambda: system)
    with pytest.raises(RuntimeError, match="not supported"):
        android._ensure_sdk()
    assert host.urls == host.commands == []


def test_an_interrupted_unpack_leaves_nothing(host, monkeypatch):
    def interrupted(archive, dest):
        (dest / "cmdline-tools" / "bin").mkdir(parents=True)
        (dest / "cmdline-tools" / "bin" / "sdkmanager").write_text("half")
        raise KeyboardInterrupt

    host.pin(TOOLS)
    monkeypatch.setattr(android, "_extract_zip", interrupted)
    with pytest.raises(KeyboardInterrupt):
        android._ensure_sdk()
    assert os.listdir(host.sdk) == []


def test_an_archive_without_sdkmanager_is_not_installed(host):
    host.pin(_zip({"cmdline-tools/lib/a.jar": "jar"}))
    with pytest.raises(RuntimeError, match="sdkmanager not found"):
        android._ensure_sdk()
    assert os.listdir(host.sdk) == []


def test_an_unfinished_install_is_replaced(host):
    host.pin(TOOLS)
    (host.latest / "lib").mkdir(parents=True)
    (host.latest / "lib" / "stale.jar").write_text("stale")
    android._ensure_sdk()
    assert os.listdir(host.latest / "lib") == ["a.jar"]
    assert os.listdir(host.sdk) == ["cmdline-tools"]


# -- unpacking -----------------------------------------------------------------


@pytest.mark.parametrize(
    "name",
    [
        "../evil",
        "a/../../evil",
        "/evil",
        "..\\evil",
        "a\\..\\..\\evil",
        "\\evil",
        "C:/evil",
        "C:evil",
        "//host/share/evil",
        "..",
        "ok\0/../evil",
    ],
)
def test_a_member_that_leaves_the_directory_is_refused(tmp_path, name):
    # zipfile cleans names up when it writes them, so put the name in afterwards.
    placeholder = "x" * len(name)
    data = _zip({"good": "good", placeholder: "evil"})
    archive = tmp_path / "a.zip"
    archive.write_bytes(data.replace(placeholder.encode(), name.encode()))
    with pytest.raises(RuntimeError, match="unsafe member"):
        android._extract_zip(archive, tmp_path / "in" / "dest")
    assert os.listdir(tmp_path) == ["a.zip"]


def test_a_link_is_refused(tmp_path):
    archive = tmp_path / "a.zip"
    link = zipfile.ZipInfo("link")
    link.external_attr = (stat.S_IFLNK | 0o777) << 16
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr(link, "/etc")
    with pytest.raises(RuntimeError, match="unsafe member 'link'"):
        android._extract_zip(archive, tmp_path / "dest")
    assert not (tmp_path / "dest").exists()


# -- publishing ----------------------------------------------------------------


def test_a_directory_another_process_finished_is_kept(tmp_path):
    staged, dest = tmp_path / "staged", tmp_path / "dest"
    for directory, text in ((staged, "mine"), (dest, "theirs")):
        directory.mkdir()
        (directory / "marker").write_text(text)
    android._publish_dir(staged, dest, Path("marker"))
    assert (dest / "marker").read_text() == "theirs"


def test_a_failed_publish_is_an_error(tmp_path):
    with pytest.raises(FileNotFoundError):
        android._publish_dir(tmp_path / "missing", tmp_path / "dest", Path("marker"))


# -- bubblewrap ----------------------------------------------------------------


def _lock() -> dict:
    return json.loads((android._BUBBLEWRAP_LOCK_DIR / "package-lock.json").read_text())


def test_the_lock_has_a_digest_for_every_package():
    manifest = json.loads((android._BUBBLEWRAP_LOCK_DIR / "package.json").read_text())
    pins = {f"@bubblewrap/{name}": BUBBLEWRAP_VERSION for name in ("cli", "core")}
    packages = _lock()["packages"]
    assert manifest["dependencies"] == packages.pop("")["dependencies"] == pins
    for name in pins:
        assert packages[f"node_modules/{name}"]["version"] == BUBBLEWRAP_VERSION
    for path, package in packages.items():
        assert package["resolved"].startswith("https://registry.npmjs.org/"), path
        algorithm, _, digest = package["integrity"].partition("-")
        assert algorithm == "sha512" and len(base64.b64decode(digest)) == 64, path


@pytest.fixture
def npm(tmp_path, monkeypatch):
    """A stand-in for ``npm ci`` that installs what ``npm.*`` says."""

    class Npm:
        home = tmp_path / "home"
        version = BUBBLEWRAP_VERSION
        gradle = "gradle-8.11.1-bin.zip"
        returncode = 0
        calls: list[list[str]] = []

    npm = Npm()
    npm.calls = []

    def run(argv, **kwargs):
        npm.calls.append(argv)
        assert argv[:2] == ["npm", "ci"] and "--ignore-scripts" in argv
        root = Path(argv[argv.index("--prefix") + 1])
        for name in ("package.json", "package-lock.json"):
            pinned = android._BUBBLEWRAP_LOCK_DIR / name
            assert (root / name).read_bytes() == pinned.read_bytes()
        modules = root / "node_modules"
        wrapper = modules / "@bubblewrap/core/template_project/gradle/wrapper"
        wrapper.mkdir(parents=True)
        (wrapper / "gradle-wrapper.properties").write_text(
            f"distributionUrl=https\\://services.gradle.org/distributions/{npm.gradle}\n"
        )
        for package in ("cli", "core"):
            (modules / "@bubblewrap" / package).mkdir(exist_ok=True)
            (modules / "@bubblewrap" / package / "package.json").write_text(
                json.dumps({"version": npm.version})
            )
        (modules / ".bin").mkdir()
        (modules / ".bin/bubblewrap").write_text("")
        return subprocess.CompletedProcess(argv, npm.returncode, "", "EINTEGRITY")

    monkeypatch.setattr(android, "cua_home", lambda: npm.home)
    monkeypatch.setattr(android._plat, "system", lambda: "Linux")
    monkeypatch.setattr(android.subprocess, "run", run)
    return npm


def test_bubblewrap_is_installed_once_from_the_lock(npm):
    # An install of an earlier version of cua, which had no lock.
    old = npm.home / "bubblewrap" / BUBBLEWRAP_VERSION / "node_modules/.bin"
    old.mkdir(parents=True)
    (old / "bubblewrap").write_text("unchecked")

    binary = android._bubblewrap_bin("npm", {})
    assert binary.exists() and old not in binary.parents
    properties = binary.parent.parent / (
        "@bubblewrap/core/template_project/gradle/wrapper/gradle-wrapper.properties"
    )
    pin = f"distributionSha256Sum={android._BUBBLEWRAP_GRADLE_SHA256}"
    assert properties.read_text().splitlines()[-1] == pin

    assert android._bubblewrap_bin("npm", {}) == binary
    assert len(npm.calls) == 1
    assert len(os.listdir(npm.home / "bubblewrap")) == 2


def test_another_pin_is_another_install(npm, monkeypatch):
    first = android._bubblewrap_bin("npm", {})
    monkeypatch.setattr(android, "_BUBBLEWRAP_GRADLE_SHA256", "0" * 64)
    assert android._bubblewrap_bin("npm", {}) != first


@pytest.mark.parametrize(
    ("change", "message"),
    [
        ({"returncode": 1}, "EINTEGRITY"),
        ({"version": "9.9.9"}, "expected 1.28.1"),
        ({"gradle": "gradle-9.0-bin.zip"}, "does not use the pinned gradle"),
    ],
)
def test_a_bad_bubblewrap_install_is_not_kept(npm, change, message):
    for name, value in change.items():
        setattr(npm, name, value)
    with pytest.raises(RuntimeError, match=message):
        android._bubblewrap_bin("npm", {})
    assert os.listdir(npm.home / "bubblewrap") == []
