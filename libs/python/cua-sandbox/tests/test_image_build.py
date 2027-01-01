"""Building images: a disk is cached under everything that is on it, a build
reaches its guest with a token of its own, and a step that fails fails the build."""

from __future__ import annotations

import asyncio
import base64
import importlib
import json
import shutil
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pycdlib
import pytest
from cua_sandbox import _build_lock
from cua_sandbox._qemu_args import opt_value
from cua_sandbox.builder import build, build_guest, cache, executor, overlay
from cua_sandbox.image import Image, ImageInfo
from cua_sandbox.runtime import android_emulator, hyperv, qemu
from cua_sandbox.runtime.android_emulator import AndroidEmulatorRuntime
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.hyperv import HyperVRuntime

from ._disks import overlay_of

sdk = importlib.import_module("cua_sandbox._sdk")

_real_sleep = asyncio.sleep  # some fixtures replace it

OK = {"success": True, "return_code": 0}


def _failed(code=1, stderr="boom"):
    return {"success": False, "return_code": code, "stderr": stderr}


def _readable(command: str) -> str:
    """``command``, with an encoded PowerShell script as text."""
    head, encoded, script = command.partition("-EncodedCommand ")
    return head + encoded + base64.b64decode(script).decode("utf-16-le") if encoded else command


def _file(path: Path, content: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)
    return path


def _key(image: Image, base: Path, disk_format="qcow2", arch="x86_64") -> str:
    return cache.cache_key(cache.cache_inputs(image, base, disk_format=disk_format, arch=arch))


# -- the cache key -------------------------------------------------------------


@pytest.fixture
def base(tmp_path):
    return _file(tmp_path / "base.qcow2", "base")


def test_disks_with_other_content_have_other_keys(tmp_path):
    a, b = _file(tmp_path / "A.qcow2", "customer A"), _file(tmp_path / "B.qcow2", "customer B")

    def key(disk):
        return _key(Image.from_file(str(disk), os_type="linux").run("true"), disk)

    first = key(a)
    assert first != key(b)
    # The content counts, not the name.
    assert key(_file(tmp_path / "copy.qcow2", "customer A")) == first
    assert key(_file(a, "customer A, later")) != first


def test_registry_images_with_other_digests_have_other_keys(base):
    def image(digest):
        info = ImageInfo("r", f"r@{digest}", digest, "containerdisk", "amd64", "linux", False)
        ref = "ghcr.io/acme/desktop:latest"
        return Image.from_registry(ref, kind="vm").run("true")._with(_resolved=info)

    assert _key(image("sha256:a"), base) == _key(image("sha256:a"), base)
    assert _key(image("sha256:a"), base) != _key(image("sha256:b"), base)
    pinned = [Image.from_registry(f"ghcr.io/acme/d@sha256:{c * 64}", kind="vm") for c in "ab"]
    assert _key(pinned[0], base) != _key(pinned[1], base)


def test_everything_that_is_on_the_disk_is_in_the_key(base, tmp_path, monkeypatch):
    config = _file(tmp_path / "config.json", "1")
    image = Image.windows("11").run("a")
    keys = [
        _key(image, base),
        _key(image, base, disk_format="vhdx"),
        _key(image, base, arch="aarch64"),
        _key(Image.windows("10").run("a"), base),
        _key(Image(os_type="linux", distro="ubuntu", version="11").run("a"), base),
        _key(Image(os_type="linux", distro="debian", version="11").run("a"), base),
        _key(image.run("b"), base),
        _key(Image.windows("11").run("b").run("a"), base),
        _key(image.env(A="1"), base),
        _key(image.env(A="2"), base),
        _key(image.env(A="1").env(A="2"), base),
        _key(image.env(A="2").env(A="1"), base),
        _key(image.copy(str(config), "C:/a"), base),
        _key(image.copy(str(config), "C:/b"), base),
    ]
    config.write_text("2")
    keys.append(_key(image.copy(str(config), "C:/a"), base))
    for script in ("one", "two"):
        monkeypatch.setattr(executor, "_find_app_install_script", lambda *a, s=script: s)
        keys.append(_key(image.app_install("app"), base))
    assert len(set(keys)) == len(keys)
    # No disk of an older version of cua has such a name.
    assert all(key.startswith("v2-") for key in keys)


