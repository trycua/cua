"""Checkpointing a Lume VM never deletes it, ephemeral or not.

Hermetic: a fake `lume serve` (httpx transport) and a fake cua SDK share one
table of VMs, so a delete by either one is visible to both.
"""

from __future__ import annotations

import asyncio
import json
import os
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
        self.run_payloads: list[dict] = []
        self.requests: list[tuple[str, str, int, str]] = []
        self.connected: set[str] = set()
        self.stop_response = httpx.Response(200, json={"message": "ok"})
        self.stop_works = True
        self.stop_drops_connection = False
        self.stop_loses_vm = False
        self.suspend_works = True
        self.clone_fails = False
        self.strip_state_on_lifecycle = False
        self.fail_after_suspend_strip = False
        self.fail_after_resume_strip = False
        self.require_running_on_first_connect = True

    def _rewrite_stripped_state(self, name: str, status: str) -> None:
        if not self.strip_state_on_lifecycle:
            return
        path = sandbox_state._state_path(name)
        if not path.exists():
            return
        path.write_text(
            json.dumps({"name": name, "runtime_type": "lume", "services": {}, "status": status})
        )
        os.chmod(path, 0o644)

    # lume serve

    def handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(
            (request.method, request.url.host, request.url.port or 80, request.url.path)
        )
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
        self.run_payloads.append(json.loads(request.content))
        self.vms[name]["status"] = "running"
        return httpx.Response(202, json={"message": "ok"})

    # cua SDK

    async def create(self, options):
        self.vms[options.name] = {"status": "running", "disk": f"disk of {options.name}"}
        self.connected.add(options.name)
        state_dir = sandbox_state.state_dir()
        state_dir.mkdir(parents=True, exist_ok=True)
        (state_dir / f"{options.name}.json").write_text(
            json.dumps(
                {"name": options.name, "runtime_type": "lume", "services": {}, "status": "running"}
            )
        )
        return SimpleNamespace()

    async def delete(self, name: str) -> None:
        self.events.append(("delete", name))
        self.vms.pop(name, None)
        self.connected.discard(name)
        sandbox_state.delete(name)

    async def connect(self, name: str):
        vm = self.vms.get(name)
        if (
            self.require_running_on_first_connect
            and name not in self.connected
            and vm is not None
            and vm.get("status") != "running"
        ):
            raise RuntimeError(f"sandbox {name} is {vm.get('status')}; resume it first")
        self.connected.add(name)

        async def suspend() -> None:
            self.events.append(("suspend", name))
            self._rewrite_stripped_state(name, "suspended")
            if self.fail_after_suspend_strip:
                self.fail_after_suspend_strip = False
                raise RuntimeError("suspend failed after rewrite")
            if self.suspend_works:
                self.vms[name]["status"] = "stopped"

        async def resume() -> None:
            self.events.append(("resume", name))
            self._rewrite_stripped_state(name, "running")
            if self.fail_after_resume_strip:
                self.fail_after_resume_strip = False
                raise RuntimeError("resume failed after rewrite")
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
        # Simulate a fresh process whose SDK handle cache starts empty.
        host.connected.clear()
        runtime = LumeRuntime()

    info = await runtime.checkpoint("vm", "one")

    assert info.name == "cua-ckpt-one"
    # SDK suspend/resume keeps state, gateway, setup share and ports in sync.
    assert host.events == [("suspend", "vm"), ("clone", "vm"), ("resume", "vm")]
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


@pytest.mark.parametrize(
    "other_runtime_type",
    ["container", "docker", "qemu", "qemu-docker", "managed", None],
)
async def test_checkpoint_ignores_colliding_non_lume_state_record(host, other_runtime_type):
    state_dir = sandbox_state.state_dir()
    state_dir.mkdir(parents=True, exist_ok=True)
    record = {"name": "vm", "services": {}}
    if other_runtime_type is not None:
        record["runtime_type"] = other_runtime_type
    (state_dir / "vm.json").write_text(json.dumps(record))
    host.vms["vm"] = {"status": "running"}

    await LumeRuntime().checkpoint("vm", "one")

    assert host.events == [("stop", "vm"), ("clone", "vm"), ("run", "vm")]
    assert host.vms["vm"]["status"] == "running"


