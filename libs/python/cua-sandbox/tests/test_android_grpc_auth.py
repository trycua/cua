"""The Android emulator's gRPC service is only used with its access token."""

from __future__ import annotations

import asyncio
import email
import io
import json
import os
import re
import socket
import subprocess
import threading
import urllib.request
import urllib.response
from concurrent import futures
from pathlib import Path
from types import SimpleNamespace

import grpc
import pytest
from cua_sandbox import _emulator_discovery as discovery
from cua_sandbox import sandbox_state
from cua_sandbox._paths import home_tag
from cua_sandbox.image import Image
from cua_sandbox.runtime import android_emulator as android
from cua_sandbox.transport import grpc_emulator
from cua_sandbox.transport._grpc_emulator import emulator_controller_pb2 as pb2
from cua_sandbox.transport._grpc_emulator import (
    emulator_controller_pb2_grpc as pb2_grpc,
)

TOKEN = "dGVzdC10b2tlbg=="


@pytest.fixture
def running_dir(tmp_path, monkeypatch) -> Path:
    """The one discovery directory the code under test can see."""
    directory = tmp_path / "avd" / "running"
    directory.mkdir(parents=True)
    monkeypatch.setattr(discovery, "discovery_dirs", lambda env=None: [directory])
    return directory


def advertise(directory: Path, *, pid=None, serial=5554, port=8554, token=TOKEN, end="\n") -> Path:
    pid = os.getpid() if pid is None else pid
    lines = [f"port.serial={serial}", "avd.name=x", f"grpc.port={port}"]
    if token is not None:
        lines.append(f"grpc.token={token}")
    path = directory / f"pid_{pid}.ini"
    path.write_text("\n".join(lines) + end)
    return path


# -- discovery file ----------------------------------------------------------


@pytest.mark.parametrize(
    ("system", "env", "expected"),
    [
        ("Darwin", {"HOME": "/h"}, "/h/Library/Caches/TemporaryItems/avd/running"),
        ("Linux", {"HOME": "/h", "XDG_RUNTIME_DIR": "/run/x"}, "/run/x/avd/running"),
        ("Windows", {"HOME": "/h", "LOCALAPPDATA": "/l"}, "/l/Temp/avd/running"),
    ],
)
def test_discovery_dir_per_platform(monkeypatch, system, env, expected):
    monkeypatch.setattr(discovery.platform, "system", lambda: system)
    dirs = discovery.discovery_dirs(env)
    assert dirs[0] == Path(expected)
    assert dirs[-1] == Path("/h/.android/avd/running")


def test_linux_without_xdg_uses_run_user(monkeypatch):
    monkeypatch.setattr(discovery.platform, "system", lambda: "Linux")
    dirs = discovery.discovery_dirs({"HOME": "/h"})
    assert dirs[0] == Path(f"/run/user/{os.getuid()}/avd/running")


def test_reads_port_and_token(running_dir):
    advertise(running_dir, port=8601)
    endpoint = discovery.find_endpoint(5554)
    assert (endpoint.pid, endpoint.grpc_port, endpoint.token) == (os.getpid(), 8601, TOKEN)
    assert TOKEN not in repr(endpoint)


@pytest.mark.parametrize(
    "entry",
    [{"token": None}, {"token": ""}, {"serial": 5556}, {"port": "x"}, {"end": ""}],
    ids=["no-token", "empty-token", "other-emulator", "bad-port", "half-written"],
)
def test_ignores_unusable_entries(running_dir, entry):
    advertise(running_dir, **entry)
    assert discovery.find_endpoint(5554) is None


def test_ignores_stale_and_dead_entries(running_dir):
    path = advertise(running_dir)
    os.utime(path, (1000, 1000))
    assert discovery.find_endpoint(5554, not_before=2000) is None
    path.unlink()
    child = subprocess.Popen(["true"])
    child.wait()
    advertise(running_dir, pid=child.pid)
    assert discovery.find_endpoint(5554) is None


posix_only = pytest.mark.skipif(os.name == "nt", reason="POSIX file semantics")


@posix_only
def test_ignores_a_symlinked_entry(running_dir, tmp_path):
    path = advertise(running_dir)
    target = path.rename(tmp_path / "elsewhere.ini")
    path.symlink_to(target)
    assert discovery.find_endpoint(5554) is None


@posix_only
@pytest.mark.timeout(10)
def test_ignores_a_fifo_without_blocking(running_dir):
    os.mkfifo(running_dir / f"pid_{os.getpid()}.ini")
    assert discovery.find_endpoint(5554) is None


@posix_only
def test_ignores_a_file_of_another_user(running_dir, monkeypatch):
    advertise(running_dir)
    uid = os.getuid()
    monkeypatch.setattr(discovery.os, "getuid", lambda: uid + 1)
    assert discovery.find_endpoint(5554) is None


