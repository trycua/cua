"""ADB adapter contracts using real public interfaces and an inert subprocess seam."""

from __future__ import annotations

import subprocess
import threading

import pytest
from cua_sandbox import Sandbox
from cua_sandbox.transport.adb import ADBTransport


@pytest.fixture
def recorded_adb(monkeypatch):
    transport = ADBTransport(serial="recorded-android", sdk_root="/recorded/android-sdk")
    transport._adb = "/recorded/android-sdk/platform-tools/adb"
    calls = []
    result = subprocess.CompletedProcess([], 0, stdout=b"out\n", stderr=b"warn\n")
    error = None

    def run(args, *, capture_output, env, timeout):
        assert capture_output is True
        assert env["ANDROID_SDK_ROOT"] == "/recorded/android-sdk"
        calls.append((args, timeout, threading.get_ident()))
        if error is not None:
            raise error
        return result

    monkeypatch.setattr(subprocess, "run", run)
    sandbox = Sandbox(transport, name="recorded-android", _telemetry_enabled=False)

    def fail_with(exception):
        nonlocal error
        error = exception

    return sandbox, transport, calls, result, fail_with


@pytest.mark.parametrize("timeout", [0, 1, 10, 75])
async def test_public_shell_forwards_explicit_timeout(recorded_adb, timeout):
    sandbox, _, calls, _, _ = recorded_adb
    loop_thread = threading.get_ident()

    result = await sandbox.shell.run("echo hello", timeout=timeout)

    assert (result.stdout, result.stderr, result.returncode, result.success) == (
        "out\n",
        "warn\n",
        0,
        True,
    )
    assert len(calls) == 1
    args, received_timeout, worker_thread = calls[0]
    assert args == [
        "/recorded/android-sdk/platform-tools/adb",
        "-s",
        "recorded-android",
        "shell",
        "[ -f /data/local/tmp/.cua_env ] && . /data/local/tmp/.cua_env; echo hello",
    ]
    assert received_timeout == timeout
    assert worker_thread != loop_thread


async def test_public_shell_keeps_its_thirty_second_default(recorded_adb):
    sandbox, _, calls, _, _ = recorded_adb

    await sandbox.shell.run("echo hello")

    assert len(calls) == 1
    assert calls[0][1] == 30


async def test_disconnect_removes_the_forwards_that_are_left(monkeypatch):
    from cua_sandbox.transport import grpc_emulator

    for make in (ADBTransport, lambda: grpc_emulator.GRPCEmulatorTransport(token="t")):
        transport = make()
        transport._adb = "adb"
        ports = iter([b"4001\n", b"4002\n", b"4003\n"])
        removed = []

        def run(argv, **kwargs):
            if "--remove" not in argv:
                return subprocess.CompletedProcess(argv, 0, next(ports), b"")
            removed.append(argv[-1])
            if argv[-1] == "tcp:4002":
                raise subprocess.TimeoutExpired("adb", 15)
            return subprocess.CompletedProcess(argv, 0, b"", b"")

        monkeypatch.setattr(subprocess, "run", run)
        first = await transport.forward_tunnel(80)
        await transport.forward_tunnel(81)
        await transport.forward_tunnel("chrome_devtools_remote")
        await transport.close_tunnel(first)
        assert removed == ["tcp:4001"]
        await transport.disconnect()
        assert removed == ["tcp:4001", "tcp:4002", "tcp:4003"]
        await transport.disconnect()
        assert len(removed) == 3


@pytest.mark.parametrize("action", ["shell", "execute", "run_command"])
@pytest.mark.parametrize("options,expected_timeout", [({}, 15), ({"timeout": 45}, 45)])
async def test_direct_shell_aliases_keep_default_and_forward_overrides(
    recorded_adb, action, options, expected_timeout
):
    _, transport, calls, _, _ = recorded_adb

    result = await transport.send(action, command="echo hello", **options)

    assert result == {"stdout": "out\n", "stderr": "warn\n", "returncode": 0}
    assert len(calls) == 1
    assert calls[0][1] == expected_timeout


@pytest.mark.parametrize("options,expected_timeout", [({}, 30), ({"timeout": 4}, 4)])
async def test_public_shell_propagates_original_timeout_without_retry(
    recorded_adb, options, expected_timeout
):
    sandbox, _, calls, _, fail_with = recorded_adb
    error = subprocess.TimeoutExpired("recorded adb", expected_timeout, output=b"partial")
    fail_with(error)

    with pytest.raises(subprocess.TimeoutExpired) as caught:
        await sandbox.shell.run("echo hello", **options)

    assert caught.value is error
    assert caught.value.output == b"partial"
    assert len(calls) == 1
    assert calls[0][1] == expected_timeout


