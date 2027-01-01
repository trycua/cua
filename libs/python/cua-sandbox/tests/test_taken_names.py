"""A create under a name that is taken never costs the sandbox that has it."""

from __future__ import annotations

import importlib
import json
from types import SimpleNamespace

import pytest
from cua_sandbox import Image, Sandbox, sandbox_state
from cua_sandbox.runtime import native as native_module
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime.docker import DockerRuntime
from cua_sandbox.runtime.qemu import (
    NativeQEMURuntime,
    QEMUBaremetalRuntime,
    QEMUWSL2Runtime,
)

sandbox_module = importlib.import_module("cua_sandbox.sandbox")  # not the function

IMAGE = Image.from_registry("registry.example/app:1", kind="container")


class Core:
    """What cua-sandbox-core does with names: a create under a recorded one
    returns that sandbox, and records the token it is given, else keeps its own."""

    def __init__(self) -> None:
        self.tokens: dict[str, str] = {}
        self.deleted: list[str] = []

    async def create(self, options):
        path = sandbox_state._state_path(options.name)
        old = json.loads(path.read_text()) if path.exists() else {}
        self.tokens.setdefault(options.name, options.token)
        record = {
            "name": options.name,
            "runtime_type": "container",
            "host": "127.0.0.1",
            "api_port": 45000,
            "services": {},
            "env_token": options.token or old.get("env_token"),
        }
        path.write_text(json.dumps(record))
        return SimpleNamespace(overlay=self._overlay)

    async def _overlay(self, overlays, timeout_ms):
        raise RuntimeError("no root in the guest")

    async def delete(self, name):
        self.deleted.append(name)
        sandbox_state._state_path(name).unlink()


@pytest.fixture(autouse=True)
def core(monkeypatch, tmp_path):
    monkeypatch.delenv("CUA_SANDBOX_ENV_TOKEN", raising=False)
    monkeypatch.setattr(sandbox_state, "SANDBOX_STATE_DIR", tmp_path)
    fake = Core()
    monkeypatch.setattr(
        native_module, "local_runtime", lambda: SimpleNamespace(sandboxes=lambda: fake)
    )
    return fake


def _create(name="dev", **options):
    return Sandbox.create(
        IMAGE, name=name, local=True, runtime=DockerRuntime(), telemetry_enabled=False, **options
    )


async def test_an_ephemeral_sandbox_does_not_take_over_a_persistent_one(core):
    await _create()
    before = sandbox_state.load("dev")

    with pytest.raises(RuntimeError, match="'dev' already exists"):
        async with Sandbox.ephemeral(IMAGE, name="dev", local=True, runtime=DockerRuntime()):
            pytest.fail("the body must not run")

    assert core.deleted == []
    assert sandbox_state.load("dev") == before


@pytest.mark.parametrize("ephemeral", [True, False])
async def test_the_sandbox_of_an_ephemeral_block_is_not_shared(core, ephemeral):
    await DockerRuntime().start(IMAGE, "job", ephemeral=True)
    with pytest.raises(RuntimeError, match="already exists"):
        await DockerRuntime().start(IMAGE, "job", ephemeral=ephemeral)
    assert core.deleted == []


async def test_a_second_create_keeps_the_token_of_the_sandbox(core):
    first = await _create()
    second = await _create()
    token = core.tokens["dev"]
    assert token and sandbox_state.load("dev")["env_token"] == token
    assert sandbox_state.load("dev")["ephemeral"] is False
    assert first._runtime_info.env_token == second._runtime_info.env_token == token


@pytest.fixture
def guest(monkeypatch):
    """The steps that ran in the guest of each VM, in order. ``guest.error`` fails the next."""
    monkeypatch.setattr(
        native_module.native(), "resolve_image", lambda *args: SimpleNamespace(spacesd=True)
    )
    fake = SimpleNamespace(steps=[], error=None)

    async def apply_layers(self, info, image):
        fake.steps.append((info.name, image._files))
        if fake.error is not None:
            raise fake.error

    monkeypatch.setattr(native_module.NativeRuntime, "_apply_layers", apply_layers)
    return fake