@pytest.mark.parametrize("destination", ["/etc/app/", "/etc/app"])
def test_the_name_a_copied_file_keeps_in_a_directory_is_in_the_key(base, tmp_path, destination):
    """Only the guest knows whether a destination without a slash is a directory."""

    def key(source):
        image = Image(os_type="linux", distro="debian", version="12")
        return _key(image.copy(str(source), destination), base)

    staging = _file(tmp_path / "staging.conf", "same")
    production = _file(tmp_path / "production.conf", "same")
    assert key(staging) != key(production)
    # The directory it comes from does not reach the disk.
    assert key(staging) == key(_file(tmp_path / "elsewhere" / "staging.conf", "same"))


def test_an_unreadable_file_has_no_key(base, tmp_path):
    with pytest.raises(FileNotFoundError):
        _key(Image.windows("11").copy(str(tmp_path / "missing"), "C:/a"), base)
    with pytest.raises(FileNotFoundError):
        _key(Image.windows("11").run("a"), tmp_path / "missing.qcow2")


def test_the_digest_of_a_large_file_is_remembered_until_it_changes(tmp_path, monkeypatch):
    monkeypatch.setattr(cache, "_ALWAYS_HASH_BYTES", 0)
    hashed = []
    real = cache.sha256_file
    monkeypatch.setattr(cache, "sha256_file", lambda p: hashed.append(p) or real(p))
    disk = _file(tmp_path / "disk", "one")
    first = cache.content_digest(disk)
    assert cache.content_digest(disk) == first and len(hashed) == 1
    disk.write_text("two, longer")
    assert cache.content_digest(disk) != first and len(hashed) == 2


def test_a_cached_disk_is_checked_before_it_is_used(base, tmp_path):
    def inputs(image):
        return cache.cache_inputs(image, base, disk_format="qcow2", arch="x86_64")

    image = Image.windows("11").run("a").env(SECRET="hunter2")
    disk = _file(tmp_path / "built" / "disk.qcow2", "built")
    metadata = disk.with_suffix(".json")
    assert not cache.is_cached(disk, inputs(image))
    cache.write_metadata(disk, inputs(image))
    assert "hunter2" not in metadata.read_text()
    assert cache.is_cached(disk, inputs(image))
    assert not cache.is_cached(disk, inputs(image.run("b")))

    good = metadata.read_text()
    for bad in ("{}", "[]", "{", ""):
        metadata.write_text(bad)
        assert not cache.is_cached(disk, inputs(image))
    metadata.write_text(good)
    disk.write_text("written to")
    assert not cache.is_cached(disk, inputs(image))


# -- the token of a build ------------------------------------------------------


def _disc_files(disc: Path) -> dict[str, str]:
    iso = pycdlib.PyCdlib()
    iso.open(str(disc))
    try:
        files = {}
        for child in iso.list_children(joliet_path="/"):
            name = child.file_identifier().decode("utf-16-be", "replace")
            if child.is_file():
                with iso.open_file_from_iso(joliet_path=f"/{name}") as f:
                    files[name] = f.read().decode()
        return {"label": iso.pvd.volume_identifier.decode().strip(), **files}
    finally:
        iso.close()


@pytest.mark.parametrize("os_type", ["windows", "linux"])
def test_each_build_has_its_own_token_on_a_disc_that_is_deleted(tmp_path, os_type):
    tokens = set()
    for _ in range(2):
        with build_guest.build_access(os_type, tmp_path) as access:
            tokens.add(access.token)
            files = _disc_files(access.disc)
            assert access.token not in repr(access) + build_guest.removal_command(access)
            if os_type == "windows":
                assert files["label"] == "CUABUILD"
                assert files[build_guest.BUILD_TOKEN_FILE] == access.token
            else:
                assert files["label"] == "CIDATA"
                assert json.loads(files["meta-data"]) == {"instance-id": access.instance_id}
                header, config = files["user-data"].split("\n", 1)
                (written,) = json.loads(config)["write_files"]
                assert header == "#cloud-config"
                assert (written["content"], written["permissions"]) == (access.token, "0600")
        assert list(tmp_path.iterdir()) == []
    assert len(tokens) == 2 and all(len(token) >= 32 for token in tokens)

    with pytest.raises(KeyboardInterrupt):
        with build_guest.build_access(os_type, tmp_path):
            raise KeyboardInterrupt
    assert list(tmp_path.iterdir()) == []


