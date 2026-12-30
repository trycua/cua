"""The QEMU command lines of every launcher: loopback listeners, no monitor,
explicit formats, escaped paths, no shell."""

from __future__ import annotations

import dataclasses
import gzip
import hashlib
import json
import os
import re
import stat
import subprocess
from pathlib import Path

import pytest
from cua_sandbox import sandbox_state
from cua_sandbox._names import validate_sandbox_name
from cua_sandbox._qemu_args import (
    opt_value,
    win_to_wsl,
    wsl_to_win,
)
from cua_sandbox.builder import overlay
from cua_sandbox.image import Image
from cua_sandbox.registry import qemu_builder
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime._qemu_process import QemuProcesses
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime, QEMUWSL2Runtime

from ._disks import FakeProcesses, fake_qemu_img_create, qcow2

NASTY = "a,file=b,$(id);'x"
BAD_NAMES = ["", "a,b", "a b", "$(id)", "a;b", "../a", "-a", ".a", "a/b", "a'b", "a\n", "x" * 65]


def check_argv(cmd: list[str]) -> None:
    """What holds for every QEMU command line."""
    values = [cmd[i + 1] for i, arg in enumerate(cmd) if arg == "-vnc"]
    assert len(values) == 1 and re.fullmatch(r"127\.0\.0\.1:\d+", values[0]), values
    assert cmd.count("-monitor") == 1 and cmd[cmd.index("-monitor") + 1] == "none"
    assert not any("0.0.0.0" in arg or "pkill" in arg for arg in cmd)
    assert "-cdrom" not in cmd and "-hda" not in cmd
    for arg in cmd:
        for forward in re.findall(r"hostfwd=[^,]*", arg):
            assert forward.startswith("hostfwd=tcp:127.0.0.1:"), forward
    # Slirp maps 10.0.2.2 in the guest to this host's loopback: only the display
    # and the port forwards may listen there, never QMP or another control socket.
    assert not any(re.search(r"tcp:|telnet:|host=", arg.replace("hostfwd=tcp:", "")) for arg in cmd)
    for i, arg in enumerate(cmd):
        if arg == "-drive":
            options = re.split(r"(?<!,),(?!,)", cmd[i + 1])
            assert [o for o in options if o in ("format=raw", "format=qcow2")], cmd[i + 1]
            assert len([o for o in options if o.startswith("file=")]) == 1, cmd[i + 1]


def check_qmp(cmd: list[str]) -> Path:
    """QMP listens on a UNIX socket in a private directory; call it at launch."""
    [value] = [cmd[i + 1] for i, arg in enumerate(cmd) if arg == "-qmp"]
    match = re.fullmatch(r"unix:(/.*),server=on,wait=off", value)
    assert match and not re.search(r"(?<!,),(?!,)", match[1].replace(",,", "")), value
    path = Path(match[1].replace(",,", ","))
    assert len(os.fsencode(path)) < 104, path
    info = path.parent.lstat()
    assert stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
    assert info.st_uid == os.getuid() and list(path.parent.iterdir()) == []
    return path


@pytest.fixture
def host(monkeypatch, tmp_path):
    """Fake launches on this host and in WSL; ``host.launched`` are the argvs."""
    procs = FakeProcesses(tmp_path / "wsl-home")
    procs.launched = []
    procs.sockets = []
    procs.all = []
    states: dict[str, dict] = {}

    def run(cmd, **_):
        assert isinstance(cmd, list)
        procs.all.append(cmd)
        in_wsl = cmd[:2] == ["wsl", "--exec"]
        inner = cmd[2:] if in_wsl else cmd
        out, err = "", ""
        if "-qmp" in inner:
            procs.sockets.append(check_qmp(inner))
        if "-daemonize" in inner:
            procs.launched.append(inner)
            procs.launch(inner)
        elif in_wsl:
            try:
                out = procs.wsl(inner)
            except RuntimeError as exc:
                err = str(exc)
        elif "create" in cmd:
            fake_qemu_img_create(cmd)
        return subprocess.CompletedProcess(cmd, 1 if err else 0, out, err)

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setenv("CUA_HOME", str(tmp_path / "home"))
    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(overlay, "_qemu_img", lambda: "qemu-img")
    monkeypatch.setattr("platform.system", lambda: "Linux")
    monkeypatch.setattr("platform.machine", lambda: "x86_64")
    monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_bin", lambda self: "qemu-system-x86_64")
    monkeypatch.setattr(QemuProcesses, "_command", lambda self, pid: procs.commands.get(pid))
    monkeypatch.setattr(QemuProcesses, "_signal", lambda self, pid, force: procs.signal(pid))
    monkeypatch.setattr(sandbox_state, "save", lambda name, **kw: states.update({name: kw}))
    monkeypatch.setattr(sandbox_state, "load", lambda name: states.get(name))
    monkeypatch.setattr(sandbox_state, "update", lambda name, **kw: states[name].update(kw))
    monkeypatch.setattr(sandbox_state, "delete", lambda name: None)

    async def ready(self, info, timeout=120):
        return True

    monkeypatch.setattr(QEMUBaremetalRuntime, "is_ready", ready)
    monkeypatch.setattr(QEMUBaremetalRuntime, "_send_boot_key", ready)

    async def loaded(*_args):
        return None

    monkeypatch.setattr(QEMUBaremetalRuntime, "_restore_snapshot", loaded)
    monkeypatch.setattr(QEMUBaremetalRuntime, "_drop_snapshot", loaded)
    return procs


