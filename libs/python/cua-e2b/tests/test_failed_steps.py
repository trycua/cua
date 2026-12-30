"""What a step that fails halfway leaves behind, and what it reports: a VM that
was created but never handed out, a volume that is half deleted, an error that
was taken for success."""

from __future__ import annotations

import subprocess
import types

import pytest
from e2b import AsyncSandbox, AsyncVolume, SandboxNotFoundException, _backend
from e2b._backend import set_backend
from e2b.api import SandboxCreateResponse
from e2b.exceptions import InvalidArgumentException, VolumeException
from e2b.template import _engine
from fake_backend import CuaError, FakeBackend, NotFound, Transport


@pytest.fixture
def backend():
    b = FakeBackend()
    b.permissive = True
    set_backend(b)
    yield b
    set_backend(None)


# -- the real backend: a create that fails after the VM exists -----------------


class Client:
    """The SDK calls of a create. Signed out, so Spaces cannot be listed."""

    def __init__(self):
        self.spaces_alive: dict = {}
        self.fail_open = False

    def spaces(self):
        return self

    def sandboxes(self):
        return types.SimpleNamespace(checkpoints=self._checkpoints, list=self._none)

    async def _checkpoints(self):
        return [types.SimpleNamespace(name="snap")]

    async def _none(self, *args):
        return []

    async def list(self):
        raise type("Unauthenticated", (CuaError,), {})("signed out")

    def _new(self, name):
        info = types.SimpleNamespace(id=f"id-of-{name}", name=name, power_state="")
        self.spaces_alive[info.id] = info
        return info

    async def create(self, options):
        return types.SimpleNamespace(space=self._new(options.name))

    async def fork(self, source, name):
        return await self.space(self._new(name).id)

    async def add(self, url, token, name):
        return self._new(name)

    async def space(self, ref):
        if self.fail_open:
            raise Transport("the daemon went away")
        info = self.spaces_alive[ref]
        return types.SimpleNamespace(info=lambda: info, spacesd=lambda: object())

    async def delete(self, ref):
        del self.spaces_alive[ref]


@pytest.fixture
def client(monkeypatch, tmp_path):
    monkeypatch.setenv("CUA_HOME", str(tmp_path))
    for var in ("CUA_E2B_ON", "CUA_E2B_TEMPLATES", "CUA_E2B_IMAGE"):
        monkeypatch.delenv(var, raising=False)
    monkeypatch.setattr(_backend, "_HAS_SPACE_FORK", True)
    return Client()


def _full_disk(*args, **kwargs):
    raise OSError(28, "No space left on device")


@pytest.mark.parametrize("template", [None, "snap"])
async def test_a_vm_whose_record_cannot_be_saved_is_deleted(client, monkeypatch, template):
    monkeypatch.setattr(_backend, "_save_record", _full_disk)
    with pytest.raises(OSError, match="No space left"):
        await _backend.CuaBackend(client=client).create(template)
    assert client.spaces_alive == {}


async def test_a_vm_that_cannot_be_opened_is_deleted(client):
    client.fail_open = True
    with pytest.raises(Transport, match="went away"):
        await _backend.CuaBackend(client=client).create(None)
    assert client.spaces_alive == {}


async def test_a_fork_whose_cold_boot_fails_is_deleted(client, monkeypatch):
    async def reboot(self):
        raise Transport("the guest did not come back")

    monkeypatch.setattr(_backend.CuaMachine, "reboot", reboot)
    _backend._save_record("snapshot/snap", {"cold": True})
    with pytest.raises(Transport, match="did not come back"):
        await _backend.CuaBackend(client=client).create("snap")
    assert client.spaces_alive == {}


async def test_a_direct_machine_is_released_when_the_record_cannot_be_saved(client, monkeypatch):
    monkeypatch.setenv("CUA_E2B_ON", "direct:http://1.2.3.4:5")
    backend = _backend.CuaBackend(client=client)
    with monkeypatch.context() as patch:
        patch.setattr(_backend, "_save_record", _full_disk)
        with pytest.raises(OSError, match="No space left"):
            await backend.create(None)
    assert backend._direct == {} and backend._direct_claims == {"http://1.2.3.4:5": 0}
    assert client.spaces_alive == {}