def test_the_windows_base_reads_the_token_of_a_build_from_the_disc():
    start = build.SETUP_SPACESD_PS1.split("$StartScript = ")[1].split('"@ | Set-Content')[0]
    assert f"'{build_guest.BUILD_TOKEN_FILE}'" in start
    assert "-eq 'CDRom' -and `$drive.IsReady -and `$drive.VolumeLabel -eq 'CUABUILD'" in start
    assert '`$token = "`$(Get-Content -Raw -LiteralPath `$file)".Trim()' in start
    assert "if (`$token) { return `$token }" in start
    assert "'$TokenFile'" in start
    # Escaped, or PowerShell would expand it while it writes the script.
    for var in ("drive", "file", "token"):
        assert f"${var}" not in start.replace(f"`${var}", "")
    assert "$(" not in start.replace("`$(", "")


@pytest.mark.skipif(not shutil.which("bash"), reason="needs bash")
@pytest.mark.parametrize("own_token", [True, False])
@pytest.mark.parametrize("leak", [True, False])
def test_the_token_is_removed_from_a_linux_guest(tmp_path, own_token, leak):
    """The real scripts, on a copy of the directories they change."""
    root = tmp_path / "root"
    token_file = root / "etc/cua/env-token"
    token_file.parent.mkdir(parents=True)
    (root / "var/log").mkdir(parents=True)

    def run(script):
        for name in ("/etc/cua", "/var/lib/cloud", "/var/log"):
            script = script.replace(name, f"{root}{name}")
        return subprocess.run(["bash", "-c", script], capture_output=True, text=True)

    if own_token:
        token_file.write_text("the token of the base")
    with build_guest.build_access("linux", tmp_path) as access:
        assert run(build_guest._LINUX_KEEP).returncode == 0
        token_file.write_text(access.token)
        instances = root / "var/lib/cloud/instances"
        _file(instances / access.instance_id / "user-data.txt", f"x {access.token} y")
        (instances.parent / "instance").symlink_to(instances / access.instance_id)
        if leak:
            _file(root / "var/log/some.log", f"token={access.token}")
        command = build_guest.removal_command(access)
        prefix = "sudo bash -c '"
        assert command.startswith(prefix) and command.endswith("'")
        result = run(command.removeprefix(prefix)[:-1])

    assert result.returncode == (build_guest.REMOVAL_FAILED if leak else 0), result.stderr
    assert access.token not in result.stdout + result.stderr
    assert (token_file.read_text() if own_token else token_file.exists()) == (
        "the token of the base" if own_token else False
    )
    assert list(instances.iterdir()) == [] and not (instances.parent / "instance").is_symlink()


class FakeSpacesd:
    """cua-spacesd that has ``token``, or waits for its first one."""

    def __init__(self, token=None, *, accepts_after=0):
        self.token = token
        self.accepts_after = accepts_after
        self.commands: list[str] = []
        self.calls: list[tuple[str, dict]] = []

    async def connect_url(self, url, token=None, name=None):
        return SimpleNamespace(spacesd=lambda _ms: self._client(token))

    async def _client(self, presented):
        return SimpleNamespace(
            capabilities=self._capabilities,
            call_json=self._call_json,
            sh=lambda command, _ms: self._sh(presented, command),
        )

    async def _capabilities(self):
        return SimpleNamespace(initialized=self.token is not None)

    async def _call_json(self, method, request):
        self.calls.append((method, json.loads(request)))
        self.token = json.loads(request)["token"]

    async def _sh(self, presented, command):
        if self.accepts_after or presented != self.token:
            self.accepts_after = max(0, self.accepts_after - 1)
            raise sdk.native().CuaError.Unauthenticated("bad token")
        self.commands.append(command)


@pytest.fixture
def clock(monkeypatch):
    now = SimpleNamespace(value=0.0)

    async def sleep(seconds):
        now.value += seconds

    monkeypatch.setattr(build_guest.time, "monotonic", lambda: now.value)
    monkeypatch.setattr(build_guest.asyncio, "sleep", sleep)
    return now