def _disk(tmp_path: Path, name: str = f"{NASTY}.qcow2") -> Path:
    disk = tmp_path / name
    disk.write_bytes(b"raw" if name.endswith(".iso") else qcow2())
    return disk


def _without_launch_paths(cmd: list[str]) -> list[str]:
    """``cmd`` without the socket and the pidfile, which are new for every launch."""
    return [arg for i, arg in enumerate(cmd) if cmd[i - 1] not in ("-qmp", "-pidfile")]


@pytest.mark.parametrize("os_type", ["linux", "windows", "android"])
@pytest.mark.parametrize("suffix", [".qcow2", ".iso"])
async def test_baremetal_start_and_resume(host, monkeypatch, tmp_path, os_type, suffix):
    firmware = tmp_path / "fw,readonly=off.fd"
    firmware.write_bytes(b"code")
    monkeypatch.setattr(qemu, "_locate_uefi_firmware", lambda _dir: (firmware, firmware))
    disk = _disk(tmp_path, f"{NASTY}{suffix}")
    image = Image.from_file(str(disk), os_type=os_type).expose(8080)
    runtime = QEMUBaremetalRuntime(extra_args=["-rtc", "base=utc"])
    started = await runtime.start(image, "vm", ephemeral=False, enable_kvm=False)
    sandbox_state.update("vm", status="suspended")
    # Another process resumes it: all it has is the state file.
    resumed = await QEMUBaremetalRuntime().resume(image, "vm")
    assert dataclasses.replace(resumed, qmp_port=started.qmp_port) == started
    assert len(host.launched) == len(set(host.sockets)) == 2
    for cmd in host.launched:
        check_argv(cmd)
        assert "-qmp" in cmd and "-pidfile" in cmd
    first, second = (_without_launch_paths(cmd) for cmd in host.launched)
    assert second == [*first, "-S"]
    if suffix == ".iso":
        assert any(f"file={opt_value(disk)}," in arg for arg in first)
    else:
        assert not any(opt_value(disk) in arg for arg in first)
    await runtime.stop("vm")
    assert not any(socket.parent.exists() for socket in host.sockets)


async def test_android_x86_forwards_its_exposed_ports(host, tmp_path):
    image = Image.from_file(str(_disk(tmp_path)), os_type="android").expose(8080).expose(8000)
    info = await QEMUBaremetalRuntime().start(image, "vm")
    [cmd] = host.launched
    [netdev] = [arg for arg in cmd if arg.startswith("user,")]
    assert info.guest_server_port == 8000
    assert info.exposed_ports == {8080: info.exposed_ports[8080], 8000: info.api_port}
    # One forward each: a second one on the same host port stops QEMU.
    forwards = [part for part in netdev.split(",") if part.startswith("hostfwd=")]
    assert forwards == [
        f"hostfwd=tcp:127.0.0.1:{info.api_port}-:8000",
        f"hostfwd=tcp:127.0.0.1:{info.api_port + 1}-:5555",
        f"hostfwd=tcp:127.0.0.1:{info.exposed_ports[8080]}-:8080",
    ]


async def test_an_exposed_port_leaves_the_adb_port_of_android_alone(host, monkeypatch, tmp_path):
    ports = iter(range(9001, 9100))
    monkeypatch.setattr("cua_sandbox.runtime.docker._find_free_port", lambda *_: next(ports))
    image = Image.from_file(str(_disk(tmp_path)), os_type="android").expose(9001)
    info = await QEMUBaremetalRuntime().start(image, "vm", api_port=9000)
    assert info.exposed_ports == {9001: 9002}


async def test_aarch64_paths_are_escaped(host, monkeypatch, tmp_path):
    code = tmp_path / "code,x=y.fd"
    code.write_bytes(b"code")
    template = tmp_path / "vars.fd"
    template.write_bytes(b"vars")
    monkeypatch.setattr(qemu, "_locate_uefi_firmware", lambda _dir, _arch: (code, template))
    monkeypatch.setattr(qemu, "_create_qcow2_efivars", lambda _t, dest: dest.write_bytes(qcow2()))
    disk = _disk(tmp_path, f"{NASTY}.iso")
    await QEMUBaremetalRuntime(arch="aarch64").start(
        Image.from_file(str(disk), os_type="linux"), "vm"
    )
    [cmd] = host.launched
    check_argv(cmd)
    assert len(host.sockets) == 1


@pytest.mark.parametrize("os_type", ["linux", "windows"])
async def test_wsl2_start(host, monkeypatch, tmp_path, os_type):
    monkeypatch.setattr(
        qemu, "_locate_uefi_firmware_in", lambda _exists: ("/usr/share/c.fd", "/usr/share/v.fd")
    )
    disk = _disk(tmp_path)
    runtime = QEMUWSL2Runtime(extra_args=["-device", "x y;$(id)"])
    await runtime.start(Image.from_file(str(disk), os_type=os_type), "vm")
    [cmd] = host.launched
    check_argv(cmd)
    [drive] = [arg for arg in cmd if arg.endswith(",format=qcow2,if=virtio")]
    assert "/sessions/vm-" in drive and opt_value(disk) not in drive
    assert cmd[-2:] == ["-device", "x y;$(id)"]
    await runtime.stop("vm")
    assert host.commands == {} and len(host.signalled) == 1
    # Programs run directly: a file name is always one argument of its own.
    assert all(c[:2] == ["wsl", "--exec"] or c[1] == "create" for c in host.all)
    assert not {"bash", "sh", "-c"} & {arg for c in host.all for arg in c}


