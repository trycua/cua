"""The app scripts of a Windows guest are PowerShell: they run as script files, not
in ``bash``, which Windows does not have."""

from __future__ import annotations

import codecs
import sys
from types import SimpleNamespace

import pytest
from cua_sandbox.builder.executor import LayerExecutor
from cua_sandbox.interfaces.apps import Apps
from cua_sandbox.transport import env as env_module
from cua_sandbox.transport.env import EnvTransport

from tests._windows_env import WindowsEnv

#: Quotes of every kind, text that is not ASCII, and more than a command line holds.
SCRIPT = "$a = \"it's %PATH%\"\nWrite-Host 'caf\u00e9 \u2019'\n" + "# padding\n" * 2000 + "exit 0\n"
LAYER = {"type": "app_install", "app_id": "godot-engine"}


@pytest.fixture
def scripts(tmp_path, monkeypatch):
    directory = tmp_path / "apps/godot-engine/windows"
    directory.mkdir(parents=True)
    for kind in ("install", "launch"):
        (directory / f"{kind}.ps1").write_bytes(f"# {kind}\n{SCRIPT}".encode())
    module = SimpleNamespace(__file__=str(tmp_path / "__init__.py"))
    monkeypatch.setitem(sys.modules, "cua_sandbox_apps", module)
    return directory


@pytest.fixture
def guest(monkeypatch):
    sdk = SimpleNamespace(SpacesdCommand=SimpleNamespace, PtySize=SimpleNamespace)
    monkeypatch.setattr(env_module, "native", lambda: sdk)
    return WindowsEnv()


def apps(guest) -> Apps:
    async def client():
        return guest

    return Apps(EnvTransport(env_factory=client, environment="windows"), "windows")


def file(kind: str) -> bytes:
    return codecs.BOM_UTF8 + f"# {kind}\n{SCRIPT}".encode()


async def test_install_runs_the_script_file(scripts, guest):
    result = await apps(guest).install("godot-engine")
    assert (result.returncode, result.stdout) == (0, "done\r\n"), result.stderr
    assert guest.ran == [file("install")]
    assert guest.files == {}


async def test_install_reports_the_exit_code_of_the_script(scripts, guest):
    guest.exit_code = 3
    assert (await apps(guest).install("godot-engine")).returncode == 3


async def test_launch_runs_the_script_file_in_a_terminal(scripts, guest):
    result = await apps(guest).launch("godot-engine")
    assert (result.returncode, result.stdout) == (0, "100")
    assert guest.terminal_ran == [file("launch")]
    assert guest.files == {}


async def test_an_image_layer_runs_the_script_file(scripts, guest):
    executor = LayerExecutor(guest, os_type="windows")
    await executor.execute_layers([LAYER])
    assert guest.ran == [file("install")]
    assert guest.files == {}
    guest.exit_code = 3
    with pytest.raises(RuntimeError, match="exit code 3"):
        await executor.execute_layers([LAYER])


async def test_a_script_keeps_one_byte_order_mark(scripts, guest):
    (scripts / "install.ps1").write_bytes(codecs.BOM_UTF8 + b"exit 0\n")
    await apps(guest).install("godot-engine")
    assert guest.ran == [codecs.BOM_UTF8 + b"exit 0\n"]


async def test_a_script_that_cannot_be_uploaded_is_an_error(scripts, guest):
    async def upload(path, data, options):
        raise OSError("disk full")

    guest.upload = upload
    with pytest.raises(OSError, match="disk full"):
        await apps(guest).install("godot-engine")
    with pytest.raises(RuntimeError, match="disk full"):
        await LayerExecutor(guest, os_type="windows").execute_layers([LAYER])
    assert guest.ran == []


async def test_a_guest_without_a_temporary_folder_is_an_error(scripts, guest):
    async def sh(line, timeout_ms):
        end = SimpleNamespace(code=1, signal=None, timed_out=False, error=None, success=False)
        return SimpleNamespace(exit=end, stdout=b"", stderr=b"access denied", pty=b"")

    guest.sh = sh
    for call in (apps(guest).install, apps(guest).launch):
        with pytest.raises(RuntimeError, match="access denied"):
            await call("godot-engine")
    with pytest.raises(RuntimeError, match="access denied"):
        await LayerExecutor(guest, os_type="windows").execute_layers([LAYER])
    assert guest.files == {} and guest.processes == []
