"""``sb.info()`` names the guest's OS, however the sandbox was reached."""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from cua_sandbox import Image, Sandbox, _sdk, sandbox_state
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime
from cua_sandbox.transport.env import EnvTransport

from tests._fake_env import FakeEnv

GUESTS = ["linux", "macos", "windows"]


class Handle:
    """A ``cua.Sandbox`` handle, whose record does not have the OS."""

    def info(self):
        return SimpleNamespace(
            name="box",
            id="local:box",
            phase=SimpleNamespace(name="READY"),
            location="local",
            runtime_type="qemu",
            kind="vm",
            runtime="qemu",
            services={},
            provider_details={},
            expires_at_unix=None,
        )

    async def refresh(self):
        return self.info()

    async def suspend(self):
        pass

    async def resume(self):
        pass


@pytest.fixture(autouse=True)
def asked(monkeypatch):
    """Every sandbox has a handle; the guest behind it must not be needed."""
    calls = []
    handle = Handle()

    async def connect(*args):
        return handle

    async def client(self):
        calls.append(self)
        raise _sdk.SpacesdNotAvailable("no guest agent")

    runtime = SimpleNamespace(sandboxes=lambda: SimpleNamespace(connect=connect))
    monkeypatch.setattr(_sdk, "local_runtime", lambda: runtime)
    monkeypatch.setattr(_sdk, "connect_url", connect)
    monkeypatch.setattr(EnvTransport, "_env_or_fallback", client)
    return calls


def save_state(os_type, *, runtime_type="qemu-baremetal", native=False):
    sandbox_state.save(
        "box",
        runtime_type=runtime_type,
        image=Image.from_file("x.qcow2", os_type=os_type or "linux").to_dict(),
        host="localhost",
        api_port=15001,
        os_type=os_type,
        status="running",
    )
    if native:
        sandbox_state.update("box", services={"env": 3211})


@pytest.mark.parametrize("native", [True, False], ids=["sdk-state", "older-state"])
@pytest.mark.parametrize("os_type", GUESTS)
async def test_connect_by_name(os_type, native, asked):
    save_state(os_type, native=native)
    sb = await Sandbox.connect("box", local=True)
    assert (await sb.info()).os_type == os_type
    assert asked == []


@pytest.mark.parametrize("os_type", GUESTS)
@pytest.mark.parametrize("reopen", [Sandbox.resume, Sandbox.restart], ids=["resume", "restart"])
async def test_resume_and_restart(reopen, os_type, asked):
    save_state(os_type, native=True)
    sb = await reopen("box", local=True)
    assert (await sb.info()).os_type == os_type
    assert asked == []


@pytest.mark.parametrize("os_type", GUESTS)
async def test_resume_of_a_bare_metal_vm(os_type, asked, monkeypatch):
    save_state(os_type)

    async def resume(self, image, name):
        return RuntimeInfo(host="localhost", api_port=15001, name=name)

    monkeypatch.setattr(QEMUBaremetalRuntime, "resume", resume)
    sb = await Sandbox.resume("box", local=True)
    assert (await sb.info()).os_type == os_type
    assert asked == []


@pytest.mark.parametrize("os_type", GUESTS)
async def test_create_on_a_runtime_that_does_not_say_the_os(os_type, asked):
    class Runtime:
        async def start(self, image, name, **opts):
            return RuntimeInfo(host="localhost", api_port=15001, name=name)

    image = Image.from_file("x.qcow2", os_type=os_type, kind="vm")
    sb = await Sandbox.create(image, name="box", runtime=Runtime())
    assert (await sb.info()).os_type == os_type
    assert asked == []


@pytest.mark.parametrize("os_type", GUESTS)
async def test_connect_by_url_asks_the_guest(os_type, monkeypatch):
    async def client(self):
        return FakeEnv(os_family=os_type)

    monkeypatch.setattr(EnvTransport, "_env_or_fallback", client)
    sb = await Sandbox.connect(url="http://localhost:3211")
    assert (await sb.info()).os_type == os_type


async def test_a_guest_that_does_not_answer_leaves_the_os_unknown(asked):
    sb = await Sandbox.connect(url="http://localhost:3211")
    info = await sb.info()
    assert (info.status, info.os_type) == ("ready", None)
    assert len(asked) == 1


async def test_a_record_without_the_os_does_not_wait_for_the_guest(asked):
    save_state(None, native=True)
    sb = await Sandbox.connect("box", local=True)
    assert (await sb.info()).os_type is None
    assert asked == []