async def test_wsl2_forwards_the_agent_and_the_exposed_ports(host, monkeypatch, tmp_path):
    from cua_sandbox.runtime import docker

    monkeypatch.setattr(docker, "_find_free_port", lambda start: start + 1)
    monkeypatch.setattr(qemu, "_find_free_vnc_display", lambda start=0: start + 7)
    image = Image.from_file(str(_disk(tmp_path)), os_type="linux", agent_type="osworld")
    info = await QEMUWSL2Runtime(api_port=9000).start(image.expose(8080), "vm")
    [cmd] = host.launched
    assert re.findall(r"hostfwd=[^,]*", cmd[cmd.index("-netdev") + 1]) == [
        "hostfwd=tcp:127.0.0.1:9001-:5000",
        "hostfwd=tcp:127.0.0.1:8081-:8080",
    ]
    assert (info.api_port, info.guest_server_port, info.vnc_port) == (9001, 5000, 5907)
    assert info.exposed_ports == {8080: 8081} and info.agent_type == "osworld"


@pytest.mark.parametrize("runtime_class", [QEMUBaremetalRuntime, QEMUWSL2Runtime])
async def test_deleting_a_persistent_vm_deletes_its_own_disk(
    host, monkeypatch, tmp_path, runtime_class
):
    from cua_sandbox import Sandbox

    monkeypatch.setattr(
        qemu, "_locate_uefi_firmware_in", lambda _exists: ("/usr/share/c.fd", "/usr/share/v.fd")
    )
    firmware = tmp_path / "fw.fd"
    firmware.write_bytes(b"code")
    monkeypatch.setattr(qemu, "_locate_uefi_firmware", lambda _dir: (firmware, firmware))
    disk = _disk(tmp_path)
    disk.with_suffix(".efivars.fd").write_bytes(b"boot entries")
    image = Image.from_file(str(disk), os_type="windows")
    sandbox = await Sandbox.create(
        image, local=True, name="vm", runtime=runtime_class(), telemetry_enabled=False
    )
    await sandbox.disconnect()
    sessions = overlay.images_dir() / "sessions"
    assert {path.suffix for path in sessions.iterdir()} == {".qcow2", ".fd"}

    await Sandbox.delete("vm", local=True)
    assert list(sessions.iterdir()) == []
    assert disk.exists() and disk.with_suffix(".efivars.fd").exists()


@pytest.mark.parametrize("ephemeral", [True, False])
@pytest.mark.parametrize("via", ["from_file", "disk_path"])
@pytest.mark.parametrize("runtime_class", [QEMUBaremetalRuntime, QEMUWSL2Runtime])
async def test_a_callers_disk_is_only_a_backing_file(host, tmp_path, runtime_class, via, ephemeral):
    disk = _disk(tmp_path)
    original = disk.read_bytes()
    if via == "from_file":
        image, opts = Image.from_file(str(disk), os_type="linux"), {}
    else:
        image, opts = Image.linux(kind="vm"), {"disk_path": str(disk)}
    runtime = runtime_class(**({"use_sdk": False} if runtime_class is QEMUBaremetalRuntime else {}))
    # An ephemeral name that is used again gets a new overlay.
    names = ["vm", "vm" if ephemeral else "vm-2"]
    for name in names:
        await runtime.start(image, name, ephemeral=ephemeral, **opts)
    drives = [cmd[cmd.index("-drive") + 1] for cmd in host.launched]
    assert len(set(drives)) == 2
    for drive in drives:
        booted = Path(re.search(r"file=(.*),format=qcow2", drive)[1].replace(",,", ","))
        assert booted.parent == overlay.images_dir().resolve() / "sessions"
        backing = Path(overlay.read_header(booted).backing)
        assert backing != booted and backing.samefile(disk)
    for name in names:
        await runtime.stop(name)
    assert disk.read_bytes() == original


@pytest.mark.parametrize("name", BAD_NAMES)
async def test_unsafe_sandbox_names_are_refused_everywhere(host, tmp_path, name):
    image = Image.from_file(str(_disk(tmp_path)), os_type="linux")
    for runtime in (QEMUBaremetalRuntime(), QEMUWSL2Runtime()):
        with pytest.raises(ValueError, match="Invalid sandbox name"):
            await runtime.start(image, name)
        with pytest.raises(ValueError, match="Invalid sandbox name"):
            await runtime.stop(name)
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        await QEMUBaremetalRuntime().resume(image, name)
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        overlay.session_overlay_path(name)
    assert host.all == []


def test_sandbox_names_and_path_helpers():
    for name in ("a", "cua-build-0a1b", "My_vm.2", "x" * 64):
        assert validate_sandbox_name(name) == name
    assert opt_value(Path("/a,b,,c")) == "/a,,b,,,,c"
    assert win_to_wsl(r"C:\a\b") == "/mnt/c/a/b" and wsl_to_win("/mnt/c/a/b") == "C:/a/b"
    assert wsl_to_win("/home/x") == "/home/x"