async def test_shell_preserves_nonzero_status_and_replacement_decoding(recorded_adb):
    sandbox, _, calls, result, _ = recorded_adb
    result.returncode = 7
    result.stdout = b"out\xff"
    result.stderr = b"err\xff"

    output = await sandbox.shell.run("echo hello", timeout=15)

    assert (output.stdout, output.stderr, output.returncode, output.success) == (
        "out\ufffd",
        "err\ufffd",
        7,
        False,
    )
    assert len(calls) == 1
    assert calls[0][1] == 15


async def test_screen_size_keeps_its_existing_adb_timeout(recorded_adb):
    _, transport, calls, result, _ = recorded_adb
    result.stdout = b"Physical size: 1080x1920\n"

    assert await transport.get_screen_size() == {"width": 1080, "height": 1920}

    assert len(calls) == 1
    assert calls[0][0][-3:] == ["shell", "wm", "size"]
    assert calls[0][1] == 15


async def test_an_override_of_the_screen_size_is_the_size_of_the_screen(recorded_adb):
    sandbox, transport, calls, result, _ = recorded_adb
    result.stdout = b"Physical size: 1440x3120\r\nOverride size: 1080x2340\r\n"

    assert await transport.get_screen_size() == {"width": 1080, "height": 2340}
    assert await sandbox.mobile._get_screen_size() == (1080, 2340)


async def test_an_unreadable_screen_size_is_an_error(recorded_adb):
    _, transport, _, result, _ = recorded_adb
    result.stdout = b"cmd: Can't find service: window size\n"

    with pytest.raises(RuntimeError, match="Could not parse screen size"):
        await transport.get_screen_size()


@pytest.mark.parametrize("kind", ["adb", "grpc"])
async def test_a_timeout_does_not_show_the_command(kind, tmp_path):
    from cua_sandbox.transport.grpc_emulator import GRPCEmulatorTransport

    adb = tmp_path / "adb"
    adb.write_text("#!/bin/sh\nexec sleep 5\n")
    adb.chmod(0o755)
    transport = ADBTransport() if kind == "adb" else GRPCEmulatorTransport(token="t")
    transport._adb, transport._stub = str(adb), object()
    with pytest.raises(subprocess.TimeoutExpired) as caught:
        await transport.send("shell", command="input text hunter2", timeout=0.05)
    assert "hunter2" not in f"{caught.value} {caught.value!r}"


def test_the_adb_of_a_windows_sdk_is_found(monkeypatch, tmp_path):
    adb = tmp_path / "platform-tools" / "adb.exe"
    adb.parent.mkdir()
    adb.touch()
    monkeypatch.setattr("platform.system", lambda: "Windows")
    monkeypatch.setattr("shutil.which", lambda name: None)
    assert ADBTransport(sdk_root=str(tmp_path))._find_adb() == str(adb)


def test_a_long_gesture_has_the_time_to_lift_its_fingers(recorded_adb, monkeypatch):
    _, transport, calls, _, _ = recorded_adb
    monkeypatch.setattr("time.sleep", lambda seconds: None)
    fingers = [{"start": [0, 0], "end": [10, 10]}]
    transport._multitouch_gesture(fingers, 100, 100, duration_ms=90_000, steps=2)
    assert calls[-1][1] > 90


async def test_a_drag_on_the_emulator_moves_the_finger(monkeypatch):
    from types import SimpleNamespace

    from cua_sandbox.agent import SandboxHandler
    from cua_sandbox.interfaces.mouse import Mouse
    from cua_sandbox.transport.grpc_emulator import GRPCEmulatorTransport

    transport = GRPCEmulatorTransport(token="t")
    touches = []

    def send_touch(event, timeout):
        touches.extend((t.x, t.y, t.pressure) for t in event.touches)

    transport._stub = SimpleNamespace(sendTouch=send_touch)
    mouse = Mouse(transport)
    await mouse.move(9, 9)  # no finger is down
    await SandboxHandler(SimpleNamespace(mouse=mouse)).drag([{"x": n, "y": n} for n in (1, 2, 3)])
    await mouse.move(9, 9)
    assert touches == [(1, 1, 1), (2, 2, 1), (3, 3, 1), (3, 3, 0)]
