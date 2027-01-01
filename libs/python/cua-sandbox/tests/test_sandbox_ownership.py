"""Creating or deleting a sandbox never touches a container, VM or file that
cua did not create, and no name escapes the state directory."""

from __future__ import annotations

import asyncio
import importlib
import json
import os
import shutil
import subprocess
import sys
import uuid
from pathlib import Path

import pytest
from cua_sandbox import Image, Sandbox, sandbox_state
from cua_sandbox._names import validate_image_version, validate_sandbox_name
from cua_sandbox._paths import home_tag
from cua_sandbox._sdk import Unsupported
from cua_sandbox.builder.overlay import BASE_REVISION
from cua_sandbox.runtime import hyperv, tart
from cua_sandbox.runtime.hyperv import HyperVRuntime
from cua_sandbox.runtime.tart import TartRuntime

# cua_sandbox exports a `sandbox()` function that shadows the submodule.
sandbox_module = importlib.import_module("cua_sandbox.sandbox")

WINDOWS_UNSAFE_NAMES = [
    "con",
    "NUL",
    "CON.1",
    "COM0",
    "COM1.foo",
    "LPT0",
    "LPT9",
    "vm.",
    "a..b",
]
HOSTILE = [
    "../escape",
    "a/../../b",
    "a'; calc; '",
    "$(whoami)",
    "`whoami`",
    'a"b',
    "a b",
    "a\nb",
    "a|b",
    "a;b",
    "-f",
    "",
    *WINDOWS_UNSAFE_NAMES,
]
IMAGE = Image.from_registry("ghcr.io/cirruslabs/macos-tahoe-base:latest")


# -- names ---------------------------------------------------------------------


@pytest.mark.parametrize("name", HOSTILE)
def test_state_files_refuse_unsafe_names(name):
    for call in (sandbox_state.load, sandbox_state.delete, sandbox_state.update):
        with pytest.raises(ValueError, match="Invalid sandbox name"):
            call(name)
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        sandbox_state.save(name, runtime_type="tart", image={}, host="h", api_port=1)


def test_a_state_file_outside_the_directory_survives(monkeypatch):
    outside = sandbox_state.state_dir().parent / "victim.json"
    outside.parent.mkdir(parents=True, exist_ok=True)
    outside.write_text("{}")
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        sandbox_state.delete("../victim")
    assert outside.exists()


@pytest.mark.parametrize("name", HOSTILE)
async def test_create_and_delete_refuse_unsafe_names(monkeypatch, name):
    def no_subprocess(*args, **kwargs):
        raise AssertionError(f"started {args}")

    monkeypatch.setattr(subprocess, "run", no_subprocess)
    monkeypatch.setattr("asyncio.create_subprocess_exec", no_subprocess)
    for runtime in (TartRuntime(), HyperVRuntime()):
        with pytest.raises(ValueError, match="Invalid sandbox name"):
            await runtime.start(IMAGE, name)
        with pytest.raises(ValueError, match="Invalid sandbox name"):
            await runtime.stop(name)
        with pytest.raises(ValueError, match="Invalid sandbox name"):
            await Sandbox.create(IMAGE, name=name, runtime=runtime)
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        await Sandbox._delete_local(name)


@pytest.mark.parametrize("name", WINDOWS_UNSAFE_NAMES)
def test_windows_reserved_and_dot_names_are_refused(name):
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        validate_sandbox_name(name)
    with pytest.raises(ValueError, match="Invalid image version"):
        validate_image_version(name)


# -- Docker --------------------------------------------------------------------

FULL_ID = "deadbeef" * 8
THIS_HOME = "this home"


class FakeDocker:
    def __init__(self, name, labels):
        self.name, self.labels, self.removed = name, labels, []

    def run(self, cmd, **kwargs):
        if cmd[:4] == ["docker", "inspect", "--type", "container"]:
            ref = cmd[4]
            # Docker resolves a name or an id prefix.
            if ref != self.name and not FULL_ID.startswith(ref):
                return subprocess.CompletedProcess(cmd, 1, "[]", "no such container")
            found = {
                "Id": FULL_ID,
                "Name": f"/{self.name}",
                "Config": {"Labels": self.labels},
            }
            return subprocess.CompletedProcess(cmd, 0, json.dumps([found]), "")
        assert cmd[:3] == ["docker", "rm", "-f"]
        self.removed.append(cmd[3])
        return subprocess.CompletedProcess(cmd, 0, "", "")