async def test_the_build_client_presents_its_token(tmp_path, monkeypatch, clock):
    with build_guest.build_access("windows", tmp_path) as access:
        # From the disc; cloud-init may need a moment to deliver it.
        guest = FakeSpacesd(access.token, accepts_after=3)
        monkeypatch.setattr(sdk, "connect_url", guest.connect_url)
        await build_guest.connect("http://guest", access, ready_timeout=900)
        assert guest.calls == [] and guest.commands == ["exit 0"]

        # As the first token of an image that waits for one.
        guest = FakeSpacesd()
        monkeypatch.setattr(sdk, "connect_url", guest.connect_url)
        await build_guest.connect("http://guest", access, ready_timeout=900)
        assert guest.calls == [("SystemService/Init", {"token": access.token})]


async def test_a_guest_with_another_token_is_not_built_in(tmp_path, monkeypatch, clock):
    guest = FakeSpacesd("the token of the base")
    monkeypatch.setattr(sdk, "connect_url", guest.connect_url)
    with build_guest.build_access("linux", tmp_path) as access:
        with pytest.raises(PermissionError, match="did not accept the token"):
            await build_guest.connect("http://guest", access, ready_timeout=900)
    assert guest.commands == [] and clock.value <= build_guest._ACCEPT_TIMEOUT + 3


# -- builds --------------------------------------------------------------------


@pytest.fixture
def guest(monkeypatch):
    """What a build does in its guest. ``fail`` is a part of the command to fail."""
    seen = SimpleNamespace(
        commands=[], files={}, fail=None, code=1, access=None, disc_seen=False, booted=0
    )

    class Executor(executor.LayerExecutor):
        async def run_command(self, command, timeout=None):
            seen.commands.append(command)
            if seen.fail and seen.fail in _readable(command):
                return _failed(seen.code)
            return dict(OK)

        async def write_file(self, path, content_b64, timeout=None, *, permissions=None):
            seen.files[path] = base64.b64decode(content_b64)
            return dict(OK)

    async def connect(url, access, *, ready_timeout):
        seen.access = access
        seen.disc_seen = access.disc.exists()
        return object()

    monkeypatch.setattr(executor, "LayerExecutor", Executor)
    monkeypatch.setattr(build_guest, "connect", connect)
    return seen


@pytest.fixture
def qemu_host(monkeypatch, guest):
    class Runtime:
        def __init__(self, *, extra_args, **_):
            self._processes = {}
            guest.extra_args = extra_args

        def _qemu_processes(self):
            return SimpleNamespace(alive=lambda name: False)

        async def start(self, image, name):
            guest.booted += 1
            return SimpleNamespace(host="localhost", api_port=1)

        async def stop(self, name):
            pass

    def create_overlay(backing, disk):
        disk.parent.mkdir(parents=True, exist_ok=True)
        disk.write_bytes(overlay_of(Path(backing).resolve()))

    monkeypatch.setattr(build, "create_overlay", create_overlay)
    monkeypatch.setattr(build, "check_overlay", lambda disk: None)
    monkeypatch.setattr(qemu, "QEMUBaremetalRuntime", Runtime)
    return guest


@pytest.fixture
def hyperv_host(monkeypatch, tmp_path, guest):
    async def ready(self, info, timeout=120):
        return True

    async def no_sleep(seconds):
        pass

    guest.scripts = []

    def ps(script, **values):
        guest.scripts.append((script, values))
        if "New-VHD " in script:
            Path(values["child"]).write_text("disk")
        elif "New-VM " in script:
            guest.booted += 1
            return "6f9619ff-8b86-d011-b42d-00c04fc964ff"
        elif "IPAddresses" in script:
            return "172.20.0.2"
        return ""

    monkeypatch.setattr(hyperv, "_ps", ps)
    monkeypatch.setattr(HyperVRuntime, "is_ready", ready)
    monkeypatch.setattr(hyperv.asyncio, "sleep", no_sleep)
    guest.cache = tmp_path / "hyperv"
    guest.base = _file(guest.cache / f"base-windows-11-{overlay.BASE_REVISION}.vhdx", "base")
    guest.runtime = HyperVRuntime(cache_dir=guest.cache)
    return guest