@pytest.mark.parametrize(
    "lume_host, lume_port",
    [
        ("remote.example", 7777),
        ("192.0.2.10", 7777),
        ("localhost", 8888),
        ("127.0.0.1", 7787),
    ],
)
async def test_checkpoint_on_remote_or_custom_port_does_not_hijack_local_sdk(
    host, monkeypatch, lume_host, lume_port
):
    delivered: list[tuple[str, str]] = []

    async def deliver(self, name: str, lume_url: str) -> None:
        delivered.append((name, lume_url))

    monkeypatch.setattr(LumeRuntime, "_deliver_vnc_config", deliver)
    await LumeRuntime().start(IMAGE, "vm")
    delivered.clear()

    await LumeRuntime(lume_host=lume_host, lume_port=lume_port).checkpoint("vm", "one")

    assert host.events == [("stop", "vm"), ("clone", "vm"), ("run", "vm")]
    assert delivered == []
    post_targets = {(h, p) for m, h, p, _ in host.requests if m == "POST"}
    assert post_targets == {(lume_host, lume_port)}


async def test_checkpoint_uses_sdk_for_loopback_ipv4_default_port(host):
    await LumeRuntime().start(IMAGE, "vm")
    await LumeRuntime(lume_host="127.0.0.1", lume_port=7777).checkpoint("vm", "one")
    assert host.events == [("suspend", "vm"), ("clone", "vm"), ("resume", "vm")]


@pytest.mark.parametrize("ephemeral", [True, False], ids=["ephemeral", "persistent"])
async def test_suspend_resume_and_checkpoint_preserve_ephemeral_token_and_mode(
    host, monkeypatch, ephemeral
):
    monkeypatch.setenv("CUA_SANDBOX_ENV_TOKEN", "secret-token")
    host.strip_state_on_lifecycle = True
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm", ephemeral=ephemeral)
    path = sandbox_state._state_path("vm")

    await runtime.suspend("vm")
    state = sandbox_state.load("vm")
    assert state["status"] == "suspended"
    assert state["ephemeral"] is ephemeral
    assert state["env_token"] == "secret-token"
    assert (path.stat().st_mode & 0o777) == 0o600

    resumed = await runtime.resume(None, "vm")
    state = sandbox_state.load("vm")
    assert state["status"] == "running"
    assert state["ephemeral"] is ephemeral
    assert state["env_token"] == "secret-token"
    assert resumed.env_token == "secret-token"
    assert (path.stat().st_mode & 0o777) == 0o600

    host.connected.clear()
    await LumeRuntime().checkpoint("vm", "one")
    state = sandbox_state.load("vm")
    assert state["ephemeral"] is ephemeral
    assert state["env_token"] == "secret-token"
    assert (path.stat().st_mode & 0o777) == 0o600

    host.events.clear()
    await LumeRuntime(ephemeral=not ephemeral).stop("vm")
    assert host.events == [("delete" if ephemeral else "suspend", "vm")]


async def test_failed_suspend_and_resume_still_restore_state_fields(host, monkeypatch):
    monkeypatch.setenv("CUA_SANDBOX_ENV_TOKEN", "secret-token")
    host.strip_state_on_lifecycle = True
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm", ephemeral=True)
    path = sandbox_state._state_path("vm")

    host.fail_after_suspend_strip = True
    with pytest.raises(RuntimeError, match="suspend failed"):
        await runtime.suspend("vm")
    state = sandbox_state.load("vm")
    assert state["ephemeral"] is True
    assert state["env_token"] == "secret-token"
    assert (path.stat().st_mode & 0o777) == 0o600

    await runtime.suspend("vm")
    host.fail_after_resume_strip = True
    with pytest.raises(RuntimeError, match="resume failed"):
        await runtime.resume(None, "vm")
    state = sandbox_state.load("vm")
    assert state["ephemeral"] is True
    assert state["env_token"] == "secret-token"
    assert (path.stat().st_mode & 0o777) == 0o600