def test_the_vnc_probe_binds_loopback(monkeypatch):
    import socket

    bound = []

    class Socket:
        def __enter__(self):
            return self

        def __exit__(self, *_):
            pass

        def bind(self, address):
            bound.append(address)

    monkeypatch.setattr(socket, "socket", lambda *_: Socket())
    assert qemu._find_free_vnc_display(3) == 3
    assert bound == [("127.0.0.1", 5903)]


# -- Windows image builder ----------------------------------------------------


@pytest.fixture
def builder(host, monkeypatch, tmp_path):
    work = tmp_path / NASTY
    work.mkdir()
    prefix = tmp_path / "qemu"
    (prefix / "share").mkdir(parents=True)
    (prefix / "share" / "edk2-x86_64-code.fd").write_bytes(b"code")
    isos = [work / f"{n}.iso" for n in ("windows", "virtio", "unattend")]
    for iso in isos:
        iso.write_bytes(b"iso")
    monkeypatch.setattr(qemu_builder, "download_windows_iso", lambda *a: isos[0])
    monkeypatch.setattr(qemu_builder, "download_virtio_iso", lambda *a: isos[1])
    monkeypatch.setattr(qemu_builder, "create_unattend_iso", lambda *a, **k: isos[2])
    monkeypatch.setattr(qemu_builder, "create_qcow2", lambda path, _size: path.write_bytes(qcow2()))
    which = {"swtpm": "/usr/bin/swtpm"}
    monkeypatch.setattr(qemu_builder.shutil, "which", which.get)
    popens: list[tuple[list[str], dict]] = []

    class Popen:
        """QEMU: it runs until it gets ``system_powerdown``."""

        pid, returncode = 4242, None
        exit_code = 0

        def __init__(self, cmd, **kwargs):
            self.cmd = cmd
            self.terminated = False
            self.killed = False
            self.waits: list[float | None] = []
            if "-qmp" in cmd:
                host.sockets.append(check_qmp(cmd))
                host.qemu = self
            elif cmd and cmd[0] == "swtpm":
                host.swtpm = self
            popens.append((cmd, kwargs))

        def poll(self):
            return self.returncode

        def terminate(self):
            self.terminated = True
            self.returncode = 0  # as QEMU does on SIGTERM

        def kill(self):
            self.killed = True
            self.returncode = -9

        def wait(self, timeout=None):
            self.waits.append(timeout)
            return self.returncode

        def communicate(self):
            self.returncode = self.exit_code if self.returncode is None else self.returncode
            return None, b"qemu says no"

    host.qmp = []

    def send(_send, command, arguments=None):
        host.qmp.append(command)
        if command == "system_powerdown" and host.obeys_acpi:
            host.qemu.returncode = Popen.exit_code
        return True

    class Thread:
        """Runs the monitor to its end before QEMU is waited for."""

        def __init__(self, target, **_):
            self.start = target
            self.joined: list[float | None] = []
            host.monitor = self

        def join(self, timeout=None):
            self.joined.append(timeout)

    host.popen, host.obeys_acpi = Popen, True
    monkeypatch.setattr("time.sleep", lambda _s: None)
    monkeypatch.setattr(qemu_builder, "_qmp_sent", send)
    monkeypatch.setattr(qemu_builder, "_guest_daemon_answers", lambda _port: True)
    monkeypatch.setattr(qemu_builder.subprocess, "Popen", Popen)
    monkeypatch.setattr("threading.Thread", Thread)
    config = qemu_builder.QEMUImageConfig(qemu_bin=str(prefix / "qemu-system-x86_64"))
    return config, work, isos, popens


def test_the_windows_builder_command(host, builder):
    config, work, _isos, popens = builder
    qemu_builder.build_image(config, work_dir=work)
    [(swtpm, kwargs), (cmd, _)] = popens
    check_argv(cmd)
    tpm_dir = kwargs["cwd"]
    assert tpm_dir.name == "tpm" and tpm_dir.parent.parent == work.absolute()
    assert tpm_dir.parent.name.endswith(".partial")
    assert "--terminate" in swtpm
    assert f"socket,id=chrtpm,path={opt_value(tpm_dir / 'swtpm-sock')}" in cmd
    assert not any(NASTY in arg for arg in swtpm)
    assert not tpm_dir.exists() and not (work / "tpm").exists()
    assert host.swtpm.terminated
    assert host.monitor.joined == [15]
    [socket] = host.sockets
    assert not socket.parent.exists()


def test_the_windows_builder_command_on_windows(host, builder, monkeypatch):
    config, work, _isos, popens = builder
    monkeypatch.setattr("platform.system", lambda: "Windows")
    monkeypatch.setenv("CUA_QEMU_ACCEL", "tcg")
    qemu_builder.build_image(config, work_dir=work)
    [(cmd, _)] = popens
    check_argv(cmd)
    [socket] = host.sockets
    assert not socket.parent.exists()


def test_the_socket_is_removed_when_the_install_fails(host, builder):
    config, work, _isos, _popens = builder
    config.tpm = False
    host.popen.exit_code = 1
    with pytest.raises(RuntimeError, match="exit code 1: qemu says no"):
        qemu_builder.build_image(config, work_dir=work)
    [socket] = host.sockets
    assert not socket.parent.exists()