def _cached_in(directory: Path) -> list[Path]:
    return sorted(p for p in directory.rglob("*") if p.is_file()) if directory.exists() else []


async def test_two_disks_do_not_share_a_built_image(qemu_host, tmp_path):
    images = {}
    for name in "AB":
        disk = _file(tmp_path / name / "disk.qcow2", f"customer {name}")
        image = Image.from_file(str(disk), os_type="linux").run("true")
        built = await build.build_user_image(image, disk)
        assert overlay.backing_file(built) == disk.resolve()
        images[built] = (image, disk)
    assert len(images) == 2
    for built, (image, disk) in images.items():
        assert await build.build_user_image(image, disk) == built
    assert qemu_host.booted == 2


async def test_a_built_image_whose_base_changed_is_not_used(qemu_host, tmp_path):
    """The same content again, but the cached overlay is on the changed file."""
    disk, other = _file(tmp_path / "a", "content"), _file(tmp_path / "b", "content")
    image = Image.linux().run("true")
    built = await build.build_user_image(image, disk)
    assert await build.build_user_image(image, other) == built and qemu_host.booted == 1
    disk.write_text("changed")
    assert await build.build_user_image(image, other) == built and qemu_host.booted == 2
    assert overlay.backing_file(built) == other.resolve()


async def test_a_base_that_changes_during_the_build_is_not_cached(qemu_host, tmp_path, monkeypatch):
    disk = _file(tmp_path / "base", "base")

    async def edit(executor, image):
        disk.write_text("edited")

    monkeypatch.setattr(build, "apply_build_steps", edit)
    with pytest.raises(RuntimeError, match=r"changed while it was being built \(base\)"):
        await build.build_user_image(Image.linux().run("true"), disk)
    assert _cached_in(overlay.images_dir()) == []


@pytest.mark.parametrize("os_type", ["linux", "windows"])
async def test_a_qemu_build_has_a_token_only_while_it_runs(qemu_host, base, os_type):
    image = Image(os_type=os_type, distro="x", version="1").run("true")
    built = await build.build_user_image(image, base)
    access = qemu_host.access
    assert qemu_host.disc_seen and not access.disc.exists()
    assert f"file={opt_value(access.disc)}," in qemu_host.extra_args[1]
    assert "readonly=on" in qemu_host.extra_args[1]
    # Removed first, and only then is the guest shut down.
    shutdown = "shutdown /s /t 5" if os_type == "windows" else "sudo shutdown -h now"
    assert qemu_host.commands[-2:] == [build_guest.removal_command(access), shutdown]
    assert not any(access.token in command for command in qemu_host.commands)
    for path in _cached_in(overlay.images_dir()):
        assert access.token.encode() not in path.read_bytes()
    assert _cached_in(overlay.images_dir()) == [built.with_suffix(".json"), built]


STEPS = {
    "env": (Image.windows("11").env(A="1"), "SetEnvironmentVariable('A'"),
    "run": (Image.windows("11").run("setup.exe"), "setup.exe"),
    "install": (Image.windows("11").winget_install("Foo.Bar"), "'winget' 'install'"),
}


@pytest.mark.parametrize("step", [*STEPS, "token"])
async def test_a_failed_step_is_not_cached_by_qemu(qemu_host, base, step):
    image, qemu_host.fail = STEPS.get(step) or (STEPS["run"][0], "-EncodedCommand")
    qemu_host.code = build_guest.REMOVAL_FAILED if step == "token" else 1
    with pytest.raises(RuntimeError, match="failed with exit code"):
        await build.build_user_image(image, base)
    assert _cached_in(overlay.images_dir()) == []
    qemu_host.fail = None
    assert (await build.build_user_image(image, base)).exists()


@pytest.mark.parametrize("code", [1, build_guest.REMOVAL_FAILED])
async def test_a_failed_token_removal_fails_without_shutdown(qemu_host, base, monkeypatch, code):
    async def must_not_wait(*args, **kwargs):
        raise AssertionError("must not wait for shutdown when token removal fails")

    monkeypatch.setattr(build, "_wait_for_shutdown", must_not_wait)
    qemu_host.fail = "-EncodedCommand"
    qemu_host.code = code
    with pytest.raises(RuntimeError, match=f"Removing the build token.*exit code {code}"):
        await build.build_user_image(Image.windows("11").run("setup.exe"), base)
    assert not any("shutdown" in cmd for cmd in qemu_host.commands)
    assert _cached_in(overlay.images_dir()) == []


