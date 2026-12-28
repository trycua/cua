"""Checkpointing a Lume VM never deletes it, ephemeral or not.

Hermetic: a fake `lume serve` (httpx transport) and a fake cua SDK share one
table of VMs, so a delete by either one is visible to both.
"""

from __future__ import annotations

import json
from types import SimpleNamespace

import httpx
import pytest
from cua_sandbox import sandbox_state
from cua_sandbox.image import Image
from cua_sandbox.runtime import native as native_module
from cua_sandbox.runtime.docker import DockerRuntime
from cua_sandbox.runtime.lume import LumeRuntime
from cua_sandbox.runtime.qemu import NativeQEMURuntime

IMAGE = Image.from_registry("registry.example/macos:26", os_type="macos")


class FakeHost:
    """The VMs of one Mac, as `lume serve` and the cua SDK see them."""

    def __init__(self) -> None:
        self.vms: dict[str, dict] = {}
        self.events: list[tuple[str, str]] = []
        self.stop_response = httpx.Response(200, json={"message": "ok"})
        self.stop_works = True
        self.stop_drops_connection = False
        self.stop_loses_vm = False
        self.clone_fails = False

    # lume serve

    def handle(self, request: httpx.Request) -> httpx.Response:
        parts = request.url.path.removeprefix("/lume/vms/").split("/")
        name = parts[0]
        if request.method == "GET":
            if name not in self.vms:
                return httpx.Response(400, json={"message": f"Virtual machine not found: {name}"})
            return httpx.Response(200, json={"name": name, **self.vms[name]})
        assert request.method == "POST", f"unexpected {request.method} {request.url}"
        if name == "clone":
            body = json.loads(request.content)
            source, target = body["name"], body["newName"]
            self.events.append(("clone", source))
            assert self.vms[source]["status"] == "stopped", "cloned a running VM"
            if self.clone_fails:
                return httpx.Response(500, json={"message": "disk full"})
            self.vms[target] = dict(self.vms[source])
            return httpx.Response(200, json={"message": "ok"})
        self.events.append((parts[1], name))
        if parts[1] == "stop":
            if self.stop_loses_vm:
                del self.vms[name]
            elif self.stop_works:
                self.vms[name]["status"] = "stopped"
            if self.stop_drops_connection:
                raise httpx.ReadError("connection dropped")
            return self.stop_response
        assert parts[1] == "run"
        self.vms[name]["status"] = "running"
        return httpx.Response(202, json={"message": "ok"})

    # cua SDK

    async def create(self, options):
        self.vms[options.name] = {"status": "running", "disk": f"disk of {options.name}"}
        state_dir = sandbox_state.state_dir()
        state_dir.mkdir(parents=True, exist_ok=True)
        (state_dir / f"{options.name}.json").write_text(
            json.dumps({"name": options.name, "runtime_type": "lume", "services": {}})
        )
        return SimpleNamespace()

    async def delete(self, name: str) -> None:
        self.events.append(("delete", name))
        self.vms.pop(name, None)
        sandbox_state.delete(name)

    async def connect(self, name: str):
        async def suspend() -> None:
            self.events.append(("suspend", name))
            self.vms[name]["status"] = "stopped"

        async def resume() -> None:
            self.events.append(("resume", name))
            self.vms[name]["status"] = "running"

        return SimpleNamespace(suspend=suspend, resume=resume)


@pytest.fixture
def host(monkeypatch):
    fake = FakeHost()
    real_client = httpx.AsyncClient
    monkeypatch.setattr(
        "cua_sandbox.runtime.lume.httpx.AsyncClient",
        lambda **kwargs: real_client(**{**kwargs, "transport": httpx.MockTransport(fake.handle)}),
    )
    sdk = SimpleNamespace(
        SandboxCreateOptions=lambda **kwargs: SimpleNamespace(**kwargs),
        CuaError=SimpleNamespace(InvalidPlacement=ValueError, InvalidArgument=ValueError),
    )
    monkeypatch.setattr(native_module, "native", lambda: sdk)
    monkeypatch.setattr(
        native_module, "local_runtime", lambda: SimpleNamespace(sandboxes=lambda: fake)
    )
    monkeypatch.setattr(LumeRuntime, "_STOP_SETTLE_TIMEOUT", 0.02)
    monkeypatch.setattr(LumeRuntime, "_STOP_POLL_INTERVAL", 0.001)
    return fake