@posix_only
def test_reads_the_file_it_checked(running_dir, monkeypatch):
    """A file swapped in after the check is not the one that is read."""
    path = advertise(running_dir)
    real_fstat = os.fstat

    def swap(fd):
        info = real_fstat(fd)
        path.unlink(missing_ok=True)
        advertise(running_dir, token="swapped")
        return info

    monkeypatch.setattr(discovery.os, "fstat", swap)
    assert discovery.find_endpoint(5554).token == TOKEN


@posix_only
def test_a_process_of_another_user_is_not_our_emulator(running_dir, monkeypatch):
    advertise(running_dir)

    def kill(pid, signal):
        raise PermissionError

    monkeypatch.setattr(discovery.os, "kill", kill)
    assert discovery._pid_alive(os.getpid()) is False
    assert discovery.find_endpoint(5554) is None


# -- transport ---------------------------------------------------------------


@pytest.fixture
def emulator(monkeypatch):
    """A gRPC server that records the authorization header of each call."""
    seen: list[str | None] = []

    class Service(pb2_grpc.EmulatorControllerServicer):
        def getScreenshot(self, request, context):
            seen.append(dict(context.invocation_metadata()).get("authorization"))
            return pb2.Image(image=b"png", format=pb2.ImageFormat(width=3, height=4))

        def sendTouch(self, request, context):
            from google.protobuf import empty_pb2

            seen.append(dict(context.invocation_metadata()).get("authorization"))
            return empty_pb2.Empty()

        def streamScreenshot(self, request, context):
            seen.append(dict(context.invocation_metadata()).get("authorization"))
            yield pb2.Image(image=b"png")

    server = grpc.server(futures.ThreadPoolExecutor(max_workers=2))
    pb2_grpc.add_EmulatorControllerServicer_to_server(Service(), server)
    port = server.add_insecure_port("127.0.0.1:0")
    server.start()
    monkeypatch.setattr(grpc_emulator, "_find_adb", lambda sdk_root=None: "adb")
    yield port, seen
    server.stop(None)


async def test_every_call_carries_the_discovered_token(running_dir, emulator):
    port, seen = emulator
    advertise(running_dir, port=port)
    transport = grpc_emulator.GRPCEmulatorTransport(host="127.0.0.1", grpc_port=port)
    await transport.connect()
    assert await transport.get_screen_size() == {"width": 3, "height": 4}
    await transport.send("left_click", x=1, y=2)
    list(transport._stub.streamScreenshot(pb2.ImageFormat()))
    await transport.disconnect()
    assert seen == [f"Bearer {TOKEN}"] * 4


@pytest.mark.parametrize("error", [RuntimeError("emulator went away"), asyncio.CancelledError()])
async def test_a_gesture_that_fails_lifts_its_fingers(monkeypatch, error):
    transport = grpc_emulator.GRPCEmulatorTransport(token=TOKEN)
    transport._stub = object()
    sent = []

    async def send_touch(event):
        sent.append([(t.x, t.y, t.pressure) for t in event.touches])
        if len(sent) == 3:
            raise error

    monkeypatch.setattr(transport, "_send_touch", send_touch)
    fingers = [{"start": [0, 0], "end": [100, 0]}, {"start": [0, 50], "end": [100, 50]}]
    with pytest.raises(type(error)):
        await transport.send("multitouch_gesture", fingers=fingers, steps=4, duration_ms=0)
    assert len(sent) == 4 and sent[-1] == [(50, 0, 0), (50, 50, 0)]

    sent.clear()
    error = None
    sent += [None] * 3  # past the failure
    await transport.send("multitouch_gesture", fingers=fingers, steps=2, duration_ms=0)
    assert [frame[0] for frame in sent[3:]] == [(0, 0, 1), (50, 0, 1), (100, 0, 1), (100, 0, 0)]


async def test_refuses_to_connect_without_a_token(running_dir, emulator):
    port, seen = emulator
    advertise(running_dir, port=port, token=None)
    transport = grpc_emulator.GRPCEmulatorTransport(host="127.0.0.1", grpc_port=port)
    with pytest.raises(RuntimeError, match="refusing to connect"):
        await transport.connect()
    assert transport._channel is None and seen == []


async def test_refuses_to_send_the_token_elsewhere(running_dir, emulator):
    port, _ = emulator
    advertise(running_dir, port=8554 if port != 8554 else 8555)
    with pytest.raises(RuntimeError, match="another port"):
        await grpc_emulator.GRPCEmulatorTransport(host="127.0.0.1", grpc_port=port).connect()
    with pytest.raises(ValueError, match="loopback"):
        await grpc_emulator.GRPCEmulatorTransport(host="192.0.2.5", token=TOKEN).connect()


@pytest.mark.parametrize(
    ("host", "target"),
    [("::1", "[::1]:8554"), ("[::1]", "[::1]:8554"), ("127.0.0.1", "127.0.0.1:8554")],
)
async def test_ipv6_target_is_bracketed(monkeypatch, host, target):
    targets = []
    real_channel = grpc.insecure_channel

    def channel(target, **kwargs):
        targets.append(target)
        return real_channel(target, **kwargs)

    monkeypatch.setattr(grpc_emulator, "_find_adb", lambda sdk_root=None: "adb")
    monkeypatch.setattr(grpc_emulator.grpc, "insecure_channel", channel)
    transport = grpc_emulator.GRPCEmulatorTransport(host=host, token=TOKEN)
    await transport.connect()
    await transport.disconnect()
    assert targets == [target]