async def test_a_failed_linux_env_step_fails_the_build(qemu_host, base):
    qemu_host.fail = "/etc/profile.d/cua-env.sh"
    with pytest.raises(RuntimeError, match="boom") as error:
        await build.build_user_image(Image.linux().env(A="hunter2"), base)
    assert "hunter2" not in str(error.value)
    assert _cached_in(overlay.images_dir()) == []


async def test_hyperv_builds_and_keys_env_files_and_layers(hyperv_host, tmp_path):
    source = _file(tmp_path / "config.json", "one")
    image = Image.windows("11").env(A="1").copy(str(source), "C:\\app\\config.json").run("go.exe")
    resolve = hyperv_host.runtime._resolve_backing_disk
    first = await resolve(image)
    set_env, *_ = map(_readable, hyperv_host.commands)
    assert "SetEnvironmentVariable('A', '1', 'Machine')" in set_env
    assert "go.exe" in hyperv_host.commands
    assert hyperv_host.files == {"C:\\app\\config.json": b"one"}
    assert await resolve(image) == first and hyperv_host.booted == 1

    source.write_text("two")
    others = [
        await resolve(image),
        await resolve(image.env(A="2")),
        await resolve(Image.windows("11").env(A="1")),
        await resolve(Image.windows("11").copy(str(source), "C:\\a")),
    ]
    assert len({first, *others}) == 5 and hyperv_host.booted == 5
    assert await resolve(Image.windows("11")) == hyperv_host.base


async def test_hyperv_uses_the_key_of_the_qemu_builder(hyperv_host):
    image = Image.windows("11").run("go.exe")
    built = await hyperv_host.runtime._resolve_backing_disk(image)
    assert built.stem == f"user-{_key(image, hyperv_host.base, disk_format='vhdx')}"


async def test_hyperv_does_not_use_a_layer_it_cannot_verify(hyperv_host):
    image = Image.windows("11").run("go.exe")
    built = await hyperv_host.runtime._resolve_backing_disk(image)
    built.with_suffix(".json").write_text("{}")
    assert await hyperv_host.runtime._resolve_backing_disk(image) == built
    assert hyperv_host.booted == 2


async def test_a_hyperv_build_has_a_token_only_while_it_runs(hyperv_host):
    await hyperv_host.runtime._resolve_backing_disk(Image.windows("11").run("go.exe"))
    access = hyperv_host.access
    assert hyperv_host.disc_seen and not access.disc.exists()
    (attached,) = [v["disc"] for s, v in hyperv_host.scripts if "Add-VMDvdDrive" in s]
    assert attached == access.disc
    assert hyperv_host.commands[-1] == build_guest.removal_command(access)
    assert not any(access.token in str(call) for call in hyperv_host.scripts)
    assert not any(access.token in command for command in hyperv_host.commands)


@pytest.mark.parametrize("step", [*STEPS, "token"])
async def test_a_failed_step_is_not_cached_by_hyperv(hyperv_host, step):
    image, hyperv_host.fail = STEPS.get(step) or (STEPS["run"][0], "-EncodedCommand")
    with pytest.raises(RuntimeError, match="failed with exit code"):
        await hyperv_host.runtime._resolve_backing_disk(image)
    assert _cached_in(hyperv_host.cache) == [hyperv_host.base]
    assert any("Remove-VM " in script for script, _ in hyperv_host.scripts)


# -- Android -------------------------------------------------------------------


@pytest.fixture
def adb(monkeypatch):
    """``adb`` that fails the commands with ``fail`` in them."""
    seen = SimpleNamespace(calls=[], fail=None, result=(1, "", "boom"))

    def run(cmd, **kwargs):
        seen.calls.append(cmd[3:])
        failed = seen.fail and seen.fail in " ".join(cmd)
        if failed and seen.result is None:
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
        code, out, err = seen.result if failed else (0, "Success", "")
        return subprocess.CompletedProcess(cmd, code, out, err)

    monkeypatch.setattr(android_emulator.subprocess, "run", run)
    return seen