@pytest.mark.parametrize("isos_cached", [False, True])
def test_the_windows_builder_command_in_wsl2(host, builder, monkeypatch, isos_cached):
    config, work, _isos, popens = builder
    wsl = qemu_builder._wsl

    def run(args):
        if args[0] == "test" and not isos_cached:
            raise subprocess.CalledProcessError(1, args)
        return wsl(args)

    monkeypatch.setattr(qemu_builder, "_wsl", run)
    qemu_builder.build_image(
        qemu_builder.QEMUImageConfig(qemu_bin=config.qemu_bin, tpm=False),
        work_dir=work,
        use_wsl2=True,
    )
    [(cmd, _)] = popens
    assert cmd[:3] == ["wsl", "--exec", "qemu-system-x86_64"]
    check_argv(cmd)
    assert "-enable-kvm" in cmd and cmd[cmd.index("-cpu") + 1] == "host"
    [socket] = host.sockets
    assert not socket.parent.exists()
    copies = [c[-2:] for c in host.all if "cp" in c]
    # disk, efivars, unattend ISO, the two ISOs that are kept, and the disk back
    assert len(copies) == (4 if isos_cached else 6)
    assert copies[-1] == copies[0][::-1]
    staged = Path(copies[0][0])
    assert staged.name == "disk.qcow2" and staged.parent.parent == work.resolve()
    # What later builds reuse gets its name when it is complete; the rest goes.
    moved = {c[-2] for c in host.all if "mv" in c}
    [removed] = [
        c[c.index("--") + 1 :] for c in host.all if c[2:4] == ["rm", "-f"] and "sock" not in c[-1]
    ]
    assert len(moved) == (0 if isos_cached else 2)
    assert set(removed) == {dst for _, dst in copies[:-1]}
    assert not {"bash", "sh", "-c"} & {arg for c in host.all for arg in c}


def test_the_windows_builder_refuses_a_disk_posing_as_an_iso(host, builder):
    config, work, isos, popens = builder
    isos[0].write_bytes(qcow2())
    with pytest.raises(ValueError, match="ISO"):
        qemu_builder.build_image(config, work_dir=work)
    assert popens == [] and host.all == []


def _left(work: Path) -> set[str]:
    return {p.name for p in work.iterdir()}


@pytest.mark.parametrize("problem", ["daemon", "acpi", "exit", "damaged", "interrupt"])
def test_a_failed_build_leaves_no_disk(host, builder, monkeypatch, problem):
    config, work, _isos, _popens = builder
    config.tpm = False
    expected: tuple[type[BaseException], str] = (RuntimeError, "")
    if problem == "daemon":
        monkeypatch.setattr(qemu_builder, "_guest_daemon_answers", lambda _port: False)
        expected = (RuntimeError, "did not answer")
    elif problem == "acpi":
        host.obeys_acpi = False
        expected = (RuntimeError, "did not shut down")
    elif problem == "exit":
        monkeypatch.setattr(host.popen, "poll", lambda self: 0)
        expected = (RuntimeError, "exited before")
    elif problem == "damaged":

        def qemu_img(*args):
            raise subprocess.CalledProcessError(2, args, stderr=b"3 errors")

        monkeypatch.setattr(qemu_builder, "_qemu_img", qemu_img)
        expected = (RuntimeError, "damaged: 3 errors")
    else:

        def interrupted(self):
            raise KeyboardInterrupt

        monkeypatch.setattr(host.popen, "communicate", interrupted)
        monkeypatch.setattr(host.popen, "wait", lambda self, timeout=None: 0, raising=False)
        expected = (KeyboardInterrupt, "")
    # What an older version left when it was interrupted: no config, so not complete.
    (work / "disk.qcow2").write_bytes(b"existing")
    before = _left(work)

    with pytest.raises(expected[0], match=expected[1]):
        qemu_builder.build_image(config, work_dir=work)

    assert _left(work) == before
    assert (work / "disk.qcow2").read_bytes() == b"existing"


def test_an_interrupted_install_stops_its_qemu(host, builder, monkeypatch):
    config, work, _isos, _popens = builder
    config.tpm = False
    waits, killed = [], []

    def interrupted(self):
        raise KeyboardInterrupt

    def wait(self, timeout=None):
        waits.append(timeout)
        if timeout is not None:
            raise subprocess.TimeoutExpired("qemu", timeout)

    monkeypatch.setattr(host.popen, "communicate", interrupted)
    monkeypatch.setattr(host.popen, "wait", wait, raising=False)
    monkeypatch.setattr(host.popen, "kill", lambda self: killed.append(self), raising=False)
    with pytest.raises(KeyboardInterrupt):
        qemu_builder.build_image(config, work_dir=work)
    assert killed == [host.qemu] and waits == [10, None]
    assert host.monitor.joined == [15]