# -- runtime start -----------------------------------------------------------


class FakeProc:
    def __init__(self, exit_code=None):
        self.returncode = exit_code
        self.stderr = None
        self.terminated = False

    def poll(self):
        return self.returncode

    def terminate(self):
        self.terminated = True
        self.returncode = -15

    def wait(self, timeout=None):
        return self.returncode


def create_avd(home: Path, name: str) -> Path:
    """The files avdmanager makes, with some user data."""
    directory = home / f"{name}.avd"
    directory.mkdir(parents=True)
    (directory / "userdata.img").write_text("precious")
    (home / f"{name}.ini").write_text(f"avd.ini.encoding=UTF-8\npath={directory}\n")
    return directory


@pytest.fixture
def host(tmp_path, monkeypatch, running_dir):
    """An Android SDK whose emulator advertises itself when launched."""
    launched: dict = {"argv": None, "advert": {}, "proc": None, "runs": []}

    def popen(argv, **kwargs):
        launched["argv"] = argv
        launched["proc"] = FakeProc()
        if launched["advert"] is not None:
            console = int(argv[argv.index("-port") + 1])
            advertise(running_dir, **{"serial": console, "port": 8600, **launched["advert"]})
        return launched["proc"]

    async def ready(self, info, timeout=300):
        return True

    monkeypatch.setattr(android, "_AVD_HOME", tmp_path / "avds")
    monkeypatch.setattr(android, "_ensure_sdk", lambda: tmp_path)
    monkeypatch.setattr(android, "_java_env", dict)
    monkeypatch.setattr(android, "_find_bin", lambda sdk, name: name)
    monkeypatch.setattr(android, "_port_open", lambda host, port: False)

    def run(argv, **kwargs):
        launched["runs"].append(argv)
        if argv[:3] == ["avdmanager", "create", "avd"]:
            create_avd(tmp_path / "avds", argv[argv.index("--name") + 1])
        return subprocess.CompletedProcess(argv, 0, "", "")

    monkeypatch.setattr(android.subprocess, "run", run)
    monkeypatch.setattr(android.subprocess, "Popen", popen)
    monkeypatch.setattr(android.AndroidEmulatorRuntime, "is_ready", ready)
    return launched


async def test_start_requires_the_token_and_reports_the_live_port(host):
    runtime = android.AndroidEmulatorRuntime(adb_port=5555)
    info = await runtime.start(Image.android(), "box")
    assert "-grpc" not in host["argv"]
    assert "-grpc-use-token" in host["argv"]
    assert "-wipe-data" not in host["argv"]
    assert info.grpc_port == 8600


async def test_explicit_port_is_never_passed_without_the_token(host):
    host["advert"] = {"port": 9000}
    runtime = android.AndroidEmulatorRuntime(adb_port=5555, grpc_port=9000)
    info = await runtime.start(Image.android(), "box")
    argv = host["argv"]
    assert argv[argv.index("-grpc") + 1] == "9000" and "-grpc-use-token" in argv
    assert info.grpc_port == 9000


async def test_start_fails_and_stops_when_the_port_is_exposed(host, monkeypatch):
    monkeypatch.setattr(android, "_reachable_from_network", lambda port: True)
    with pytest.raises(RuntimeError, match="reachable from the network"):
        await android.AndroidEmulatorRuntime(adb_port=5555).start(Image.android(), "box")
    assert host["proc"].terminated


@pytest.mark.parametrize(
    ("routes", "listening", "exposed"),
    [
        ({socket.AF_INET6: "2001:db8::5"}, {"2001:db8::5"}, True),
        ({socket.AF_INET: "192.0.2.5", socket.AF_INET6: "2001:db8::5"}, {"2001:db8::5"}, True),
        ({socket.AF_INET: "192.0.2.5"}, {"192.0.2.5"}, True),
        ({socket.AF_INET: "192.0.2.5", socket.AF_INET6: "2001:db8::5"}, set(), False),
        ({socket.AF_INET: "127.0.0.1", socket.AF_INET6: "::1"}, {"127.0.0.1", "::1"}, False),
        ({}, set(), False),
    ],
)
def test_network_probe_covers_both_address_families(monkeypatch, routes, listening, exposed):
    class Probe:
        def __init__(self, family, kind):
            self.family = family

        def __enter__(self):
            return self

        def __exit__(self, *exc):
            pass

        def connect(self, address):
            if self.family not in routes:
                raise OSError("no route")

        def getsockname(self):
            return (routes[self.family], 9)

    monkeypatch.setattr(android.socket, "socket", Probe)
    monkeypatch.setattr(android, "_port_open", lambda host, port: host in listening)
    assert android._reachable_from_network(8554) is exposed


