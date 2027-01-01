"""``sb.apps`` runs the scripts of the guest's OS, however the sandbox was reached."""

from __future__ import annotations

import sys
from types import SimpleNamespace

import pytest
from cua_sandbox import Image, Sandbox, sandbox_state
from cua_sandbox.interfaces.apps import Apps
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime
from cua_sandbox.transport import env as env_module
from cua_sandbox.transport.env import EnvTransport

from tests._fake_env import FakeEnv
from tests._windows_env import WindowsEnv


@pytest.fixture
def catalog(tmp_path, monkeypatch):
    for os_type, ext in {"linux": "sh", "macos": "sh", "windows": "ps1"}.items():
        directory = tmp_path / "apps/godot-engine" / os_type
        directory.mkdir(parents=True)
        for kind in ("install", "launch"):
            (directory / f"{kind}.{ext}").write_text(f"{kind} on {os_type}")
    module = SimpleNamespace(__file__=str(tmp_path / "__init__.py"))
    monkeypatch.setitem(sys.modules, "cua_sandbox_apps", module)


@pytest.fixture(params=["linux", "macos", "windows"])
def guest(request, catalog, monkeypatch):
    """A guest of each OS behind every cua-spacesd connection."""
    windows = request.param == "windows"
    env = WindowsEnv() if windows else FakeEnv(os_family=request.param)

    async def client(self):
        return env

    monkeypatch.setattr(EnvTransport, "_env_or_fallback", client)
    sdk = SimpleNamespace(SpacesdCommand=SimpleNamespace, PtySize=SimpleNamespace)
    monkeypatch.setattr(env_module, "native", lambda: sdk)
    return env


def save_state(os_type):
    sandbox_state.save(
        "box",
        runtime_type="qemu-baremetal",
        image=Image.from_file("x.qcow2", os_type=os_type).to_dict(),
        host="localhost",
        api_port=15001,
        os_type=os_type,
        status="running",
    )


async def assert_runs_its_own_scripts(sb, guest):
    assert (await sb.apps.install("godot-engine")).success
    assert (await sb.apps.launch("godot-engine")).success
    if guest.os_family == "windows":
        assert [script.decode("utf-8-sig") for script in guest.ran + guest.terminal_ran] == [
            "install on windows",
            "launch on windows",
        ]
        return
    (install,) = [call[1] for call in guest.calls if call[0] == "sh"]
    (launch,) = [call[2][-1] for call in guest.calls if call[0] == "spawn"]
    assert f"install on {guest.os_family}" in install
    assert f"launch on {guest.os_family}" in launch


async def test_connect_by_name(guest):
    save_state(guest.os_family)
    await assert_runs_its_own_scripts(await Sandbox.connect("box", local=True), guest)


async def test_connect_by_url(guest):
    sb = await Sandbox.connect(url="http://localhost:3211")
    await assert_runs_its_own_scripts(sb, guest)


async def test_resume(guest, monkeypatch):
    save_state(guest.os_family)

    async def resume(self, image, name):
        return RuntimeInfo(host="localhost", api_port=15001, name=name)

    monkeypatch.setattr(QEMUBaremetalRuntime, "resume", resume)
    await assert_runs_its_own_scripts(await Sandbox.resume("box", local=True), guest)


async def test_a_runtime_that_does_not_say_the_os(guest):
    info = RuntimeInfo(host="localhost", api_port=15001, name="box")
    sb = Sandbox(EnvTransport(url="http://localhost:15001"), name="box", _runtime_info=info)
    await assert_runs_its_own_scripts(sb, guest)


async def test_the_mac_environment_is_the_macos_catalog(catalog):
    ran = []

    async def send(action, **params):
        ran.append(params["command"])
        return {"returncode": 0}

    await Apps(SimpleNamespace(send=send), "mac").install("godot-engine")
    assert ran == ["bash -c 'install on macos'"]


async def test_an_app_without_a_script_for_the_guest_runs_nothing(catalog):
    async def get_environment():
        return "android"

    apps = Apps(SimpleNamespace(get_environment=get_environment))
    for result in (await apps.install("godot-engine"), await apps.launch("godot-engine")):
        assert result.returncode == 1
        assert "on android" in result.stderr