def test_acpi_timeout_sends_qmp_quit_and_escalates_to_kill(host, builder, monkeypatch):
    config, work, _isos, _popens = builder
    config.tpm = False
    host.obeys_acpi = False

    def ignore_sigterm(self):
        self.terminated = True

    def wait(self, timeout=None):
        self.waits.append(timeout)
        if timeout is not None:
            raise subprocess.TimeoutExpired("qemu", timeout)
        return self.returncode

    monkeypatch.setattr(host.popen, "terminate", ignore_sigterm)
    monkeypatch.setattr(host.popen, "wait", wait)
    with pytest.raises(RuntimeError, match="exit code -9"):
        qemu_builder.build_image(config, work_dir=work)
    assert "quit" in host.qmp
    assert host.qemu.terminated and host.qemu.killed
    assert host.qemu.waits == [10, None]
    assert host.monitor.joined == [15]
    assert not (work / "disk.qcow2").exists()


def test_phase3_skips_powerdown_if_qemu_already_exited(host, builder, monkeypatch):
    config, work, _isos, _popens = builder
    config.tpm = False

    def exit_when_ready(_port):
        host.qemu.returncode = 0
        return True

    monkeypatch.setattr(qemu_builder, "_guest_daemon_answers", exit_when_ready)
    qemu_builder.build_image(config, work_dir=work)
    assert "system_powerdown" not in host.qmp
    assert host.monitor.joined == [15]


@pytest.mark.parametrize("mode", ["ok", "error", "interrupt"])
def test_swtpm_is_stopped_and_cleaned_on_exit(host, builder, monkeypatch, mode):
    config, work, _isos, popens = builder
    config.tpm = True
    real_terminate = host.popen.terminate
    real_wait = host.popen.wait

    def terminate(self):
        if self is host.swtpm and mode == "error":
            self.terminated = True
            return
        real_terminate(self)

    def wait(self, timeout=None):
        if self is host.swtpm and mode == "error" and timeout is not None:
            self.waits.append(timeout)
            raise subprocess.TimeoutExpired("swtpm", timeout)
        return real_wait(self, timeout)

    monkeypatch.setattr(host.popen, "terminate", terminate)
    monkeypatch.setattr(host.popen, "wait", wait)
    if mode == "error":
        host.popen.exit_code = 1
        with pytest.raises(RuntimeError, match="exit code 1"):
            qemu_builder.build_image(config, work_dir=work)
        assert host.swtpm.killed and host.swtpm.waits == [10, None]
    elif mode == "interrupt":

        def interrupted(self):
            raise KeyboardInterrupt

        monkeypatch.setattr(host.popen, "communicate", interrupted)
        with pytest.raises(KeyboardInterrupt):
            qemu_builder.build_image(config, work_dir=work)
    else:
        qemu_builder.build_image(config, work_dir=work)
    [(_, kwargs), _] = popens
    assert host.swtpm.terminated
    assert not kwargs["cwd"].exists() and not (work / "tpm").exists()


def test_a_finished_build_is_private_and_used_again(host, builder):
    config, work, _isos, popens = builder
    config.tpm = False
    before = _left(work)
    disk = qemu_builder.build_image(config, work_dir=work)
    assert _left(work) == before | {"disk.qcow2", "config.json"}
    assert disk.read_bytes() == qcow2()
    if os.name == "posix":
        assert stat.S_IMODE(disk.stat().st_mode) == 0o600
    [(cmd, _)] = popens
    [drive] = [arg for arg in cmd if "id=disk0" in arg]
    assert ".partial/disk.qcow2" in drive
    assert qemu_builder.build_image(config, work_dir=work) == disk
    assert len(popens) == 1


# -- pull_qemu_image ----------------------------------------------------------


REPO = "example/n"


@pytest.fixture
def registry(monkeypatch, tmp_path):
    """A registry on this machine that the real oras client talks to."""
    import re
    import threading
    from functools import partial
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    from types import SimpleNamespace
    from urllib.parse import parse_qs, urlsplit

    import oras.provider

    store = SimpleNamespace(blobs={}, manifests={}, requests=[])

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_args):
            pass

        def reply(self, status, body=b"", **headers):
            self.send_response(status)
            for key, value in {"Content-Length": str(len(body)), **headers}.items():
                self.send_header(key, value)
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def handle_request(self):
            data = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            url = urlsplit(self.path)
            store.requests.append((self.command, url.path))
            match = re.fullmatch(rf"/v2/{REPO}/(blobs|manifests)/(.*)", url.path)
            if not match:
                return self.reply(404)
            kind, key = match.groups()
            if self.command == "POST":
                return self.reply(202, Location=f"/v2/{REPO}/blobs/uploads/1")
            if self.command == "PUT":
                if kind == "blobs":
                    key = parse_qs(url.query)["digest"][0]
                getattr(store, kind)[key] = data
                return self.reply(201)
            found = getattr(store, kind).get(key)
            return self.reply(404) if found is None else self.reply(200, found)

        do_GET = do_HEAD = do_POST = do_PUT = handle_request

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True)
    thread.start()
    monkeypatch.setenv("HOME", str(tmp_path / "home"))  # no registry logins of this user
    monkeypatch.setenv("CUA_HOME", str(tmp_path / "home"))
    monkeypatch.setattr("cua_sandbox.registry.cache.CACHE_ROOT", tmp_path / "cache")
    monkeypatch.setattr(oras.provider, "Registry", partial(oras.provider.Registry, insecure=True))
    store.host = f"127.0.0.1:{server.server_port}"
    store.ref = f"{store.host}/{REPO}"
    yield store
    server.shutdown()
    server.server_close()
    thread.join()


def _sha256(data: bytes) -> str:
    return f"sha256:{hashlib.sha256(data).hexdigest()}"


