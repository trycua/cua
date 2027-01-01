"""A QEMU process is signalled only while it is verifiably the launched one."""

from __future__ import annotations

import os
import signal
import subprocess
import sys
from pathlib import Path

import pytest
from cua_sandbox import sandbox_state
from cua_sandbox.runtime import _qemu_process as process_mod
from cua_sandbox.runtime._qemu_process import (
    QemuProcesses,
    QemuProcessUnverified,
    WslQemuProcesses,
)
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime, QEMUWSL2Runtime

from ._disks import FakeProcesses


class Host(QemuProcesses):
    """Processes in a table. An ``unkillable`` host ignores every signal."""

    poll_seconds = 0

    def __init__(self, root: Path) -> None:
        super().__init__(root)
        self.table: dict[int, object] = {}
        self.signals: list[tuple[int, bool]] = []
        self.unkillable = False

    def _command(self, pid):
        value = self.table.get(pid)
        if isinstance(value, Exception):
            raise value
        return value

    def _signal(self, pid, force):
        self.signals.append((pid, force))
        if not self.unkillable:
            self.table.pop(pid, None)

    def launch(self, name: str, pid: int, text: str | None = None) -> str:
        pidfile = self.new_pidfile(name)
        Path(pidfile).write_text(text if text is not None else f"{pid}\n")
        self.table[pid] = ["/usr/bin/qemu-system-x86_64", "-name", name, "-pidfile", pidfile]
        return pidfile


@pytest.fixture
def host(tmp_path):
    return Host(tmp_path)


def test_stop_ends_every_launch_of_that_name_only(host):
    files = [host.launch("vm", 100), host.launch("vm", 101)]
    other = host.launch("vm-2", 102)
    assert host.alive("vm")
    host.stop("vm")
    assert sorted(host.signals) == [(100, False), (101, False)]
    assert not any(Path(f).exists() for f in files) and Path(other).exists()
    assert not host.alive("vm") and host.alive("vm-2")


def test_a_failed_launch_stops_only_itself(host):
    first, second = host.launch("vm", 100), host.launch("vm", 101)
    host.stop_launch("vm", second)
    assert host.signals == [(101, False)] and Path(first).exists()


@pytest.mark.parametrize(
    "command",
    [
        ["/usr/bin/vim", "-name", "vm"],
        ["/usr/bin/qemu-system-x86_64", "-name", "vm"],
        ["/usr/bin/qemu-system-x86_64", "-name", "vm", "-pidfile", "/other/qemu.pid"],
        "/usr/bin/qemu-system-x86_64 -name vm -pidfile /other/qemu.pid",
    ],
)
def test_a_reused_pid_is_left_alone(host, command):
    pidfile = host.launch("vm", 100)
    host.table[100] = command
    host.stop("vm")
    assert host.signals == [] and not Path(pidfile).exists()


def test_the_name_has_to_match_too(host):
    pidfile = host.launch("vm", 100)
    host.table[100] = ["qemu-system-x86_64", "-name", "vm2", "-pidfile", pidfile]
    host.stop("vm")
    host.launch("vm", 101)
    host.table[101] = f"qemu-system-x86_64 -name vm2 -pidfile {pidfile}"
    host.stop("vm")
    assert host.signals == []


@pytest.mark.parametrize("text", ["0", "1", "-1", "-100", "", "abc", "100 101", "99999999999"])
def test_an_unusable_pidfile_fails_closed(host, text):
    pidfile = host.launch("vm", 100, text)
    with pytest.raises(QemuProcessUnverified):
        host.stop("vm")
    assert host.signals == [] and Path(pidfile).exists()


@pytest.mark.parametrize(
    "error", [PermissionError("no"), subprocess.TimeoutExpired("ps", 1), QemuProcessUnverified("x")]
)
def test_a_process_that_cannot_be_inspected_fails_closed(host, error):
    host.launch("vm", 100)
    host.table[100] = error
    with pytest.raises(QemuProcessUnverified):
        host.stop("vm")
    assert host.signals == []


def test_a_stuck_process_is_killed_and_reported(host, monkeypatch):
    clock = iter(range(0, 10_000, 4))
    monkeypatch.setattr(process_mod.time, "monotonic", lambda: next(clock))
    pidfile = host.launch("vm", 100)
    host.unkillable = True
    with pytest.raises(QemuProcessUnverified, match="did not exit"):
        host.stop("vm")
    assert host.signals == [(100, False), (100, True)] and Path(pidfile).exists()