async def test_the_first_error_survives_a_failed_cleanup(client, monkeypatch):
    async def delete(ref):
        raise Transport("cannot delete either")

    monkeypatch.setattr(client, "delete", delete)
    monkeypatch.setattr(_backend, "_save_record", _full_disk)
    with pytest.raises(OSError, match="No space left"):
        await _backend.CuaBackend(client=client).create(None)


async def test_create_reports_its_own_error_when_the_kill_fails_too(backend, monkeypatch):
    async def fail(self, *args):
        raise ValueError("the first error")

    async def kill(self, **opts):
        raise Transport("the cleanup error")

    monkeypatch.setattr(AsyncSandbox, "_set_lifetime", fail)
    monkeypatch.setattr(AsyncSandbox, "kill", kill)
    with pytest.raises(ValueError, match="the first error"):
        await AsyncSandbox.create()


# -- connect -------------------------------------------------------------------


def _failing_resume(machine, error):
    async def resume(reboot=False):
        raise error

    machine.resume = resume


async def test_connect_fails_when_a_sandbox_paused_at_its_timeout_does_not_resume(backend):
    sb = await AsyncSandbox.create()
    machine = backend.machines[sb.sandbox_id]
    machine.suspended = True  # by the daemon: this handle has not seen it
    _failing_resume(machine, Transport("not enough memory"))
    with pytest.raises(Exception, match="not enough memory"):
        await sb.connect()


async def test_connect_fails_when_the_sandbox_is_gone(backend):
    sb = await AsyncSandbox.create()
    machine = backend.machines[sb.sandbox_id]
    machine.deleted = True
    _failing_resume(machine, NotFound(sb.sandbox_id))
    with pytest.raises(SandboxNotFoundException, match="not found"):
        await sb.connect()


async def test_connect_to_a_running_sandbox_needs_no_resume(backend):
    sb = await AsyncSandbox.create()
    _failing_resume(backend.machines[sb.sandbox_id], CuaError("already running"))
    assert await sb.connect() is sb


# -- volumes -------------------------------------------------------------------


async def test_a_volume_that_was_half_deleted_can_be_deleted_again(backend):
    volume = await AsyncVolume.create("data")
    await volume.write_file("zz-last.txt", "old")
    delete = backend.volume.volume_delete

    async def fail_on_the_file(path, if_etag, view):
        if path.endswith("zz-last.txt"):
            raise Transport("the store went away")
        await delete(path, if_etag, view)

    backend.volume.volume_delete = fail_on_the_file
    with pytest.raises(Transport):
        await AsyncVolume.destroy("data")
    backend.volume.volume_delete = delete

    assert await AsyncVolume.destroy("data") is True
    assert backend.volume.files == {}


async def test_a_volume_that_could_not_be_created_is_an_error(backend, monkeypatch):
    async def refuse(*args):
        raise CuaError("the volume store does not exist on this machine")

    monkeypatch.setattr(backend.volume, "volume_write", refuse)
    with pytest.raises(VolumeException, match="does not exist"):
        await AsyncVolume.create("data")


@pytest.mark.parametrize("name", ["..", ".", "", "../data", "data/sub", "data/", ".hidden"])
async def test_a_volume_id_cannot_lead_out_of_the_volume_folder(backend, name):
    # What a marker outside of `e2b-volumes` would open.
    backend.volume.files[f"e2b-volumes/{name}/.e2b-volume.json"] = b"{}"
    for call in (AsyncVolume.connect, AsyncVolume.get_info, AsyncVolume.destroy):
        with pytest.raises(InvalidArgumentException, match="one folder name"):
            await call(name)
    backend.volume_mounted = True
    with pytest.raises(InvalidArgumentException, match="one folder name"):
        await AsyncSandbox.create(volume_mounts={"/data": name})
    assert all(m.deleted for m in backend.machines.values())