async def test_start_fails_without_a_token(host, running_dir):
    host["advert"] = {"token": None}
    runtime = android.AndroidEmulatorRuntime(adb_port=5555)
    runtime._proc = FakeProc()
    with pytest.raises(RuntimeError, match="access token"):
        await runtime._wait_for_endpoint({}, 0, timeout=0)


async def start_box(name="box"):
    return await android.AndroidEmulatorRuntime(adb_port=5555).start(Image.android(), name)


async def test_an_avd_of_an_earlier_sandbox_is_wiped(host):
    await start_box()
    assert "-wipe-data" not in host["argv"]
    await start_box()
    assert "-wipe-data" in host["argv"]
    assert len([a for a in host["runs"] if a[0] == "avdmanager"]) == 1


def _no_record(home):
    create_avd(home, "box")


def _record_of_another_name(home):
    record = {"name": "other", "home": home_tag()}
    (create_avd(home, "box") / android.OWNER_FILE).write_text(json.dumps(record))


def _record_of_another_home(home):
    record = {"name": "box", "home": "0" * 12}
    (create_avd(home, "box") / android.OWNER_FILE).write_text(json.dumps(record))


def _ini_names_another_directory(home):
    record = {"name": "box", "home": home_tag()}
    (create_avd(home, "box") / android.OWNER_FILE).write_text(json.dumps(record))
    (home / "box.ini").write_text(f"path={create_avd(home, 'users')}\n")


def _directory_is_a_link(home):
    record = {"name": "box", "home": home_tag()}
    target = create_avd(home, "users")
    (target / android.OWNER_FILE).write_text(json.dumps(record))
    (home / "box.avd").symlink_to(target)
    (home / "box.ini").write_text(f"path={target}\n")


def _only_the_ini(home):
    home.mkdir(parents=True, exist_ok=True)
    (home / "box.ini").write_text("path=/elsewhere/box.avd\n")


@pytest.mark.parametrize(
    "existing",
    [
        _no_record,
        _record_of_another_name,
        _record_of_another_home,
        _ini_names_another_directory,
        _directory_is_a_link,
        _only_the_ini,
    ],
)
async def test_an_avd_cua_does_not_own_is_never_touched(host, tmp_path, existing):
    home = tmp_path / "avds"
    existing(home)
    before = {p: p.read_bytes() for p in home.rglob("*") if p.is_file()}
    with pytest.raises(RuntimeError, match="already exists.*another name"):
        await start_box()
    assert host["argv"] is None and host["runs"] == []
    assert {p: p.read_bytes() for p in home.rglob("*") if p.is_file()} == before


async def test_a_saved_sandbox_keeps_its_avd(host):
    await start_box()
    sandbox_state.save(
        "box", runtime_type="androidemulator", image={}, host="localhost", api_port=5555
    )
    host["argv"] = None
    with pytest.raises(RuntimeError, match="delete it first with Sandbox.delete"):
        await start_box()
    # Even when its record cannot be read.
    sandbox_state._state_path("box").write_text("{")
    with pytest.raises(RuntimeError, match="delete it first with Sandbox.delete"):
        await start_box()
    assert host["argv"] is None
    sandbox_state.delete("box")
    await start_box()
    assert "-wipe-data" in host["argv"]


async def test_a_running_avd_is_not_wiped(host, tmp_path, running_dir, monkeypatch):
    await start_box()
    entry = running_dir / f"pid_{os.getpid()}.ini"
    entry.write_text(f"port.serial=5554\navd.dir={tmp_path / 'avds' / 'box.avd'}\n")
    host["argv"] = None
    monkeypatch.setattr(android, "_port_open", lambda host, port: port == 5554)
    with pytest.raises(RuntimeError, match="is running"):
        await start_box()
    assert host["argv"] is None


async def test_creation_never_forces(host):
    await start_box()
    [create] = [a for a in host["runs"] if a[0] == "avdmanager"]
    assert "--force" not in create


@pytest.mark.parametrize("name", ["../box", "/tmp/box", "a/b", "..", "-wipe-data", "a\\b", ""])
async def test_unsafe_avd_names_are_refused(host, tmp_path, name):
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        await start_box(name)
    with pytest.raises(ValueError, match="Invalid sandbox name"):
        await android.AndroidEmulatorRuntime().stop(name)
    assert host["runs"] == [] and not (tmp_path / "avds").exists()


# -- runtime stop ------------------------------------------------------------


