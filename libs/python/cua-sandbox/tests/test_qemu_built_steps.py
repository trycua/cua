"""Steps that are built into a VM's disk are not asked for again when it starts."""

from __future__ import annotations

import json
from types import SimpleNamespace

import pytest
from cua_sandbox import Image, Unsupported, sandbox_state
from cua_sandbox.builder import build
from cua_sandbox.options import tcp
from cua_sandbox.runtime import native as native_module
from cua_sandbox.runtime.native import NativeRuntime
from cua_sandbox.runtime.qemu import (
    NativeQEMURuntime,
    QEMUBaremetalRuntime,
    QEMUDockerRuntime,
    QEMUWSL2Runtime,
)


@pytest.fixture
def host(monkeypatch, tmp_path):
    """The image builder and the SDK, both recording what they are asked for."""
    seen = SimpleNamespace(built=[], created=[], applied=[], session=tmp_path / "session.qcow2")

    async def create_session_disk(image, name, *, base_disk=None):
        seen.built.append((image, name, base_disk))
        seen.session.write_bytes(b"session")
        return seen.session

    class Sandboxes:
        async def create(self, options):
            seen.created.append(options)
            record = {"name": options.name, "host": "127.0.0.1", "services": {"env": 3211}}
            state = sandbox_state.state_dir()
            state.mkdir(parents=True, exist_ok=True)
            (state / f"{options.name}.json").write_text(json.dumps(record))
            return SimpleNamespace()

    async def apply_layers(self, info, image):
        if build.has_build_work(image):
            seen.applied.append(image)

    monkeypatch.delenv("CUA_SANDBOX_LEGACY_QEMU", raising=False)
    monkeypatch.setattr(build, "create_session_disk", create_session_disk)
    monkeypatch.setattr(NativeRuntime, "_apply_layers", apply_layers)
    sdk = SimpleNamespace(sandboxes=Sandboxes)
    monkeypatch.setattr(native_module, "local_runtime", lambda: sdk)
    return seen


@pytest.fixture
def disk(tmp_path):
    path = tmp_path / "base.qcow2"
    path.write_bytes(b"base")
    return path


@pytest.mark.parametrize(
    "runtime", [NativeQEMURuntime, QEMUBaremetalRuntime, QEMUDockerRuntime, QEMUWSL2Runtime]
)
@pytest.mark.parametrize("step", ["run", "env", "copy"])
async def test_the_steps_of_a_disk_image_are_built_once(host, disk, runtime, step):
    image = Image.from_file(str(disk), os_type="linux")
    image = {
        "run": lambda: image.run("git clone https://example.com/app /app"),
        "env": lambda: image.env(MODE="test"),
        "copy": lambda: image.copy(str(disk), "/srv/"),
    }[step]()

    await runtime().start(image, "box")

    assert host.built == [(image, "box", disk)]
    assert [options.image for options in host.created] == [f"disk:{host.session}"]
    assert host.applied == []


async def test_a_disk_option_replaces_the_disk_of_a_registry_image(host, disk):
    image = Image.from_registry("registry.example/desktop:1", kind="vm").run("true")
    await NativeQEMURuntime().start(image, "box", disk_path=str(disk))
    assert host.built == [(image, "box", disk)]
    assert host.created[0].image == f"disk:{host.session}"
    assert host.applied == []


async def test_windows_from_an_iso_starts_with_its_steps_and_env(host):
    """Nothing can hand a Windows VM an environment at start, and the SDK refuses one."""
    image = Image.windows("11").winget_install("Git.Git").env(MODE="test")
    await QEMUBaremetalRuntime().start(image, "box")
    assert host.built == [(image, "box", None)]
    assert host.created[0].os == "windows" and host.created[0].env == {}
    assert host.applied == []


async def test_an_env_given_to_the_sandbox_is_not_dropped(host, disk):
    """Only the image's own is on the disk. On Windows the SDK says it cannot set one."""
    linux = Image.from_file(str(disk), os_type="linux").env(MODE="image", KEEP="1")
    await NativeQEMURuntime().start(linux, "linux", env={"MODE": "sandbox"})
    windows = Image.from_file(str(disk), os_type="windows").env(MODE="image")
    await NativeQEMURuntime().start(windows, "windows", env={"OTHER": "1"})
    assert [options.env for options in host.created] == [
        {"MODE": "sandbox", "KEEP": "1"},
        {"OTHER": "1"},
    ]


async def test_probes_run_during_the_start_of_a_built_disk(host, disk):
    image = Image.from_file(str(disk), os_type="linux").run("systemctl enable app")
    await NativeQEMURuntime().start(image, "box", services={"app": 8080}, wait_for=[tcp("app")])
    assert [probe.service for probe in host.created[0].wait_for] == ["app"]


async def test_a_taken_name_is_refused_before_the_build(host, disk):
    image = Image.from_file(str(disk), os_type="linux").run("true")
    await NativeQEMURuntime().start(image, "box", ephemeral=False)
    with pytest.raises(RuntimeError, match="already exists"):
        await NativeQEMURuntime().start(image, "box", ephemeral=True)
    assert len(host.built) == len(host.created) == 1


async def test_a_failed_start_removes_the_built_session_disk(host, disk, monkeypatch):
    class Sandboxes:
        async def create(self, options):
            raise RuntimeError("no memory")

    sdk = SimpleNamespace(sandboxes=Sandboxes)
    monkeypatch.setattr(native_module, "local_runtime", lambda: sdk)
    image = Image.from_file(str(disk), os_type="linux").run("true")
    with pytest.raises(RuntimeError, match="no memory"):
        await NativeQEMURuntime().start(image, "box")
    assert host.built and not host.session.exists() and disk.exists()


@pytest.mark.parametrize("spacesd", [True, False])
async def test_a_registry_image_still_takes_its_steps_after_boot(host, monkeypatch, spacesd):
    monkeypatch.setattr(
        native_module.native(),
        "resolve_image",
        lambda *args: SimpleNamespace(spacesd=spacesd),
    )
    image = Image.from_registry("registry.example/desktop:1", kind="vm").run("true")
    if spacesd:
        await NativeQEMURuntime().start(image, "box")
        assert host.applied == [image]
    else:
        with pytest.raises(Unsupported, match="does not run"):
            await NativeQEMURuntime().start(image, "box")
    assert host.built == []