@pytest.fixture
def docker(monkeypatch):
    def install(name, labels):
        # This test's CUA_HOME is not set yet when the parameters are built.
        if labels and labels.get("ai.cua.home") == THIS_HOME:
            labels = {**labels, "ai.cua.home": home_tag()}
        fake = FakeDocker(name, labels)
        monkeypatch.setattr(subprocess, "run", fake.run)
        return fake

    return install


def _python_labels(name):
    """What cua-sandbox's own Docker runtime set, before it used the SDK."""
    return {"cua.sandbox": "true", "cua.sandbox.name": name}


def _sdk_labels(name):
    """What cua-vmm's ``create_body`` sets."""
    return {
        **_python_labels(name),
        "cua.vmm.backend": "container",
        "ai.cua.managed": "true",
        "ai.cua.kind": "sandbox",
        "ai.cua.created": "1700000000",
        "ai.cua.home": THIS_HOME,
    }


@pytest.mark.parametrize(
    "labels",
    [
        None,
        {},
        {"com.docker.compose.project": "shop"},
        # `docker run` of an image the SDK built inherits the image's labels.
        {"ai.cua.managed": "true", "ai.cua.kind": "build-image"},
        # `docker run` of a committed sandbox.
        _sdk_labels("other"),
        {**_sdk_labels("postgres"), "ai.cua.kind": "build"},
        {**_sdk_labels("postgres"), "ai.cua.home": "0" * 12},
        {"cua.sandbox": "true", "cua.sandbox.sidecar-of": "box", "ai.cua.kind": "sidecar"},
    ],
)
async def test_a_container_cua_does_not_own_is_refused(docker, labels):
    fake = docker("postgres", labels)
    with pytest.raises(ValueError, match="Refusing to delete container 'postgres'"):
        await Sandbox.delete("postgres")
    assert fake.removed == []


async def test_an_id_prefix_is_not_a_name(docker):
    fake = docker("box", _sdk_labels("box"))
    for prefix in ("dead", "deadbeef", FULL_ID):
        with pytest.raises(ValueError, match="No local sandbox named"):
            await Sandbox.delete(prefix)
    assert fake.removed == []


@pytest.mark.parametrize(
    "labels",
    [
        _python_labels("box"),
        _sdk_labels("box"),
        # A claimed warm-pool member was renamed; its labels were not.
        {**_sdk_labels("cua-pool-1"), "ai.cua.pool": "true"},
    ],
)
async def test_an_orphan_of_cua_is_removed_by_id(docker, labels):
    fake = docker("box", labels)
    await Sandbox.delete("box")
    assert fake.removed == [FULL_ID]


def test_remove_orphan_container_ignores_empty_inspect_list(monkeypatch):
    def run(cmd, **kwargs):
        return subprocess.CompletedProcess(cmd, 0, "[]", "")

    monkeypatch.setattr(subprocess, "run", run)
    assert sandbox_module._remove_orphan_container("box") is False


def test_the_home_tag_matches_the_rust_core(monkeypatch):
    # cua-vmm's home_tag_for(): the first 6 bytes of the path's SHA-256.
    monkeypatch.setenv("CUA_HOME", "/srv/cua")
    assert home_tag() == "e6147bdfc557"


# -- Tart ----------------------------------------------------------------------