@pytest.fixture
def console(monkeypatch, tmp_path, running_dir):
    """One emulator console: which AVD it runs, and whether kill works."""
    avd_home = tmp_path / "avds"
    monkeypatch.setattr(android, "_AVD_HOME", avd_home)
    create_avd(avd_home, "box")
    android._claim_avd("box")
    entry = running_dir / f"pid_{os.getpid()}.ini"
    entry.write_text(f"port.serial=5560\navd.dir={avd_home / 'box.avd'}\n")
    state = {
        "avd": "box",
        "avd_path": None,
        "open": True,
        "kill_works": True,
        "calls": [],
        "entry": entry,
        "on_avd_path": None,
    }

    def run(argv, **kwargs):
        state["calls"].append(argv)
        if argv[-2:] == ["avd", "name"]:
            return subprocess.CompletedProcess(argv, 0, f"{state['avd']}\nOK\n", "")
        if argv[-2:] == ["avd", "path"]:
            if state["on_avd_path"] is not None:
                return state["on_avd_path"](argv)
            if state["avd_path"] is None:
                return subprocess.CompletedProcess(argv, 1, "KO: unknown command\n", "")
            return subprocess.CompletedProcess(argv, 0, f"{state['avd_path']}\nOK\n", "")
        assert argv[-2:] == ["emu", "kill"]
        if state["kill_works"]:
            state["open"] = False
            return subprocess.CompletedProcess(argv, 0, "OK", "")
        return subprocess.CompletedProcess(argv, 1, "", "kill refused")

    clock = iter(range(0, 10_000, 20))
    monkeypatch.setattr(android.time, "monotonic", lambda: next(clock))
    monkeypatch.setattr(android.time, "sleep", lambda s: None)
    monkeypatch.setattr(android, "_find_bin", lambda sdk, name: name)
    monkeypatch.setattr(android, "_port_open", lambda host, port: state["open"])
    monkeypatch.setattr(android.subprocess, "run", run)
    monkeypatch.setattr(
        sandbox_state,
        "load",
        lambda name: {"adb_serial": "emulator-5560"} if name == "box" else None,
    )
    return state


async def test_stop_uses_the_saved_serial(console):
    await android.AndroidEmulatorRuntime().stop("box")
    assert console["calls"][-1] == ["adb", "-s", "emulator-5560", "emu", "kill"]


async def test_stop_leaves_another_emulator_alone(console):
    console["avd"] = "someone-else"
    await android.AndroidEmulatorRuntime().stop("box")
    assert console["open"] and len(console["calls"]) == 1


async def test_stop_leaves_the_users_avd_of_the_same_name_alone(console, running_dir, tmp_path):
    entry = running_dir / f"pid_{os.getpid()}.ini"
    entry.write_text(f"port.serial=5560\navd.dir={tmp_path / 'users' / 'box.avd'}\n")
    await android.AndroidEmulatorRuntime().stop("box")
    assert console["open"] and len(console["calls"]) == 1

    entry.write_text(f"port.serial=5560\navd.dir={android._AVD_HOME / 'box.avd'}\n")
    await android.AndroidEmulatorRuntime().stop("box")
    assert not console["open"]


async def test_stop_refuses_when_avd_directory_is_unknown(console):
    console["entry"].unlink()
    with pytest.raises(RuntimeError, match="Refusing to stop.*AVD directory"):
        await android.AndroidEmulatorRuntime().stop("box")
    assert console["open"]
    assert ["adb", "-s", "emulator-5560", "emu", "avd", "path"] in console["calls"]
    assert not any(call[-2:] == ["emu", "kill"] for call in console["calls"])


async def test_stop_refuses_unowned_avd(console):
    (android._AVD_HOME / "box.avd" / android.OWNER_FILE).unlink()
    with pytest.raises(RuntimeError, match="Refusing to stop.*no record"):
        await android.AndroidEmulatorRuntime().stop("box")
    assert console["open"]
    assert not any(call[-2:] == ["emu", "kill"] for call in console["calls"])


async def test_stop_verifies_avd_path_via_adb_when_discovery_missing(console, tmp_path):
    console["entry"].unlink()
    console["avd_path"] = str(tmp_path / "users" / "box.avd")
    await android.AndroidEmulatorRuntime().stop("box")
    assert console["open"]
    assert not any(call[-2:] == ["emu", "kill"] for call in console["calls"])

    console["avd_path"] = str(android._AVD_HOME / "box.avd")
    await android.AndroidEmulatorRuntime().stop("box")
    assert not console["open"]
    assert console["calls"][-1] == ["adb", "-s", "emulator-5560", "emu", "kill"]


async def test_stop_returns_if_emulator_exits_while_verifying_path(console):
    console["entry"].unlink()

    def vanish(argv):
        console["open"] = False
        return subprocess.CompletedProcess(argv, 1, "KO\n", "")

    console["on_avd_path"] = vanish
    await android.AndroidEmulatorRuntime().stop("box")
    assert not any(call[-2:] == ["emu", "kill"] for call in console["calls"])


async def test_stop_reports_failures(console):
    console["kill_works"] = False
    with pytest.raises(RuntimeError, match="did not stop: kill refused"):
        await android.AndroidEmulatorRuntime().stop("box")
    with pytest.raises(RuntimeError, match="No record"):
        await android.AndroidEmulatorRuntime().stop("unknown")


# -- APK downloads -----------------------------------------------------------


@pytest.mark.parametrize(
    "url", ["http://example.com/a.apk", "HTTP://example.com/a.apk", "http://localhost/a.apk"]
)
async def test_plain_http_apk_is_refused(url):
    with pytest.raises(ValueError, match="insecure connection"):
        await android.AndroidEmulatorRuntime._resolve_apk(url)