async def _mount_command(backend, monkeypatch, tmp_path, path):
    """The guest command of `volume_mounts={path: "data"}`, for the shell of this
    machine; the volume is in `tmp_path`."""
    monkeypatch.setattr("e2b.volume.mount_source", lambda name: str(tmp_path / "vol" / name))
    backend.volume_mounted = True
    sb = await AsyncSandbox.create(volume_mounts={str(path): "data"})
    commands = [s["argv"][-1] for s in backend.machines[sb.sandbox_id].spawned]
    return next(c for c in commands if "ln -sfn" in c)


@pytest.mark.parametrize("existing", ["nothing", "empty directory", "old link"])
async def test_a_mounted_path_is_the_volume(backend, monkeypatch, tmp_path, existing):
    path = tmp_path / "my work" / "data dir"
    if existing != "nothing":
        path.parent.mkdir()
    if existing == "empty directory":
        path.mkdir()
    elif existing == "old link":
        path.symlink_to(tmp_path)
    command = await _mount_command(backend, monkeypatch, tmp_path, path)
    subprocess.run(["sh", "-c", command], check=True, cwd=tmp_path)
    (path / "f").write_text("kept")
    assert (tmp_path / "vol" / "data" / "f").read_text() == "kept"
    assert sorted(p.name for p in tmp_path.iterdir()) == ["my work", "vol"]


async def test_a_mount_over_a_directory_with_files_fails(backend, monkeypatch, tmp_path):
    path = tmp_path / "work"
    path.mkdir()
    (path / "f").write_text("guest file")
    command = await _mount_command(backend, monkeypatch, tmp_path, path)
    result = subprocess.run(["sh", "-c", command], capture_output=True)
    assert result.returncode != 0 and b"not empty" in result.stderr
    assert [p.name for p in path.iterdir()] == ["f"]


async def test_a_fork_whose_record_cannot_be_saved_is_deleted(backend, monkeypatch):
    sb = await AsyncSandbox.create()

    def refuse(sandbox_id, **fields):
        raise _backend.StateFileError("the state file is damaged")

    monkeypatch.setattr(backend, "annotate", refuse)
    [error] = await sb.fork()
    assert isinstance(error, _backend.StateFileError)
    [fork] = [m for name, m in backend.machines.items() if name != sb.sandbox_id]
    assert fork.deleted and not backend.machines[sb.sandbox_id].deleted


async def test_a_failed_fork_reports_why_when_it_cannot_be_deleted_either(backend, monkeypatch):
    sb = await AsyncSandbox.create()

    def refuse(sandbox_id, **fields):
        raise _backend.StateFileError("the state file is damaged")

    async def kill(self, **opts):
        raise Transport("the daemon went away")

    monkeypatch.setattr(backend, "annotate", refuse)
    monkeypatch.setattr(AsyncSandbox, "kill", kill)
    [error] = await sb.fork()
    assert isinstance(error, _backend.StateFileError)


async def test_creating_an_existing_volume_returns_it(backend):
    first = await AsyncVolume.create("data")
    await first.write_file("a.txt", "kept")
    again = await AsyncVolume.create("data")
    assert await again.read_file("a.txt") == "kept"


# -- templates and reprs -------------------------------------------------------


async def test_a_saved_template_survives_a_builder_that_cannot_be_deleted(backend, monkeypatch):
    async def kill(self, **opts):
        raise Transport("the daemon went away")

    monkeypatch.setattr(AsyncSandbox, "kill", kill)
    logs: list = []
    build = types.SimpleNamespace(template_id="app", build_id="b1", resources={}, files={})
    spec = {"fromTemplate": "base", "steps": []}
    snapshot = await _engine._vm_build(build, spec, lambda level, text: logs.append((level, text)))
    assert snapshot == "app-b1"
    assert any(level == "warn" and "the daemon went away" in text for level, text in logs)


def test_keys_and_tokens_are_not_in_the_repr():
    assert "s3cret" not in repr(_engine.BuildClient(api_params={"api_key": "s3cret"}))
    response = SandboxCreateResponse("sbx", None, "1", "s3cret", "s3cret")
    assert "s3cret" not in repr(response) and "sbx" in repr(response)
