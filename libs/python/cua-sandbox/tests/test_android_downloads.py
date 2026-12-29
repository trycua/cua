"""The host tools of the Android runtime are pinned, and nothing of them is
unpacked or run before its digest matched the pin."""

from __future__ import annotations

import base64
import functools
import hashlib
import http.server
import io
import json
import os
import re
import shutil
import stat
import subprocess
import tarfile
import threading
import zipfile
from pathlib import Path

import pytest
from cua_sandbox._atomic import publish_dir
from cua_sandbox.builder import windows_unattend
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

    monkeypatch.setattr(windows_unattend, "_retrieve", retrieve)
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
    publish_dir(staged, dest, Path("marker"))
    assert (dest / "marker").read_text() == "theirs"


def test_a_failed_publish_is_an_error(tmp_path):
    with pytest.raises(FileNotFoundError):
        publish_dir(tmp_path / "missing", tmp_path / "dest", Path("marker"))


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


def test_the_lock_has_no_vulnerable_archive_or_image_parser():
    found = {}
    for path, package in _lock()["packages"].items():
        name = path.rpartition("node_modules/")[2]
        if name in ("tar", "extract-zip", "file-type"):
            version = tuple(int(part) for part in package["version"].split("."))
            found.setdefault(name, []).append((package.get("name", name), version))
    # Every release of extract-zip itself is affected.
    assert [name for name, _ in found["extract-zip"]] == ["@electron-internal/extract-zip"]
    assert all(version >= (8, 0, 2) for _, version in found["tar"])
    assert all(version >= (21, 3, 1) for _, version in found["file-type"])


def _unedited_sources() -> dict[str, str]:
    sources: dict[str, str] = {}
    for file, old, _ in android._BUBBLEWRAP_EDITS:
        sources[file] = sources.get(file, "") + old + "\n"
    return sources


@pytest.fixture
def npm(tmp_path, monkeypatch):
    """A stand-in for ``npm ci`` that installs what ``npm.*`` says."""

    class Npm:
        home = tmp_path / "home"
        version = BUBBLEWRAP_VERSION
        gradle = "gradle-8.11.1-bin.zip"
        returncode = 0
        sources: dict[str, str] = {}
        calls: list[list[str]] = []

    npm = Npm()
    npm.calls = []
    npm.sources = _unedited_sources()

    def run(argv, **kwargs):
        npm.calls.append(argv)
        assert argv[:2] == ["npm", "ci"]
        assert {"--ignore-scripts", "--engine-strict"} <= set(argv)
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
        for file, code in npm.sources.items():
            (modules / file).parent.mkdir(parents=True, exist_ok=True)
            (modules / file).write_text(code)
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

    for file, old, new in android._BUBBLEWRAP_EDITS:
        text = (binary.parent.parent / file).read_text()
        assert old not in text and new in text

    assert android._bubblewrap_bin("npm", {}) == binary
    assert len(npm.calls) == 1
    assert len(os.listdir(npm.home / "bubblewrap")) == 2


@pytest.mark.parametrize(
    ("name", "value"),
    [
        ("_BUBBLEWRAP_GRADLE_SHA256", "0" * 64),
        ("_BUBBLEWRAP_EDITS", android._BUBBLEWRAP_EDITS[:-1]),
    ],
)
def test_another_pin_is_another_install(npm, monkeypatch, name, value):
    first = android._bubblewrap_bin("npm", {})
    monkeypatch.setattr(android, name, value)
    assert android._bubblewrap_bin("npm", {}) != first


@pytest.mark.parametrize(
    ("change", "message"),
    [
        ({"returncode": 1}, "EINTEGRITY"),
        ({"version": "9.9.9"}, "expected 1.28.1"),
        ({"gradle": "gradle-9.0-bin.zip"}, "does not use the pinned gradle"),
        (
            {"sources": {file: "" for file in _unedited_sources()}},
            "does not have the expected code",
        ),
    ],
)
def test_a_bad_bubblewrap_install_is_not_kept(npm, change, message):
    for name, value in change.items():
        setattr(npm, name, value)
    with pytest.raises(RuntimeError, match=message):
        android._bubblewrap_bin("npm", {})
    assert os.listdir(npm.home / "bubblewrap") == []