@pytest.mark.parametrize("fresh_runtime", [False, True], ids=["same-runtime", "fresh-runtime"])
@pytest.mark.parametrize("ephemeral", [True, False], ids=["ephemeral", "persistent"])
async def test_checkpoint_of_a_running_vm_stops_clones_and_restarts_it(
    host, ephemeral, fresh_runtime
):
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm", ephemeral=ephemeral)
    if fresh_runtime:
        runtime = LumeRuntime()

    info = await runtime.checkpoint("vm", "one")

    assert info.name == "cua-ckpt-one"
    # The SDK's resume gives the guest its setup share and ports back.
    assert host.events == [("stop", "vm"), ("clone", "vm"), ("resume", "vm")]
    assert host.vms == {
        "vm": {"status": "running", "disk": "disk of vm"},
        "cua-ckpt-one": {"status": "stopped", "disk": "disk of vm"},
    }
    assert sandbox_state.load("vm")["ephemeral"] is ephemeral


async def test_checkpoint_of_a_vm_without_a_record_restarts_it_through_lume(host):
    host.vms["vm"] = {"status": "running"}
    await LumeRuntime().checkpoint("vm", "one")
    assert host.events == [("stop", "vm"), ("clone", "vm"), ("run", "vm")]
    assert host.vms["vm"]["status"] == "running"


async def test_checkpoint_of_a_stopped_vm_leaves_it_stopped(host):
    host.vms["vm"] = {"status": "stopped"}
    await LumeRuntime().checkpoint("vm", "one")
    assert host.events == [("clone", "vm")]
    assert host.vms["vm"]["status"] == "stopped"


async def test_a_failed_clone_still_restarts_the_vm(host):
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm")
    host.clone_fails = True
    with pytest.raises(RuntimeError, match="disk full"):
        await runtime.checkpoint("vm", "one")
    assert host.vms == {"vm": {"status": "running", "disk": "disk of vm"}}


async def test_a_vm_that_does_not_stop_is_not_cloned(host):
    host.vms["vm"] = {"status": "running"}
    host.stop_works = False
    host.stop_response = httpx.Response(500, json={"message": "stop refused"})
    with pytest.raises(RuntimeError, match="did not stop.*stop refused"):
        await LumeRuntime().checkpoint("vm", "one")
    assert host.events == [("stop", "vm")]
    assert host.vms == {"vm": {"status": "running"}}


async def test_a_dropped_stop_connection_counts_when_the_vm_did_stop(host):
    host.vms["vm"] = {"status": "running"}
    host.stop_drops_connection = True
    await LumeRuntime().checkpoint("vm", "one")
    assert host.events == [("stop", "vm"), ("clone", "vm"), ("run", "vm")]


async def test_a_vm_gone_after_the_stop_is_neither_cloned_nor_restarted(host):
    host.vms["vm"] = {"status": "running"}
    host.stop_loses_vm = True
    with pytest.raises(RuntimeError, match="no longer exists"):
        await LumeRuntime().checkpoint("vm", "one")
    assert host.events == [("stop", "vm")]


async def test_checkpoint_refuses_a_missing_or_provisioning_vm(host):
    with pytest.raises(RuntimeError, match="no such VM"):
        await LumeRuntime().checkpoint("vm", "one")
    host.vms["vm"] = {"status": "provisioning"}
    with pytest.raises(RuntimeError, match="'provisioning'"):
        await LumeRuntime().checkpoint("vm", "one")
    assert host.events == []


@pytest.mark.parametrize("ephemeral", [True, False], ids=["ephemeral", "persistent"])
async def test_a_fresh_runtime_stops_a_vm_the_way_it_was_created(host, ephemeral):
    await LumeRuntime().start(IMAGE, "vm", ephemeral=ephemeral)
    # The constructor's default is the opposite: the record decides.
    await LumeRuntime(ephemeral=not ephemeral).stop("vm")
    assert host.events == [("delete" if ephemeral else "suspend", "vm")]
    assert ("vm" in host.vms) is not ephemeral


@pytest.mark.parametrize("runtime_type", [LumeRuntime, DockerRuntime, NativeQEMURuntime])
@pytest.mark.parametrize("record", [None, {"name": "vm", "services": {}}], ids=["none", "old"])
async def test_stop_keeps_a_sandbox_not_known_to_be_ephemeral(host, runtime_type, record):
    host.vms["vm"] = {"status": "running"}
    if record is not None:
        sandbox_state.state_dir().mkdir(parents=True, exist_ok=True)
        (sandbox_state.state_dir() / "vm.json").write_text(json.dumps(record))
    await runtime_type().stop("vm")
    assert host.events == [("suspend", "vm")]
    assert host.vms == {"vm": {"status": "stopped"}}


async def test_delete_removes_a_persistent_vm(host):
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm", ephemeral=False)
    await runtime.delete("vm")
    assert host.vms == {}