def _publish_disk(registry, data: bytes, reference: str = "t") -> str:
    """Put a one-layer disk image in the registry; returns its manifest digest."""
    from cua_sandbox.registry.media_types import QEMU_DISK

    registry.blobs[_sha256(data)] = data
    layer = {"mediaType": QEMU_DISK, "digest": _sha256(data), "size": len(data)}
    manifest = json.dumps({"layers": [layer]}).encode()
    registry.manifests[reference] = registry.manifests[_sha256(manifest)] = manifest
    return _sha256(manifest)


@pytest.mark.parametrize("good", [True, False])
def test_a_pulled_disk_is_checked_before_it_is_kept(registry, tmp_path, good):
    from ._disks import overlay_of

    data = qcow2() if good else overlay_of("/etc/passwd", "raw")
    _publish_disk(registry, data)
    dest = tmp_path / "dest"
    if good:
        assert qemu_builder.pull_qemu_image(f"{registry.ref}:t", dest)[1].read_bytes() == data
    else:
        with pytest.raises(ValueError, match="backing file"):
            qemu_builder.pull_qemu_image(f"{registry.ref}:t", dest)
        assert list(dest.iterdir()) == []


def test_a_pushed_image_can_be_pulled(registry, tmp_path):
    disk = tmp_path / "disk.qcow2"
    disk.write_bytes(qcow2())
    config = qemu_builder.QEMUImageConfig(guest_os="linux", version="24.04")
    qemu_builder.push_image(disk, f"{registry.ref}:v1", config)

    pulled_config, pulled = qemu_builder.pull_qemu_image(f"{registry.ref}:v1")
    assert pulled.read_bytes() == qcow2()
    assert pulled_config == config
    assert pulled.is_relative_to(tmp_path / "cache")

    before = len(registry.requests)
    assert qemu_builder.pull_qemu_image(f"{registry.ref}:v1") == (config, pulled)
    assert len(registry.requests) == before  # served from the cache


def test_a_registry_cannot_name_the_program_that_runs(registry, tmp_path):
    disk = tmp_path / "disk.qcow2"
    disk.write_bytes(qcow2())
    local = qemu_builder.QEMUImageConfig(qemu_bin="/home/alice/qemu")
    qemu_builder.push_image(disk, f"{registry.ref}:v1", local)
    assert not any(b"alice" in blob for blob in registry.blobs.values())

    config = json.dumps({"version": "10", "qemu_bin": "/tmp/evil"}).encode()
    registry.blobs[_sha256(config)] = config
    manifest = json.loads(registry.manifests["v1"])
    manifest["config"] = {"digest": _sha256(config), "size": len(config)}
    registry.manifests["v1"] = json.dumps(manifest).encode()
    for _ in ("downloaded", "cached"):
        pulled, _disk_path = qemu_builder.pull_qemu_image(f"{registry.ref}:v1")
        assert (pulled.version, pulled.qemu_bin) == ("10", None)


def test_an_image_pulled_to_another_directory_is_not_in_the_cache(registry, tmp_path):
    from cua_sandbox.registry.cache import ImageCache

    _publish_disk(registry, qcow2())
    qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")
    assert ImageCache().list_images() == []
    qemu_builder.pull_qemu_image(f"{registry.ref}:t")
    assert len(ImageCache().list_images()) == 1