async def test_the_credentials_of_an_apk_url_are_not_shown(monkeypatch, tmp_path, caplog):
    def refuse(*_):
        raise OSError("offline")

    monkeypatch.setattr(android, "cua_home", lambda: tmp_path)
    monkeypatch.setattr(urllib.request.HTTPSHandler, "https_open", refuse)
    caplog.set_level("DEBUG")
    secret = "me:s3cret@example.com/a.apk?sig=s3cret"
    with pytest.raises(OSError):
        await android.AndroidEmulatorRuntime._resolve_apk(f"https://{secret}")
    with pytest.raises(ValueError) as refused:
        await android.AndroidEmulatorRuntime._resolve_apk(f"http://{secret}")
    for text in (caplog.text, str(refused.value)):
        assert "example.com/a.apk" in text and "s3cret" not in text


def test_http_apk_opt_in_is_loopback_only(monkeypatch):
    monkeypatch.setenv("CUA_ALLOW_LOCALHOST_HTTP_APK", "1")
    android._check_apk_url("http://127.0.0.1:8000/a.apk")
    android._check_apk_url("https://example.com/a.apk")
    for url in ("http://example.com/a.apk", "http://localhost.example.com/a.apk"):
        with pytest.raises(ValueError):
            android._check_apk_url(url)


async def test_apk_redirect_cannot_leave_https(monkeypatch, tmp_path):
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    class Redirect(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/ok.apk":
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"apk")
                return
            self.send_response(302)
            self.send_header("Location", "http://example.invalid/evil.apk")
            self.end_headers()

        def log_message(self, *args):
            pass

    monkeypatch.setenv("CUA_ALLOW_LOCALHOST_HTTP_APK", "1")
    monkeypatch.setattr(android, "cua_home", lambda: tmp_path)
    server = HTTPServer(("127.0.0.1", 0), Redirect)
    Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    try:
        with pytest.raises(ValueError, match="example.invalid"):
            await android.AndroidEmulatorRuntime._resolve_apk(f"{base}/a.apk")
        apk = await android.AndroidEmulatorRuntime._resolve_apk(f"{base}/ok.apk")
        assert apk.read_bytes() == b"apk"
    finally:
        server.shutdown()
        server.server_close()


@pytest.mark.parametrize(
    "target", ["http://127.0.0.1/evil.apk", "HTTP://localhost:8000/evil.apk", "http://[::1]/e.apk"]
)
async def test_https_apk_never_redirects_to_localhost_http(monkeypatch, tmp_path, target):
    opened = []

    class Server(urllib.request.HTTPSHandler, urllib.request.HTTPHandler):
        def https_open(self, req):
            opened.append((req.full_url, req.timeout))
            headers = email.message_from_string(f"Location: {target}\n\n")
            response = urllib.response.addinfourl(io.BytesIO(), headers, req.full_url, 302)
            response.msg = "Found"
            return response

        def http_open(self, req):
            raise AssertionError(f"followed the redirect to {req.full_url}")

    real_build_opener = urllib.request.build_opener
    monkeypatch.setattr(
        android.urllib.request, "build_opener", lambda *h: real_build_opener(Server, *h)
    )
    monkeypatch.setenv("CUA_ALLOW_LOCALHOST_HTTP_APK", "1")
    monkeypatch.setattr(android, "cua_home", lambda: tmp_path)
    url = "https://example.com/a.apk"
    with pytest.raises(ValueError, match="insecure redirect"):
        await android.AndroidEmulatorRuntime._resolve_apk(url)
    assert opened == [(url, android.STALL_TIMEOUT)]
    assert not list((tmp_path / "cua-sandbox" / "apk-cache").iterdir())