FAKE_TART = """#!{python}
import json, os, shutil, sys, time
from pathlib import Path

home = Path(os.environ["TART_HOME"])
vms = home / "vms"
args = sys.argv[1:]
with (home / "calls").open("a") as f:
    f.write(json.dumps(args) + "\\n")
if args[0] == os.environ.get("FAKE_TART_FAIL"):
    if args[0] == "clone":
        (vms / args[2]).mkdir(parents=True)
    sys.exit("boom")
if args[0] == "list":
    print("\\n".join(p.name for p in vms.iterdir()))
elif args[0] == "clone":
    (vms / args[2]).mkdir()
    (vms / args[2] / "disk.img").write_text("cloned")
elif args[0] == "rename":
    if (vms / args[2]).exists():
        sys.exit("target VM already exists")
    (vms / args[1]).rename(vms / args[2])
elif args[0] == "delete":
    if not (vms / args[1]).exists():
        sys.exit("no such VM")
    shutil.rmtree(vms / args[1])
elif args[0] == "run":
    print("vnc://:secret@127.0.0.1:61777", flush=True)
    if os.environ.get("FAKE_TART_NOISE"):
        for stream in (sys.stdout, sys.stderr):
            stream.write("log line\\n" * 100_000)
            stream.flush()
        (home / "wrote-all").touch()
    time.sleep(30)
elif args[0] == "ip":
    if os.environ.get("FAKE_TART_NO_IP"):
        (home / "ip-pid").write_text(str(os.getpid()))
        time.sleep(30)
    print("192.168.64.2")
"""


class TartHost:
    def __init__(self, home: Path):
        self.home, self.vms = home, home / "vms"

    def calls(self, command: str) -> list[list[str]]:
        log = self.home / "calls"
        lines = log.read_text().splitlines() if log.exists() else []
        return [args for args in map(json.loads, lines) if args[0] == command]

    def user_vm(self, name: str) -> Path:
        disk = self.vms / name / "disk.img"
        disk.parent.mkdir()
        disk.write_text("precious")
        return disk