def test_a_real_process_is_verified_and_stopped(monkeypatch, tmp_path):
    processes = QemuProcesses(tmp_path)
    pidfile = processes.new_pidfile("vm")
    fake = tmp_path / "qemu-system-fake"
    fake.symlink_to(sys.executable)
    child = subprocess.Popen(
        [str(fake), "-c", "import time; time.sleep(60)", "-name", "vm", "-pidfile", pidfile],
        env={**os.environ, "PYTHONHOME": sys.base_prefix},
    )
    try:
        assert child.pid > 1
        Path(pidfile).write_text(str(child.pid))
        command = processes._command(child.pid)
        assert command is not None and pidfile in command
        assert processes._command(99998) != command
        assert processes.alive("vm")
        sent = []
        real_kill = os.kill

        def kill(pid, sig):
            assert pid == child.pid  # nothing but this child, ever
            sent.append((pid, sig))
            real_kill(pid, sig)

        monkeypatch.setattr(process_mod.os, "kill", kill)
        # Without a timeout: Popen.wait(timeout=...) itself calls time.sleep.
        monkeypatch.setattr(process_mod.time, "sleep", lambda _s: child.wait())
        processes.stop("vm")
        child.wait(timeout=10)
        assert sent == [(child.pid, signal.SIGTERM)] and child.returncode == -signal.SIGTERM
        assert not Path(pidfile).exists()
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()


def test_wsl_processes_are_checked_the_same_way(tmp_path):
    fake = FakeProcesses(tmp_path)
    processes = WslQemuProcesses(fake.wsl)
    pidfile = processes.new_pidfile("vm")
    pid = fake.launch(["qemu-system-x86_64", "-name", "vm", "-pidfile", pidfile])
    assert processes.alive("vm")
    fake.commands[pid] = ["sshd"]
    processes.stop("vm")
    assert fake.signalled == []
    pidfile = processes.new_pidfile("vm")
    pid = fake.launch(["qemu-system-x86_64", "-name", "vm", "-pidfile", pidfile])
    processes.stop("vm")
    assert fake.signalled == [pid] and not Path(pidfile).exists()

    def broken(args):
        if args == ["printenv", "HOME"] and home_works:
            return str(tmp_path)
        raise RuntimeError("WSL command failed: the distribution did not start")

    for home_works in (True, False):
        with pytest.raises(QemuProcessUnverified):
            WslQemuProcesses(broken).stop("vm")


@pytest.mark.parametrize("runtime_class", [QEMUBaremetalRuntime, QEMUWSL2Runtime])
async def test_an_unverified_stop_keeps_the_disks(monkeypatch, tmp_path, runtime_class):
    disk = tmp_path / "session.qcow2"
    disk.write_bytes(b"x")
    monkeypatch.setattr(sandbox_state, "load", lambda name: None)
    monkeypatch.setattr(sandbox_state, "delete", lambda name: None)
    runtime = runtime_class()
    runtime._session_disks["vm"] = disk

    def refuse(self, name):
        raise QemuProcessUnverified("cannot tell")

    monkeypatch.setattr(runtime_class, "_stop_daemonized", refuse)
    with pytest.raises(QemuProcessUnverified):
        await runtime.stop("vm")
    assert disk.exists() and "vm" in runtime._session_disks
    monkeypatch.setattr(runtime_class, "_stop_daemonized", lambda self, name: None)
    await runtime.stop("vm")
    assert not disk.exists()


async def test_list_checks_the_pidfile(monkeypatch, tmp_path):
    states = [
        {"name": n, "runtime_type": "qemu-baremetal", "status": "running"}
        for n in ("up", "down", "a b")
    ]
    host = Host(tmp_path)
    host.launch("up", 100)
    monkeypatch.setattr(sandbox_state, "list_all", lambda: states)
    monkeypatch.setattr(sandbox_state, "mark_stopped", lambda seen: "stopped")
    monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_processes", lambda self: host)
    listed = {s["name"]: s["status"] for s in await QEMUBaremetalRuntime().list()}
    assert listed == {"up": "running", "down": "stopped", "a b": "running"}