def test_a_push_keeps_one_part_of_the_disk_at_a_time(registry, tmp_path, monkeypatch):
    import oras.provider

    disk = tmp_path / "disk.qcow2"
    disk.write_bytes(qcow2())
    monkeypatch.setattr(qemu_builder, "CHUNK_SIZE", len(qcow2()) // 3)
    registry_class = oras.provider.Registry.func  # the fixture makes it a partial
    parts, upload = [], registry_class.upload_blob

    def recorded(self, blob, *args, **kwargs):
        parts.append(len(list(Path(blob).parent.glob("disk.part.*"))))
        return upload(self, blob, *args, **kwargs)

    monkeypatch.setattr(registry_class, "upload_blob", recorded)
    qemu_builder.push_image(disk, f"{registry.ref}:parts")
    assert len(parts) > 3
    assert max(parts) == 1
    assert qemu_builder.pull_qemu_image(f"{registry.ref}:parts")[1].read_bytes() == qcow2()


def test_a_digest_names_exactly_one_manifest(registry, tmp_path):
    from cua_sandbox.registry.cache import ImageCache

    digest = _publish_disk(registry, qcow2())
    _, disk = qemu_builder.pull_qemu_image(f"{registry.ref}:ignored@{digest}")
    assert disk.read_bytes() == qcow2()
    assert ("GET", f"/v2/{REPO}/manifests/{digest}") in registry.requests
    [image] = ImageCache().list_images()
    assert image["tag"] == digest and Path(image["path"]) == disk.parent

    other = "sha256:" + "0" * 64
    registry.manifests[other] = registry.manifests[digest]
    with pytest.raises(RuntimeError, match="is damaged"):
        qemu_builder.pull_qemu_image(f"{registry.ref}@{other}")
    assert len(ImageCache().list_images()) == 1


def test_a_missing_image_is_an_http_error(registry):
    import requests

    with pytest.raises(requests.HTTPError, match="404"):
        qemu_builder.pull_qemu_image(f"{registry.ref}:missing")


def test_a_digest_cannot_be_pushed_to(registry, tmp_path):
    disk = tmp_path / "disk.qcow2"
    disk.write_bytes(qcow2())
    with pytest.raises(ValueError, match="not to a digest"):
        qemu_builder.push_image(disk, f"{registry.ref}@{_sha256(b'')}")
    assert registry.requests == []


def test_an_invalid_reference_reaches_neither_the_registry_nor_the_disk(registry, tmp_path):
    dest = tmp_path / "dest"
    with pytest.raises(ValueError, match="Invalid image reference"):
        qemu_builder.pull_qemu_image(f"{registry.host}/example/../n:t", dest)
    assert registry.requests == [] and not dest.exists()


def _publish_parts(registry, *parts, **changes) -> None:
    """Put a disk of gzip layers in the registry: (number, total, content)."""
    from cua_sandbox.registry.media_types import QEMU_DISK_GZIP

    layers = []
    for number, total, content in parts:
        blob = gzip.compress(content)
        registry.blobs[_sha256(blob)] = blob
        layer = {
            "mediaType": QEMU_DISK_GZIP,
            "digest": _sha256(blob),
            "size": changes.get("size", len(blob)),
            "annotations": {
                "org.trycua.qemu.part.number": str(number),
                "org.trycua.qemu.part.total": str(total),
                "org.trycua.qemu.uncompressed-size": str(changes.get("unpacked", len(content))),
            },
        }
        layers.append(layer)
    registry.manifests["t"] = json.dumps({"layers": layers}).encode()


def test_a_damaged_blob_is_refused(registry, tmp_path):
    _publish_disk(registry, qcow2())
    registry.blobs[_sha256(qcow2())] = b"short"
    with pytest.raises(RuntimeError, match="is damaged"):
        qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")
    assert list((tmp_path / "dest").iterdir()) == []


def test_a_layer_that_unpacks_to_more_than_it_states_is_refused(registry, tmp_path):
    import tracemalloc

    bomb = qcow2() + bytes(64 << 20)
    _publish_parts(registry, (1, 1, bomb), unpacked=len(qcow2()))
    del bomb
    tracemalloc.start()
    try:
        with pytest.raises(RuntimeError, match="does not have the"):
            qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")
        assert tracemalloc.get_traced_memory()[1] < 16 << 20
    finally:
        tracemalloc.stop()
    assert list((tmp_path / "dest").iterdir()) == []


def test_a_disk_is_not_held_in_memory(registry, tmp_path):
    import tracemalloc

    disk = qcow2() + bytes(64 << 20)
    _publish_parts(registry, (1, 1, disk))
    tracemalloc.start()
    try:
        _, pulled = qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")
        assert tracemalloc.get_traced_memory()[1] < 16 << 20
    finally:
        tracemalloc.stop()
    assert pulled.read_bytes() == disk


@pytest.mark.parametrize(
    "changes, message",
    [({"size": 5}, "larger than 5 bytes"), ({"size": None}, "no valid size")],
)
def test_a_blob_is_no_larger_than_its_descriptor(registry, tmp_path, changes, message):
    _publish_parts(registry, (1, 1, qcow2()), **changes)
    with pytest.raises(RuntimeError, match=message):
        qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")


def test_a_disk_that_does_not_fit_is_not_downloaded(registry, tmp_path):
    _publish_parts(registry, (1, 1, qcow2()), unpacked=10**17)
    with pytest.raises(RuntimeError, match="needs 100000000000000000 bytes"):
        qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")
    assert not [path for _, path in registry.requests if "/blobs/" in path]


@pytest.mark.parametrize("numbers", [(1,), (1, 3), (1, 1), (2, 3)])
def test_a_disk_with_a_missing_or_repeated_part_is_refused(registry, tmp_path, numbers):
    _publish_parts(registry, *((n, 2, qcow2() + bytes([n])) for n in numbers))
    with pytest.raises(RuntimeError, match="is incomplete"):
        qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")


def test_the_parts_are_put_in_order(registry, tmp_path):
    _publish_parts(registry, (2, 2, b"end"), (1, 2, qcow2()))
    _, pulled = qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")
    assert pulled.read_bytes() == qcow2() + b"end"


def test_a_broken_connection_is_tried_again(registry, tmp_path, monkeypatch):
    import requests

    _publish_disk(registry, qcow2())
    real = requests.Response.iter_content
    broken = []

    def iter_content(self, size):
        if "/blobs/" in self.url and not broken:
            broken.append(self.url)
            yield b"QFI"
            raise requests.exceptions.ChunkedEncodingError("reset")
        yield from real(self, size)

    monkeypatch.setattr(requests.Response, "iter_content", iter_content)
    _, pulled = qemu_builder.pull_qemu_image(f"{registry.ref}:t", tmp_path / "dest")
    assert broken and pulled.read_bytes() == qcow2()


def test_the_package_never_kills_by_pattern():
    package = Path(qemu.__file__).parents[1]
    for module in ("runtime/qemu.py", "runtime/_qemu_process.py", "registry/qemu_builder.py"):
        source = (package / module).read_text()
        for word in ("pkill", "pgrep", "taskkill", "killpg", '"bash"', "shell=True", "0.0.0.0"):
            assert word not in source, (module, word)