def _apply(image):
    return AndroidEmulatorRuntime(adb_port=5555)._apply_layers(image, "adb", {})


async def test_android_steps_run_in_order(adb):
    image = Image.android().env(A="1").copy("a.txt", "/sdcard/a.txt")
    await _apply(image.apk_install("app.apk").run("true"))
    assert [call[0] for call in adb.calls] == ["push", "push", "install", "shell"]


async def test_android_run_steps_have_the_env_of_the_image(adb):
    await _apply(Image.android().env(A="1").run("echo $A"))
    written, command = adb.calls[0][2], adb.calls[1][1]
    assert command == f"[ -f {written} ] && . {written}; echo $A"


ANDROID_STEPS = {
    "env": (Image.android().env(A="1"), ".cua_env"),
    "copy": (Image.android().copy("a.txt", "/sdcard/a.txt"), "/sdcard/a.txt"),
    "apk": (Image.android().apk_install("app.apk"), "app.apk"),
    "run": (Image.android().run("pm grant x"), "pm grant x"),
}


@pytest.mark.parametrize("step", ANDROID_STEPS)
@pytest.mark.parametrize("result", [(1, "", "boom"), None])
async def test_a_failed_android_step_is_an_error(adb, step, result):
    image, adb.fail = ANDROID_STEPS[step]
    adb.result = result
    with pytest.raises(RuntimeError, match="boom" if result else "did not finish"):
        await _apply(image.run("never reached"))
    assert len(adb.calls) == 1


async def test_a_refused_apk_is_an_error_even_with_exit_code_0(adb):
    adb.fail, adb.result = "app.apk", (0, "Failure [INSTALL_FAILED_OLDER_SDK]", "")
    with pytest.raises(RuntimeError, match="INSTALL_FAILED_OLDER_SDK"):
        await _apply(Image.android().apk_install("app.apk"))


async def test_a_failed_pwa_install_is_an_error(adb, monkeypatch, tmp_path):
    from cua_sandbox.builder import pwa2apk

    async def built(*args):
        return tmp_path / "pwa.apk", "AA:BB"

    monkeypatch.setattr(pwa2apk, "build_pwa2apk", built)
    adb.fail = "pwa.apk"
    with pytest.raises(RuntimeError, match="Installing pwa.apk failed"):
        await _apply(Image.android().pwa_install("https://example.test/manifest.json"))


async def test_a_step_android_cannot_run_is_an_error(adb):
    with pytest.raises(ValueError, match="pip_install is not supported"):
        await _apply(Image.android().pip_install("requests"))


@pytest.fixture
def emulator(monkeypatch, tmp_path):
    """An emulator runtime whose processes are only recorded, in ``launched``
    and ``stopped``."""
    launched, stopped = [], []
    runtime = AndroidEmulatorRuntime(adb_port=5555)
    monkeypatch.setattr(android_emulator, "_ensure_sdk", lambda: tmp_path)
    monkeypatch.setattr(android_emulator, "_find_bin", lambda sdk, name: name)
    monkeypatch.setattr(android_emulator, "_java_env", dict)
    monkeypatch.setattr(android_emulator, "_AVD_HOME", tmp_path / "avd")
    monkeypatch.setattr(android_emulator, "_reusable_avd", lambda name, env: True)
    monkeypatch.setattr(android_emulator.subprocess, "Popen", lambda cmd, **k: launched.append(cmd))
    monkeypatch.setattr(runtime, "_stop", stopped.append)

    async def endpoint(*args):
        return SimpleNamespace(grpc_port=8554)

    async def ready(info: RuntimeInfo, timeout=300):
        return True

    monkeypatch.setattr(runtime, "_wait_for_endpoint", endpoint)
    monkeypatch.setattr(runtime, "is_ready", ready)
    return SimpleNamespace(start=runtime.start, launched=launched, stopped=stopped)


async def test_the_emulator_is_stopped_when_a_step_fails(adb, emulator):
    adb.fail = "app.apk"
    with pytest.raises(RuntimeError, match="boom"):
        await emulator.start(Image.android().apk_install("app.apk"), "phone")
    assert emulator.stopped == ["phone"]