# Runs the packages of the lock, as the overrides replace APIs that Bubblewrap calls.
_REAL_BUBBLEWRAP = """
const fs = require("fs");
const path = require("path");
const [modules, dir] = process.argv.slice(1);
const Jimp = require(path.join(modules, "jimp"));
const { ImageHelper } = require(path.join(modules, "@bubblewrap/core/dist/lib/ImageHelper"));
const { util } = require(path.join(modules, "@bubblewrap/core"));
(async () => {
  for (const mime of ["image/png", "image/jpeg", "image/bmp", "image/gif", "image/tiff"]) {
    const icon = await new Jimp(8, 8, 0xff0000ff).getBufferAsync(mime);
    const file = path.join(dir, mime.split("/")[1] + ".png");
    await new ImageHelper().saveIcon({ data: icon }, 4, file);
    if ((await Jimp.read(file)).getWidth() !== 4) throw new Error(mime);
  }
  for (const [unpack, archive] of [["unzipFile", "a.zip"], ["untar", "a.tar.gz"]]) {
    const out = path.join(dir, unpack);
    fs.mkdirSync(out);
    await util[unpack](path.join(dir, archive), out);
    if (fs.readFileSync(path.join(out, "d/f.txt"), "utf8") !== "hello") throw new Error(unpack);
  }
  console.log("all ok");
})().catch((e) => { console.error(e); process.exit(1); });
"""


def _node(*args, env: dict | None = None) -> str:
    result = subprocess.run(
        ["node", *map(str, args)], capture_output=True, text=True, env=env, timeout=60
    )
    assert result.returncode == 0, result.stderr
    return result.stdout


@pytest.mark.skipif(
    os.environ.get("CUA_TEST_REAL_BUBBLEWRAP") != "1",
    reason="downloads npm packages; set CUA_TEST_REAL_BUBBLEWRAP=1",
)
def test_the_locked_bubblewrap_runs(tmp_path, monkeypatch):
    monkeypatch.setattr(android, "cua_home", lambda: tmp_path / "home")
    binary = android._bubblewrap_bin(shutil.which("npm"), dict(os.environ))
    modules = binary.parent.parent

    # From a website to an Android project, as _build_pwa_apk does it.
    site, project = tmp_path / "site", tmp_path / "project"
    site.mkdir()
    project.mkdir()
    render = "new (require(process.argv[1]))(512, 512, 0xff0000ff).write(process.argv[2])"
    _node("-e", render, modules / "jimp", site / "icon.png")
    icon = {"src": "/icon.png", "sizes": "512x512", "type": "image/png"}
    (site / "manifest.json").write_text(
        json.dumps({"name": "App", "short_name": "App", "start_url": "/", "icons": [icon]})
    )
    config = tmp_path / ".bubblewrap" / "config.json"
    config.parent.mkdir()
    config.write_text(json.dumps({"jdkPath": "/jdk", "androidSdkPath": "/sdk"}))
    env = {
        **os.environ,
        "HOME": str(tmp_path),
        "USERPROFILE": str(tmp_path),
        "BUBBLEWRAP_NODE_MODULES": str(modules),
    }
    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=site)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{server.server_port}/manifest.json"
        init = Path(android.__file__).parent / "_bw_init.js"
        _node(init, url, project, "com.example.app", env=env)
        update = subprocess.run(
            [str(binary), "update", "--skipPwaValidation"],
            capture_output=True,
            text=True,
            cwd=project,
            env=env,
            stdin=subprocess.DEVNULL,
            timeout=60,
        )
        server.shutdown()
    assert update.returncode == 0, update.stdout + update.stderr
    launcher = project / "app/src/main/res/mipmap-xxxhdpi/ic_launcher.png"
    assert launcher.read_bytes().startswith(b"\x89PNG")

    with zipfile.ZipFile(tmp_path / "a.zip", "w") as archive:
        archive.writestr("d/f.txt", "hello")
    with tarfile.open(tmp_path / "a.tar.gz", "w:gz") as archive:
        member = tarfile.TarInfo("d/f.txt")
        member.size = 5
        archive.addfile(member, io.BytesIO(b"hello"))
    # A promise that never settles also exits with 0, but prints nothing.
    assert "all ok" in _node("-e", _REAL_BUBBLEWRAP, modules, tmp_path)
