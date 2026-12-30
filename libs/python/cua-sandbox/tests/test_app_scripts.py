"""An app ID names a directory of the catalog, never a file outside it."""

from __future__ import annotations

import sys
from types import SimpleNamespace

import pytest
from cua_sandbox.builder import executor
from cua_sandbox.interfaces.apps import Apps


@pytest.fixture
def catalog(tmp_path, monkeypatch):
    package = tmp_path / "package"
    for directory in (package / "apps/godot-engine", tmp_path / "outside"):
        (directory / "linux").mkdir(parents=True)
        for kind in ("install", "launch"):
            (directory / f"linux/{kind}.sh").write_text(f"{kind} {directory.name}")
    module = SimpleNamespace(__file__=str(package / "__init__.py"))
    monkeypatch.setitem(sys.modules, "cua_sandbox_apps", module)
    return tmp_path


def test_the_scripts_of_an_app_are_found(catalog):
    assert executor._find_app_install_script("godot-engine", "linux") == "install godot-engine"
    assert executor._find_app_launch_script("godot-engine", "linux") == "launch godot-engine"
    assert executor._find_app_install_script("godot-engine", "windows") is None
    assert executor._find_app_install_script("missing", "linux") is None


@pytest.mark.parametrize("app_id", ["../../outside", "{root}/outside", "..", "", "A", "a\n"])
async def test_no_script_outside_the_catalog_is_run(catalog, app_id):
    app_id = app_id.replace("{root}", str(catalog))
    ran = []

    async def run(*args, **kwargs):
        ran.append((args, kwargs))
        return {"returncode": 0}

    apps = Apps(SimpleNamespace(send=run, pty_create=run), "linux")
    guest = executor.LayerExecutor(object())
    guest.run_command = run
    for call in (
        apps.install(app_id),
        apps.launch(app_id),
        guest.execute_layer({"type": "app_install", "app_id": app_id}),
    ):
        with pytest.raises(ValueError, match="Invalid app id"):
            await call
    assert ran == []