async def test_the_emulator_is_sized_as_the_create_asked(adb, emulator):
    await emulator.start(Image.android(), "phone", cpu_count=6, memory_mb=8192)
    [cmd] = emulator.launched
    assert cmd[cmd.index("-cores") + 1] == "6"
    assert cmd[cmd.index("-memory") + 1] == "8192"


async def test_an_apk_that_is_refused_is_not_hidden_by_the_next_one(tmp_path):
    results = [_failed(stderr="refused"), OK]

    class Executor(executor.LayerExecutor):
        async def write_file(self, *args, **kwargs):
            return OK

        async def run_command(self, *args, **kwargs):
            return results.pop(0)

    apks = [str(_file(tmp_path / name, "apk")) for name in ("a.apk", "b.apk")]
    with pytest.raises(RuntimeError, match="refused"):
        await Executor(object(), os_type="android").execute_layers(
            [{"type": "apk_install", "packages": apks}]
        )


# -- Concurrent builds ---------------------------------------------------------


async def test_concurrent_builds_of_one_image_boot_one_vm(qemu_host, base, monkeypatch):
    monkeypatch.setattr(_build_lock, "_POLL_S", 0.01)
    image = Image.linux().run("true")
    built = await asyncio.gather(*(build.build_user_image(image, base) for _ in range(3)))
    assert len(set(built)) == 1 and qemu_host.booted == 1


async def test_a_build_that_waits_for_another_can_be_cancelled(qemu_host, base, monkeypatch):
    monkeypatch.setattr(_build_lock, "_POLL_S", 0.01)
    image = Image.linux().run("true")
    key = cache.cache_key(build._cache_inputs(image, base))
    async with _build_lock.build_lock(overlay.user_image_path(image.os_type, image.version, key)):
        waiting = asyncio.create_task(build.build_user_image(image, base))
        done, _ = await asyncio.wait([waiting], timeout=0.2)
        assert not done and qemu_host.booted == 0
        waiting.cancel()
        with pytest.raises(asyncio.CancelledError):
            await waiting
    assert (await build.build_user_image(image, base)).exists() and qemu_host.booted == 1


async def test_a_base_built_by_another_process_is_used(monkeypatch):
    from cua_sandbox.registry import qemu_builder

    def must_not_build(*args, **kwargs):
        raise AssertionError("built the base a second time")

    monkeypatch.setattr(_build_lock, "_POLL_S", 0.01)
    monkeypatch.setattr(qemu_builder, "build_image", must_not_build)
    monkeypatch.setitem(build._MIN_BASE_SIZE, "windows", 1)
    path = overlay.base_image_path("windows", "11")
    async with _build_lock.build_lock(path):
        waiting = asyncio.create_task(build.ensure_base_image("windows", "11"))
        done, _ = await asyncio.wait([waiting], timeout=0.1)
        assert not done
        _file(path, "base")
    assert await waiting == path


async def test_concurrent_hyperv_builds_boot_one_vm_per_layer(hyperv_host, monkeypatch, tmp_path):
    monkeypatch.setattr(hyperv.asyncio, "sleep", lambda seconds: _real_sleep(0.001))
    monkeypatch.setattr(hyperv, "download_windows_iso", lambda *a: tmp_path / "win.iso")
    monkeypatch.setattr(hyperv, "create_unattend_iso", lambda *a, **k: tmp_path / "u.iso")
    fake_ps = hyperv._ps

    def ps(script, **values):
        if "New-VHD " in script and "child" not in values:
            Path(values["disk"]).write_text("disk")
            return ""
        return fake_ps(script, **values)

    monkeypatch.setattr(hyperv, "_ps", ps)
    hyperv_host.base.unlink()
    bases = await asyncio.gather(*(hyperv_host.runtime._ensure_base_image() for _ in range(2)))
    assert bases == [hyperv_host.base] * 2 and hyperv_host.booted == 1

    image = Image.windows("11").run("setup.exe")
    layers = await asyncio.gather(
        *(hyperv_host.runtime._resolve_backing_disk(image) for _ in range(2))
    )
    assert layers[0] == layers[1] and hyperv_host.booted == 2