async def test_suspend_does_not_add_missing_fields_to_legacy_record(host):
    host.vms["vm"] = {"status": "running"}
    host.strip_state_on_lifecycle = True
    sandbox_state.state_dir().mkdir(parents=True, exist_ok=True)
    sandbox_state._state_path("vm").write_text(
        json.dumps({"name": "vm", "runtime_type": "lume", "services": {}})
    )

    await LumeRuntime().suspend("vm")
    state = sandbox_state.load("vm")
    assert "ephemeral" not in state
    assert "env_token" not in state


async def test_sdk_suspend_that_never_stops_vm_is_not_cloned(host):
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm")
    host.suspend_works = False

    with pytest.raises(RuntimeError, match="did not stop"):
        await runtime.checkpoint("vm", "one")
    assert host.events == [("suspend", "vm")]


@pytest.mark.parametrize(
    "opts",
    [{"no_display": True}, {"no_display": True, "shared_directories": []}],
    ids=["no-display-true", "no-display-true-empty-shares"],
)
async def test_checkpoint_default_opts_keep_sdk_resume(host, opts):
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm")

    await runtime.checkpoint("vm", "one", **opts)

    assert host.events == [("suspend", "vm"), ("clone", "vm"), ("resume", "vm")]


@pytest.mark.parametrize(
    "opts, expected_payload",
    [
        ({"no_display": False}, {"noDisplay": False, "sharedDirectories": []}),
        (
            {"shared_directories": [{"hostPath": "/shared", "readOnly": True}]},
            {
                "noDisplay": True,
                "sharedDirectories": [{"hostPath": "/shared", "readOnly": True}],
            },
        ),
    ],
    ids=["no-display-false", "custom-shared-dirs"],
)
async def test_checkpoint_non_default_opts_use_lume_run(host, opts, expected_payload):
    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm")

    await runtime.checkpoint("vm", "one", **opts)

    assert host.events == [("stop", "vm"), ("clone", "vm"), ("run", "vm")]
    assert host.run_payloads == [expected_payload]


async def test_checkpoint_redelivers_vnc_config_only_when_local_vm_restarts(host, monkeypatch):
    delivered: list[tuple[str, str]] = []

    async def deliver(self, name: str, lume_url: str) -> None:
        delivered.append((name, lume_url))

    monkeypatch.setattr(LumeRuntime, "_deliver_vnc_config", deliver)

    runtime = LumeRuntime()
    await runtime.start(IMAGE, "vm")
    delivered.clear()
    await runtime.checkpoint("vm", "one")
    assert delivered == [("vm", "http://localhost:7777")]

    delivered.clear()
    host.vms["stopped-vm"] = {"status": "stopped"}
    await runtime.checkpoint("stopped-vm", "two")
    assert delivered == []

    delivered.clear()
    host.vms["stuck-vm"] = {"status": "running"}
    host.stop_works = False
    with pytest.raises(RuntimeError, match="did not stop"):
        await runtime.checkpoint("stuck-vm", "three")
    assert delivered == []


async def test_a_start_cancelled_at_its_last_step_leaves_no_new_vm(host, monkeypatch):
    delivering = asyncio.Event()

    async def deliver(self, name, lume_url):
        delivering.set()
        await asyncio.Event().wait()

    async def start(self, image, name, **opts):
        await host.create(SimpleNamespace(name=name))
        return SimpleNamespace(preexisting=name == "mine")

    monkeypatch.setattr(LumeRuntime, "_deliver_vnc_config", deliver)
    monkeypatch.setattr(native_module.NativeRuntime, "start", start)
    for name in ("mine", "new"):
        delivering.clear()
        task = asyncio.create_task(LumeRuntime().start(IMAGE, name))
        await delivering.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
    assert list(host.vms) == ["mine"]  # that one was there before