async def test_a_truncated_apk_is_not_cached(monkeypatch, tmp_path):
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    class Truncated(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", "100")
            self.end_headers()
            self.wfile.write(b"half")

        def log_message(self, *args):
            pass

    monkeypatch.setenv("CUA_ALLOW_LOCALHOST_HTTP_APK", "1")
    monkeypatch.setattr(android, "cua_home", lambda: tmp_path)
    server = HTTPServer(("127.0.0.1", 0), Truncated)
    Thread(target=server.serve_forever, daemon=True).start()
    try:
        with pytest.raises(RuntimeError, match="ended after 4 of 100 bytes"):
            await android.AndroidEmulatorRuntime._resolve_apk(
                f"http://127.0.0.1:{server.server_port}/a.apk"
            )
    finally:
        server.shutdown()
        server.server_close()
    assert list((tmp_path / "cua-sandbox" / "apk-cache").iterdir()) == []


@pytest.fixture
def apk_host(monkeypatch, tmp_path):
    """Serves an APK at every https URL, to an ``adb`` that installs like the real
    one: it refuses a file whose name does not end in .apk or .apex."""
    installed = []

    class Server(urllib.request.HTTPSHandler):
        def https_open(self, req):
            headers = email.message_from_string("Content-Length: 3\n\n")
            response = urllib.response.addinfourl(io.BytesIO(b"apk"), headers, req.full_url, 200)
            response.msg = "OK"
            return response

    def adb(cmd, **_):
        file = Path(cmd[-1])
        if not file.name.lower().endswith((".apk", ".apex")):
            error = f"adb: filename doesn't end .apk or .apex: {file}"
            return subprocess.CompletedProcess(cmd, 1, "", error)
        installed.append((file, file.read_bytes()))
        return subprocess.CompletedProcess(cmd, 0, "Success", "")

    real_build_opener = urllib.request.build_opener
    monkeypatch.setattr(
        android.urllib.request, "build_opener", lambda *h: real_build_opener(Server, *h)
    )
    monkeypatch.setattr(android.subprocess, "run", adb)
    monkeypatch.setattr(android, "cua_home", lambda: tmp_path)
    return installed


@pytest.mark.parametrize(
    "url",
    [
        "https://example.com/app.apk",
        "https://example.com/app.APK?v=1",
        "https://example.com/app.apk?expires=1&sig=abc/s3cret",
        "https://example.com/app.apk#notes/s3cret",
        "https://example.com/app/latest/download",
        "https://example.com/download?file=app.apk",
        "https://example.com/download/",
        "https://example.com",
        f"https://example.com/{'a' * 300}.apk",
    ],
)
async def test_an_apk_from_any_url_installs(apk_host, caplog, url):
    caplog.set_level("DEBUG")
    runtime = android.AndroidEmulatorRuntime(adb_port=5555)
    await runtime._apply_layers(Image.android().apk_install(url), "adb", {})
    [(file, content)] = apk_host
    assert content == b"apk"
    assert "s3cret" not in file.name and "s3cret" not in caplog.text


async def test_apks_that_differ_only_in_the_query_are_not_mixed_up(apk_host):
    urls = [f"https://example.com/download?file={name}.apk" for name in ("a", "b")]
    runtime = android.AndroidEmulatorRuntime(adb_port=5555)
    await runtime._apply_layers(Image.android().apk_install(*urls), "adb", {})
    assert len({file for file, _ in apk_host}) == 2


# -- a slow or noisy emulator --------------------------------------------------


async def test_the_emulator_never_writes_to_a_pipe_nobody_reads(host, monkeypatch):
    popen = android.subprocess.Popen
    streams = []

    def spawn(argv, **kwargs):
        streams.append(kwargs["stderr"])
        return popen(argv, **kwargs)

    monkeypatch.setattr(android.subprocess, "Popen", spawn)
    runtime = android.AndroidEmulatorRuntime(adb_port=5555)
    await runtime.start(Image.android(), "box")
    (errors,) = streams
    assert errors is not subprocess.PIPE
    await runtime.stop("box")
    assert errors.closed


async def test_a_crash_on_launch_reports_what_the_emulator_wrote(host, monkeypatch):
    def spawn(argv, **kwargs):
        kwargs["stderr"].write(b"no \xff hypervisor")
        return FakeProc(exit_code=1)

    monkeypatch.setattr(android.subprocess, "Popen", spawn)
    with pytest.raises(RuntimeError, match="crashed on launch: no \ufffd hypervisor"):
        await android.AndroidEmulatorRuntime(adb_port=5555).start(Image.android(), "box")


async def test_an_adb_that_hangs_during_boot_is_asked_again(monkeypatch, tmp_path):
    answers = iter([subprocess.TimeoutExpired("adb", 10), "", "1\n"])
    timeouts = []

    def run(argv, **kwargs):
        timeouts.append(kwargs.get("timeout"))
        if "getprop" not in " ".join(argv):
            raise subprocess.TimeoutExpired("adb", 10)  # the animation settings are optional
        answer = next(answers)
        if isinstance(answer, Exception):
            raise answer
        return subprocess.CompletedProcess(argv, 0, answer, "")

    async def no_wait(seconds):
        pass

    monkeypatch.setattr(android, "_sdk_path", lambda: tmp_path)
    monkeypatch.setattr(android, "_find_bin", lambda sdk, name: name)
    monkeypatch.setattr(android.subprocess, "run", run)
    monkeypatch.setattr(android.asyncio, "sleep", no_wait)
    runtime = android.AndroidEmulatorRuntime(adb_port=5555)
    assert await runtime.is_ready(android.RuntimeInfo(host="localhost", api_port=5555)) is True
    assert all(timeouts)


async def test_a_hung_emulator_does_not_hang_the_caller(monkeypatch, running_dir):
    release = threading.Event()

    class Hung(pb2_grpc.EmulatorControllerServicer):
        def getScreenshot(self, request, context):
            release.wait(20)
            return pb2.Image()

    server = grpc.server(futures.ThreadPoolExecutor(max_workers=2))
    pb2_grpc.add_EmulatorControllerServicer_to_server(Hung(), server)
    port = server.add_insecure_port("127.0.0.1:0")
    server.start()
    monkeypatch.setattr(grpc_emulator, "_find_adb", lambda sdk_root=None: "adb")
    monkeypatch.setattr(grpc_emulator, "_RPC_TIMEOUT", 0.3, raising=False)
    transport = grpc_emulator.GRPCEmulatorTransport(host="127.0.0.1", grpc_port=port, token=TOKEN)
    await transport.connect()
    try:
        with pytest.raises(grpc.RpcError) as error:
            await asyncio.wait_for(transport.screenshot(), 10)
        assert error.value.code() == grpc.StatusCode.DEADLINE_EXCEEDED
    finally:
        release.set()
        await transport.disconnect()
        server.stop(None)


async def test_adb_forwards_are_bounded(monkeypatch):
    timeouts = []

    def run(argv, **kwargs):
        timeouts.append(kwargs.get("timeout"))
        return subprocess.CompletedProcess(argv, 0, b"4000\n", b"")

    monkeypatch.setattr(grpc_emulator.subprocess, "run", run)
    transport = grpc_emulator.GRPCEmulatorTransport(token=TOKEN)
    transport._adb = "adb"
    await transport.close_tunnel(await transport.forward_tunnel(80))
    assert len(timeouts) == 2 and all(timeouts)


async def test_a_stopped_emulator_is_not_running_because_of_a_longer_name(monkeypatch):
    processes = ["/sdk/emulator/qemu/qemu-system-aarch64 -avd box-2 -port 5554", "qemu -avd my.vm"]
    names = ["box", "box-2", "my.vm", "my-vm"]
    states = [
        {"name": name, "runtime_type": "androidemulator", "status": "running"} for name in names
    ]
    monkeypatch.setattr(sandbox_state, "list_all", lambda: states)

    def pgrep(command, **kwargs):
        found = any(re.search(command[-1], line) for line in processes)
        return subprocess.CompletedProcess(command, 0 if found else 1)

    monkeypatch.setattr(subprocess, "run", pgrep)
    vms = await android.AndroidEmulatorRuntime().list()
    assert [vm["name"] for vm in vms if vm["status"] == "running"] == ["box-2", "my.vm"]


@pytest.mark.parametrize("outcome", ["cancelled", "failed"])
async def test_a_tap_always_lifts_the_finger(outcome):
    loop, pressed, go = asyncio.get_running_loop(), asyncio.Event(), threading.Event()
    lifted, pressures = asyncio.Event(), []

    def send_touch(event, timeout):
        pressure = event.touches[0].pressure
        pressures.append(pressure)
        if not pressure:
            loop.call_soon_threadsafe(lifted.set)
            return
        loop.call_soon_threadsafe(pressed.set)
        go.wait(5)
        if outcome == "failed":
            raise TimeoutError("no answer")

    transport = grpc_emulator.GRPCEmulatorTransport(token=TOKEN)
    transport._stub = SimpleNamespace(sendTouch=send_touch)
    tap = asyncio.ensure_future(transport.send("left_click", x=1, y=2))
    await asyncio.wait_for(pressed.wait(), 5)
    if outcome == "cancelled":
        tap.cancel()
        with pytest.raises(asyncio.CancelledError):
            await tap
    go.set()
    if outcome == "failed":
        with pytest.raises(TimeoutError):
            await tap
    await asyncio.wait_for(lifted.wait(), 5)
    assert pressures == [1, 0]


# -- console ports -----------------------------------------------------------


@pytest.fixture
def emulators(host, running_dir, monkeypatch) -> dict[str, str]:
    """Emulators that run side by side. As in reality, the second one on a console
    port never serves it, and does not exit at once. Maps each AVD to its port."""
    serving: dict[str, str] = {}
    monkeypatch.setattr(discovery, "_pid_alive", lambda pid: True)

    def popen(argv, **kwargs):
        name, port = (argv[argv.index(option) + 1] for option in ("-avd", "-port"))
        if port not in serving.values():
            serving[name] = port
            number = len(serving)
            advertise(running_dir, pid=number, serial=port, port=8600 + number)
        return FakeProc()

    monkeypatch.setattr(android.subprocess, "Popen", popen)
    return serving


async def test_sandboxes_started_together_get_a_device_each(emulators):
    names = ["one", "two", "three"]
    infos = await asyncio.gather(
        *(android.AndroidEmulatorRuntime().start(Image.android(), name) for name in names)
    )
    assert len({info.grpc_port for info in infos}) == 3
    assert {info.name: str(info.api_port - 1) for info in infos} == emulators


async def test_a_console_port_is_refused_while_another_start_has_it(emulators):
    results = await asyncio.gather(start_box("one"), start_box("two"), return_exceptions=True)
    assert results[0].name == "one"
    assert isinstance(results[1], RuntimeError) and "emulator-5554" in str(results[1])
    assert emulators == {"one": "5554"}


async def test_a_failed_start_gives_its_console_port_back(host):
    host["advert"] = {"port": 9000}
    with pytest.raises(RuntimeError, match="not 9001"):
        await android.AndroidEmulatorRuntime(adb_port=5555, grpc_port=9001).start(
            Image.android(), "box"
        )
    assert (await start_box("other")).api_port == 5555