@pytest.fixture
def tart_host(tmp_path, monkeypatch):
    if os.name != "posix":
        pytest.skip("Tart runs on macOS")
    (tmp_path / "bin").mkdir()
    (tmp_path / "tart" / "vms").mkdir(parents=True)
    exe = tmp_path / "bin" / "tart"
    exe.write_text(FAKE_TART.replace("{python}", sys.executable))
    exe.chmod(0o755)
    monkeypatch.setenv("PATH", f"{exe.parent}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.setenv("TART_HOME", str(tmp_path / "tart"))
    return TartHost(tmp_path / "tart")


async def test_tart_refuses_an_existing_vm(tart_host):
    disk = tart_host.user_vm("dev")
    with pytest.raises(RuntimeError, match="already exists; cua did not create it"):
        await TartRuntime().start(IMAGE, "dev")
    assert disk.read_text() == "precious"
    assert tart_host.calls("clone") == tart_host.calls("delete") == []


async def test_tart_refuses_a_name_taken_during_the_clone(tart_host, monkeypatch):
    disk = tart_host.user_vm("dev")

    async def not_there_yet(name):
        pass

    monkeypatch.setattr(tart, "_refuse_existing", not_there_yet)
    with pytest.raises(RuntimeError, match="tart rename failed"):
        await TartRuntime().start(IMAGE, "dev")
    assert disk.read_text() == "precious"
    assert [p.name for p in tart_host.vms.iterdir()] == ["dev"]


async def test_a_failed_tart_clone_removes_only_the_temporary_vm(tart_host, monkeypatch):
    disk = tart_host.user_vm("other")
    monkeypatch.setenv("FAKE_TART_FAIL", "clone")
    with pytest.raises(RuntimeError, match="tart clone failed"):
        await TartRuntime().start(IMAGE, "dev")
    [[_, _, temp]] = tart_host.calls("clone")
    assert temp.startswith("cua-tmp-")
    assert tart_host.calls("delete") == [["delete", temp]]
    assert disk.read_text() == "precious"
    assert [p.name for p in tart_host.vms.iterdir()] == ["other"]


async def test_tart_clones_to_a_temporary_name_and_deletes_an_ephemeral_vm(tart_host):
    runtime = TartRuntime()
    info = await runtime.start(IMAGE, "dev", ephemeral=True)
    assert (info.host, info.vnc_port, info.vnc_password) == ("192.168.64.2", 61777, "secret")
    # The SSH host key is pinned next to the VM's record, and goes with the VM.
    assert info.ssh_host_key_file == str(tart_host.vms / "dev" / tart.HOST_KEY_FILE)
    [[_, _, temp]] = tart_host.calls("clone")
    assert tart_host.calls("rename") == [["rename", temp, "dev"]]
    assert tart_host.calls("delete") == []

    with pytest.raises(RuntimeError, match="delete it first with Sandbox.delete"):
        await TartRuntime().start(IMAGE, "dev")

    await runtime.stop("dev")
    assert tart_host.calls("delete") == [["delete", "dev"]]
    assert list(tart_host.vms.iterdir()) == []


@pytest.mark.parametrize(("runtime_opt", "start_opt"), [(True, False), (False, True)])
async def test_a_persistent_tart_vm_survives_stop(tart_host, runtime_opt, start_opt):
    runtime = TartRuntime(ephemeral=runtime_opt)
    await runtime.start(IMAGE, "dev", ephemeral=start_opt)
    await runtime.stop("dev")
    assert tart_host.calls("stop") == [["stop", "dev"]]
    assert (tart_host.vms / "dev" / "disk.img").exists()
    # A new process deletes it only when asked to.
    await TartRuntime().stop("dev")
    assert (tart_host.vms / "dev").exists()
    await Sandbox.delete("dev")
    assert not (tart_host.vms / "dev").exists()


async def test_a_noisy_tart_vm_does_not_stop_at_a_full_pipe(tart_host, monkeypatch):
    monkeypatch.setenv("FAKE_TART_NOISE", "1")
    runtime = TartRuntime()
    await runtime.start(IMAGE, "dev", ephemeral=True)
    try:
        for _ in range(100):
            if (tart_host.home / "wrote-all").exists():
                break
            await asyncio.sleep(0.05)
        assert (tart_host.home / "wrote-all").exists()
    finally:
        await runtime.stop("dev")


async def test_a_tart_ip_that_hangs_is_ended(tart_host, monkeypatch):
    monkeypatch.setenv("FAKE_TART_NO_IP", "1")
    pid_file = tart_host.home / "ip-pid"
    # The timeout is its argument plus 10 seconds.
    assert await TartRuntime()._get_ip("dev", timeout=-8) is None
    with pytest.raises(ProcessLookupError):
        os.kill(int(pid_file.read_text()), 0)  # signal 0 only asks if it runs


async def test_tart_sizes_the_vm_as_the_create_asked(tart_host):
    runtime = TartRuntime(cpu_count=2, memory_mb=2048, disk_gb=50)
    await runtime.start(IMAGE, "dev", cpu_count=6, memory_mb=8192, disk_size_gb=90)
    await runtime.stop("dev")
    await runtime.start(IMAGE, "own")
    await runtime.stop("own")
    sizes = [args[2:8] for args in tart_host.calls("set")]
    assert sizes == [
        ["--cpu", "6", "--memory", "8192", "--disk-size", "90"],
        ["--cpu", "2", "--memory", "2048", "--disk-size", "50"],
    ]


@pytest.mark.parametrize(
    ("image", "steps"),
    [
        (IMAGE.env(API_KEY="hunter2"), "env"),
        (IMAGE.copy("/host/app.conf", "/etc/app.conf"), "copy"),
        (IMAGE.run("touch /ready"), "run"),
        (
            IMAGE.pip_install("rich").run("a").run("b").copy("x", "/x").env(API_KEY="hunter2"),
            "env, copy, pip_install, run",
        ),
    ],
    ids=["env", "copy", "run", "several"],
)
@pytest.mark.parametrize("ephemeral", [True, False])
async def test_tart_refuses_an_image_with_steps_it_cannot_apply(tart_host, image, steps, ephemeral):
    """The VM would come up without them, and nothing would say so."""
    with pytest.raises(Unsupported, match=rf"image steps \({steps}\)") as error:
        await TartRuntime().start(image, "dev", ephemeral=ephemeral)
    assert "hunter2" not in str(error.value)
    # Before the pull, which can take minutes.
    assert not (tart_host.home / "calls").exists()
    assert list(tart_host.vms.iterdir()) == []


async def test_a_create_on_tart_with_image_steps_leaves_no_record(tart_host):
    with pytest.raises(Unsupported, match="TartRuntime"):
        await Sandbox.create(IMAGE._with(kind="vm").run("true"), name="dev", runtime=TartRuntime())
    assert sandbox_state.load("dev") is None


async def test_tart_starts_an_image_that_only_exposes_a_port(tart_host):
    """The guest has an address of its own, so there is nothing to forward."""
    runtime = TartRuntime()
    info = await runtime.start(IMAGE.expose(8080), "dev")
    assert info.host == "192.168.64.2"
    await runtime.stop("dev")


async def test_a_failed_tart_boot_leaves_no_vm(tart_host, monkeypatch):
    monkeypatch.setenv("FAKE_TART_FAIL", "run")
    with pytest.raises(RuntimeError, match="VNC port"):
        await TartRuntime().start(IMAGE, "dev", ephemeral=False)
    assert list(tart_host.vms.iterdir()) == []


async def test_tart_never_stops_or_deletes_a_vm_it_did_not_create(tart_host):
    runtime = TartRuntime()
    await runtime.start(IMAGE, "mine")
    record = (tart_host.vms / "mine" / tart.OWNER_FILE).read_text()
    disk = tart_host.user_vm("dev")
    # The record of another VM, as a copied directory would carry it.
    for text in (None, record, "not json", "[]"):
        if text is not None:
            (tart_host.vms / "dev" / tart.OWNER_FILE).write_text(text)
        for call in (runtime.stop, runtime.remove):
            with pytest.raises(RuntimeError, match="Refusing to stop or delete Tart VM 'dev'"):
                await call("dev")
    assert disk.read_text() == "precious"
    assert tart_host.calls("stop") == tart_host.calls("delete") == []
    await runtime.stop("mine")


async def test_tart_stop_does_not_delete_same_home_replacement(tart_host, monkeypatch):
    runtime = TartRuntime()
    await runtime.start(IMAGE, "dev", ephemeral=True)
    [[_, _, temp]] = tart_host.calls("clone")
    original = tart.owner_record("dev")
    assert original == {"id": temp, "name": "dev", "home": home_tag(), "ephemeral": True}

    replacement = {**original, "id": f"cua-tmp-{uuid.uuid4().hex}"}
    real_tart = tart._tart

    async def swap_during_stop(*args):
        result = await real_tart(*args)
        if args == ("stop", "dev"):
            (tart_host.vms / "dev" / "disk.img").write_text("replacement")
            (tart_host.vms / "dev" / tart.OWNER_FILE).write_text(json.dumps(replacement))
        return result

    monkeypatch.setattr(tart, "_tart", swap_during_stop)
    with pytest.raises(RuntimeError, match="Refusing to stop or delete Tart VM 'dev'"):
        await runtime.stop("dev")
    assert runtime._proc is None
    assert tart_host.calls("delete") == []
    assert (tart_host.vms / "dev" / "disk.img").read_text() == "replacement"
    assert tart.owner_record("dev") == replacement


# -- Hyper-V -------------------------------------------------------------------


class FakeHyperV:
    """Hyper-V at the level of ``_ps``: VMs by Id, names not unique."""

    def __init__(self):
        self.vms: dict[str, str] = {}
        self.calls: list[tuple[str, dict]] = []
        self.fail = None

    def ps(self, script, **values):
        self.calls.append((script, values))
        if self.fail and self.fail in script:
            raise RuntimeError("PowerShell error: boom")
        if "Remove-VM " in script:
            self.vms.pop(str(values["vm_id"]), None)
        elif "New-VM " in script:
            vm_id = str(uuid.uuid4())
            self.vms[vm_id] = values["name"]
            return vm_id.upper()
        elif "New-VHD " in script:
            Path(values.get("child") or values["disk"]).write_text("disk")
        elif "Where-Object { $_.Name -eq" in script:
            return str(sum(n.lower() == values["name"].lower() for n in self.vms.values()))
        elif "IPAddresses" in script:
            return "172.20.0.2"
        return ""


@pytest.fixture
def hyperv_host(monkeypatch, tmp_path):
    fake = FakeHyperV()

    async def ready(self, info, timeout=120):
        return True

    async def no_sleep(seconds):
        pass

    monkeypatch.setattr(hyperv, "_has_hyperv", lambda: True)
    monkeypatch.setattr(hyperv, "_ps", fake.ps)
    monkeypatch.setattr(HyperVRuntime, "is_ready", ready)
    monkeypatch.setattr(hyperv.asyncio, "sleep", no_sleep)
    fake.cache = tmp_path / "hyperv"
    (fake.cache / "sessions").mkdir(parents=True)
    (fake.cache / f"base-windows-11-{BASE_REVISION}.vhdx").write_text("base")
    return fake


WINDOWS = Image.windows("11")


async def test_hyperv_refuses_an_existing_vm(hyperv_host):
    foreign = str(uuid.uuid4())
    hyperv_host.vms[foreign] = "Dev"  # Hyper-V names ignore case
    runtime = HyperVRuntime(cache_dir=hyperv_host.cache)
    with pytest.raises(RuntimeError, match="already exists"):
        await runtime.start(WINDOWS, "dev")
    with pytest.raises(RuntimeError, match="Refusing to delete Hyper-V VM 'dev'"):
        await runtime.stop("dev")
    assert hyperv_host.vms == {foreign: "Dev"}
    assert not any("Stop-VM" in script for script, _ in hyperv_host.calls)


async def test_hyperv_deletes_only_the_recorded_vm_and_disk(hyperv_host):
    sessions = hyperv_host.cache / "sessions"
    old = sessions / "dev.vhdx"
    old.write_text("precious")
    runtime = HyperVRuntime(cache_dir=hyperv_host.cache)
    info = await runtime.start(WINDOWS, "dev")
    assert info.host == "172.20.0.2"
    record = hyperv.owner_record("dev")
    assert list(hyperv_host.vms) == [record["vm_id"]]
    assert Path(record["disk"]).parent == sessions and Path(record["disk"]).exists()

    with pytest.raises(RuntimeError, match="delete it first with Sandbox.delete"):
        await runtime.start(WINDOWS, "dev")

    # Somebody else's VM under the same name.
    foreign = str(uuid.uuid4())
    hyperv_host.vms[foreign] = "dev"
    hyperv_host.calls.clear()
    # From a new process, with no state file and the default cache_dir.
    await Sandbox.delete("dev")
    assert hyperv_host.vms == {foreign: "dev"}
    assert [set(values) for _, values in hyperv_host.calls] == [{"vm_id"}]
    assert [p.name for p in sessions.iterdir()] == ["dev.vhdx"]
    assert old.read_text() == "precious"
    assert hyperv.owner_record("dev") is None


@pytest.mark.parametrize("step", ["-Differencing", "New-VM ", "Set-VM ", "Start-VM "])
async def test_a_failed_hyperv_start_leaves_nothing(hyperv_host, step):
    old = hyperv_host.cache / "sessions" / "dev.vhdx"
    old.write_text("precious")
    hyperv_host.fail = step
    with pytest.raises(RuntimeError, match="boom"):
        await HyperVRuntime(cache_dir=hyperv_host.cache).start(WINDOWS, "dev")
    assert hyperv_host.vms == {}
    assert list(old.parent.iterdir()) == [old]
    assert hyperv.owner_record("dev") is None


async def test_a_failed_hyperv_removal_keeps_the_record(hyperv_host):
    runtime = HyperVRuntime(cache_dir=hyperv_host.cache)
    await runtime.start(WINDOWS, "dev")
    hyperv_host.fail = "Remove-VM "
    with pytest.raises(RuntimeError, match="boom"):
        await runtime.stop("dev")
    assert Path(hyperv.owner_record("dev")["disk"]).exists()


async def test_hyperv_without_a_recorded_id_deletes_no_vm(hyperv_host):
    disk = hyperv_host.cache / "sessions" / "dev-1.vhdx"
    disk.write_text("disk")
    hyperv._claim("dev", disk)
    with pytest.raises(RuntimeError, match="already exists"):
        hyperv._claim("dev", disk)
    vm_id = str(uuid.uuid4())
    hyperv_host.vms[vm_id] = "dev"
    with pytest.raises(RuntimeError, match="no record of its Id"):
        await HyperVRuntime().stop("dev")
    assert hyperv_host.vms and disk.exists()
    hyperv_host.vms.clear()
    await HyperVRuntime().stop("dev")
    assert not disk.exists()


async def test_hyperv_image_builds_use_their_own_vm_and_disk(hyperv_host, monkeypatch, tmp_path):
    (hyperv_host.cache / f"base-windows-11-{BASE_REVISION}.vhdx").unlink()
    build = hyperv_host.cache / "build"
    build.mkdir()
    old = build / "build-disk.vhdx"
    old.write_text("precious")
    foreign = str(uuid.uuid4())
    hyperv_host.vms[foreign] = "cua-hyperv-build"
    monkeypatch.setattr(hyperv, "download_windows_iso", lambda *a: tmp_path / "it's; calc.iso")
    monkeypatch.setattr(hyperv, "create_unattend_iso", lambda *a, **k: tmp_path / "u.iso")
    runtime = HyperVRuntime(cache_dir=hyperv_host.cache, switch_name="s'; calc; '")

    hyperv_host.fail = "Start-VM "
    with pytest.raises(RuntimeError, match="boom"):
        await runtime._ensure_base_image()
    assert hyperv_host.vms == {foreign: "cua-hyperv-build"}
    assert list(build.iterdir()) == [old]

    hyperv_host.fail = None
    base = await runtime._ensure_base_image()
    assert base.read_text() == "disk"
    assert hyperv_host.vms == {foreign: "cua-hyperv-build"}
    assert list(build.iterdir()) == [old] and old.read_text() == "precious"
    assert not any("calc" in script for script, _ in hyperv_host.calls)


async def test_an_image_version_cannot_leave_the_cache(hyperv_host):
    with pytest.raises(ValueError, match="Invalid image version"):
        await HyperVRuntime(cache_dir=hyperv_host.cache)._ensure_base_image("../../x")


async def test_hyperv_cache_dir_tracks_cua_home_and_patch(hyperv_host, monkeypatch, tmp_path):
    runtime = HyperVRuntime()
    home1 = tmp_path / "home1"
    home2 = tmp_path / "home2"
    monkeypatch.setenv("CUA_HOME", str(home1))
    assert runtime.cache_dir == home1 / "cua-sandbox" / "hyperv"
    assert hyperv._cache_dir() == home1 / "cua-sandbox" / "hyperv"

    monkeypatch.setenv("CUA_HOME", str(home2))
    assert runtime.cache_dir == home2 / "cua-sandbox" / "hyperv"
    (home2 / "cua-sandbox" / "hyperv").mkdir(parents=True)
    (home2 / "cua-sandbox" / "hyperv" / f"base-windows-11-{BASE_REVISION}.vhdx").write_text("base")
    await runtime.start(WINDOWS, "dev")
    record = hyperv.owner_record("dev")
    assert record is not None
    assert Path(record["disk"]).is_relative_to(home2 / "cua-sandbox" / "hyperv" / "sessions")
    assert (home2 / "cua-sandbox" / "hyperv-vms" / "dev.json").exists()

    patched = tmp_path / "patched-hyperv"
    monkeypatch.setattr(hyperv, "CACHE_DIR", patched)
    assert runtime.cache_dir == patched

    explicit = tmp_path / "explicit-hyperv"
    assert HyperVRuntime(cache_dir=explicit).cache_dir == explicit


async def test_hyperv_guards_writes_under_real_cua_home(hyperv_host, monkeypatch, tmp_path):
    fake_real = tmp_path / "fake-real-cua"
    monkeypatch.setattr("cua_sandbox._paths.real_cua_home", lambda: fake_real)
    monkeypatch.setenv("CUA_HOME", str(fake_real))

    runtime = HyperVRuntime()
    with pytest.raises(PermissionError, match="real ~/.cua"):
        await runtime._resolve_backing_disk(WINDOWS)
    with pytest.raises(PermissionError, match="real ~/.cua"):
        await runtime._ensure_base_image("11")
    with pytest.raises(PermissionError, match="real ~/.cua"):
        hyperv._create_diff_vhdx(
            tmp_path / "parent.vhdx", fake_real / "cua-sandbox" / "hyperv" / "sessions" / "a.vhdx"
        )
    with pytest.raises(PermissionError, match="real ~/.cua"):
        await runtime._build_user_layer(
            WINDOWS.run("echo hi"),
            tmp_path / "base.vhdx",
            fake_real / "cua-sandbox" / "hyperv" / "user-1.vhdx",
            {},
        )
    assert not fake_real.exists()
    assert hyperv_host.calls == []


@pytest.mark.parametrize(
    "raw",
    [
        b"",
        b"{",
        b"not json",
        b"[]",
        b'"dev"',
        b"123",
        b"null",
        b"{}",
        b'{"vm_id": null, "disk": "x.vhdx"}',
        b'{"name": 123}',
        b"\xff\xfe",
    ],
)
async def test_hyperv_corrupt_owner_record_fails_closed(hyperv_host, raw):
    path = hyperv._record_path("dev")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(raw)
    vm_id = str(uuid.uuid4())
    hyperv_host.vms[vm_id] = "dev"

    runtime = HyperVRuntime(cache_dir=hyperv_host.cache)
    with pytest.raises(RuntimeError, match="Hyper-V ownership record"):
        hyperv.owner_record("dev")
    with pytest.raises(RuntimeError, match="Hyper-V ownership record"):
        await runtime.start(WINDOWS, "dev")
    with pytest.raises(RuntimeError, match="Hyper-V ownership record"):
        await runtime.stop("dev")
    assert path.read_bytes() == raw
    assert hyperv_host.vms == {vm_id: "dev"}
    assert hyperv_host.calls == []


HOSTILE_VALUES = [
    "a'; New-Item PWNED; '",
    'a"; New-Item PWNED; "',
    "$(New-Item PWNED)",
    "`$(New-Item PWNED)`",
    "a | New-Item PWNED",
    "a\nNew-Item PWNED\n",
    "& { New-Item PWNED }",
    "\u2019; New-Item PWNED; \u2019",  # PowerShell reads a curly quote as a quote
    "$env:PATH",
]


@pytest.mark.parametrize("value", HOSTILE_VALUES)
def test_powershell_values_stay_out_of_the_script(monkeypatch, value):
    runs = []

    def run(cmd, **kwargs):
        runs.append((cmd, kwargs["env"]))
        return subprocess.CompletedProcess(cmd, 0, str(uuid.uuid4()), "")

    monkeypatch.setattr(subprocess, "run", run)
    runtime = HyperVRuntime()
    for switch, disk in (("Default Switch", "disk.vhdx"), (value, value)):
        runtime._create_vm("dev", Path(disk), memory_mb=1, switch_name=switch)
    (safe, _), (hostile, env) = runs
    assert hostile == safe
    assert env["CUA_PS_SWITCH"] == value and env["CUA_PS_DISK"] == str(Path(value))
    assert env["PATH"] == os.environ["PATH"]


@pytest.mark.skipif(
    os.name != "posix" or not shutil.which("pwsh"), reason="needs PowerShell (pwsh)"
)
def test_powershell_reads_values_as_data(monkeypatch, tmp_path):
    """The real PowerShell gets every value unchanged and runs none of it."""
    (tmp_path / "powershell").symlink_to(shutil.which("pwsh"))
    monkeypatch.setenv("PATH", f"{tmp_path}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.chdir(tmp_path)
    values = {f"v{i}": value for i, value in enumerate(HOSTILE_VALUES)}
    script = "function Show { param($Value) ConvertTo-Json -Compress $Value }; " + "; ".join(
        f"Show -Value $env:CUA_PS_V{i}" for i in range(len(values))
    )
    out = hyperv._ps(script, **values)
    assert [json.loads(line) for line in out.splitlines()] == HOSTILE_VALUES
    assert not (tmp_path / "PWNED").exists()
    with pytest.raises(RuntimeError, match="PowerShell error"):
        hyperv._ps("Get-Item $env:CUA_PS_PATH_; 'unreached'", path_="/no/such/file")