VM = Image.from_registry("registry.example/desktop:1", kind="vm").copy("app.conf", "/etc/app.conf")


def _create_vm(name="dev"):
    return Sandbox.create(
        VM, name=name, local=True, runtime=NativeQEMURuntime(), telemetry_enabled=False
    )


async def test_a_second_create_does_not_copy_over_the_files_of_the_guest(core, guest):
    first = await _create_vm()
    assert guest.steps == [("dev", VM._files)]
    assert not first._runtime_info.preexisting

    second = await _create_vm()
    assert second._runtime_info.preexisting
    assert guest.steps == [("dev", VM._files)]


async def test_a_sandbox_made_by_another_program_keeps_its_files(core, guest):
    record = {"name": "dev", "runtime_type": "qemu", "services": {}}
    sandbox_state._state_path("dev").write_text(json.dumps(record))
    assert (await _create_vm())._runtime_info.preexisting
    assert guest.steps == []


async def test_a_second_create_finishes_the_steps_of_one_that_was_cut_short(
    core, guest, monkeypatch
):
    async def killed(self, name):
        """The process is gone before it can clean up."""

    guest.error = RuntimeError("killed")
    with monkeypatch.context() as patch:
        patch.setattr(native_module.NativeRuntime, "_delete_quietly", killed)
        with pytest.raises(RuntimeError, match="killed"):
            await _create_vm()

    # A create that fails does not cost the sandbox that was there, nor ends its setup.
    guest.error = RuntimeError("layer failed")
    with pytest.raises(RuntimeError, match="layer failed"):
        await _create_vm()
    assert core.deleted == [] and sandbox_state.load("dev")

    guest.error = None
    await _create_vm()
    await _create_vm()
    assert len(guest.steps) == 3


async def test_a_first_create_that_fails_deletes_its_sandbox(core, guest):
    guest.error = RuntimeError("layer failed")
    with pytest.raises(RuntimeError, match="layer failed"):
        await _create_vm("new")
    assert core.deleted == ["new"]


async def test_a_failed_overlay_keeps_a_sandbox_that_was_there(core):
    await _create()
    with pytest.raises(RuntimeError, match="no root"):
        await _create(overlay=[object()])
    assert core.deleted == [] and sandbox_state.load("dev")

    with pytest.raises(RuntimeError, match="no root"):
        await _create("new", overlay=[object()])
    assert core.deleted == ["new"]


@pytest.mark.parametrize(
    "record",
    [
        {"runtime_type": "qemu-baremetal", "disk_path": "/disk.qcow2"},
        {"runtime_type": "tart"},
        {"runtime_type": "direct", "services": {}},
        {"runtime_type": "e2b", "services": {}, "contrib_provider": "e2b"},
    ],
)
async def test_a_record_the_sdk_does_not_run_is_not_replaced(core, record):
    sandbox_state._state_path("dev").write_text(json.dumps({"name": "dev", **record}))
    with pytest.raises(RuntimeError, match="already exists"):
        await _create()
    assert core.tokens == {}
    assert sandbox_state.load("dev") == {"name": "dev", **record}


@pytest.mark.parametrize("runtime", [QEMUBaremetalRuntime, QEMUWSL2Runtime])
@pytest.mark.parametrize("ephemeral", [True, False])
async def test_legacy_qemu_refuses_a_name_on_record(monkeypatch, runtime, ephemeral):
    async def no_overlay(*args):
        pytest.fail("nothing may be made for a name that is taken")

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr(qemu, "_create_session_overlay", no_overlay)
    record = {"name": "vm", "runtime_type": "qemu-baremetal", "disk_path": "/only/copy.qcow2"}
    sandbox_state._state_path("vm").write_text(json.dumps(record))
    with pytest.raises(RuntimeError, match="'vm' already exists"):
        await runtime().start(
            Image.from_file("/other.qcow2", os_type="linux"), "vm", ephemeral=ephemeral
        )
    assert sandbox_state.load("vm") == record


def test_random_names_do_not_repeat():
    names = [sandbox_module._random_name() for _ in range(5000)]
    assert len(set(names)) == len(names)
    assert all(sandbox_module.validate_sandbox_name(name) == name for name in names)
