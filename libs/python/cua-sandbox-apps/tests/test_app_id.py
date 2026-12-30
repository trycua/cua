"""App IDs can come from scraped pages; they must never lead outside the apps directory."""

from __future__ import annotations

import asyncio
import json
import logging
from pathlib import Path

import pytest
from cua_sandbox_apps import schema
from cua_sandbox_apps.schema import AppEntry, app_id_of, validate_app_id
from pydantic import ValidationError

APPS = Path(schema.__file__).parent / "apps"

BAD_IDS = [
    "../evil",
    "/etc/passwd",
    "..",
    ".",
    "",
    "a/b",
    "a\\b",
    "C:evil",
    "-dash",
    "Upper",
    "under_score",
    "dot.ted",
    "new\n",
    "nul\0",
    "caf\u00e9",
    "a" * 65,
    None,
    7,
]


@pytest.mark.parametrize("app_id", ["blender", "3d-slicer", "a", "7", "a" * 64])
def test_valid_ids(app_id):
    assert AppEntry(id=app_id, name="x").id == app_id
    assert app_id_of({"id": app_id}) == app_id


@pytest.mark.parametrize("app_id", BAD_IDS)
def test_invalid_ids(app_id):
    with pytest.raises(ValidationError):
        AppEntry(id=app_id, name="x")
    with pytest.raises(ValueError):
        app_id_of({"id": app_id, "name": "fine"})


def test_every_id_in_the_catalog_is_valid():
    directories = [path for path in APPS.iterdir() if path.is_dir()]
    assert directories
    for directory in directories:
        validate_app_id(directory.name)
        app_json = directory / "app.json"
        if app_json.exists():
            validate_app_id(json.loads(app_json.read_text(encoding="utf-8"))["id"])


@pytest.mark.parametrize(
    "name, app_id",
    [
        ("Visual Studio Code", "visual-studio-code"),
        ("draw.io", "draw-io"),
        ("Notepad++", "notepad-plus-plus"),
        ("../../evil", "evil"),
    ],
)
def test_id_from_name(name, app_id):
    assert app_id_of({"name": name}) == app_id


def test_no_id_and_no_usable_name():
    with pytest.raises(ValueError):
        app_id_of({"name": "../.."})


@pytest.fixture
def creator(monkeypatch):
    """The creator with an agent that submits a result without a model or a sandbox."""
    pytest.importorskip("claude_agent_sdk")
    from cua_sandbox_apps.pipeline import creator_agent

    def submit_tool(result_holder, *args, **kwargs):
        result_holder.append(
            {
                "install_script": "install",
                "launch_script": "launch",
                "extract_metadata_script": "extract",
                "metadata": {"binary_path": "/bin/x"},
            }
        )

    async def query(**kwargs):
        for message in ():
            yield message

    monkeypatch.setattr(creator_agent, "_make_submit_tool", submit_tool)
    monkeypatch.setattr(creator_agent, "make_sandbox_tools", lambda **kwargs: [])
    monkeypatch.setattr(creator_agent, "create_sdk_mcp_server", lambda **kwargs: {})
    monkeypatch.setattr(creator_agent, "query", query)
    return creator_agent


def _files(root: Path) -> set[str]:
    return {str(path.relative_to(root)) for path in root.rglob("*") if path.is_file()}


def _create(creator, app_id, apps_dir, target_os="linux"):
    entry = {"id": app_id, "name": "App"}
    return asyncio.run(creator.create_app_installer(entry, target_os, apps_dir))


def test_creator_writes_inside_the_apps_dir(creator, tmp_path):
    assert _create(creator, "blender", tmp_path / "apps")
    assert _files(tmp_path) == {
        "apps/blender/app.json",
        "apps/blender/linux/install.sh",
        "apps/blender/linux/launch.sh",
        "apps/blender/linux/extract_metadata.sh",
        "apps/blender/linux/metadata.json",
        "apps/blender/linux/logs/install-agent.log",
        "apps/blender/linux/logs/install-result.json",
    }


def test_creator_works_when_the_apps_dir_is_a_symlink(creator, tmp_path):
    (tmp_path / "real").mkdir()
    (tmp_path / "apps").symlink_to(tmp_path / "real")
    assert _create(creator, "blender", tmp_path / "apps")
    assert (tmp_path / "real/blender/linux/install.sh").exists()


@pytest.mark.parametrize("app_id", ["../evil", "/etc/passwd", "..", ""])
def test_creator_rejects_a_bad_id_before_writing(creator, tmp_path, app_id):
    (tmp_path / "apps").mkdir()
    with pytest.raises(ValueError, match="invalid app id"):
        _create(creator, app_id, tmp_path / "apps")
    assert [path.name for path in tmp_path.rglob("*")] == ["apps"]


@pytest.mark.parametrize("link", ["blender", "blender/linux", "blender/linux/logs"])
def test_creator_rejects_a_directory_symlink_that_escapes(creator, tmp_path, link):
    outside = tmp_path / "outside"
    outside.mkdir()
    path = tmp_path / "apps" / link
    path.parent.mkdir(parents=True)
    path.symlink_to(outside)
    with pytest.raises(ValueError, match="is outside"):
        _create(creator, "blender", tmp_path / "apps")
    assert not list(outside.iterdir())


@pytest.mark.parametrize(
    "link", ["app.json", "linux/install.sh", "linux/metadata.json", "linux/logs/install-agent.log"]
)
def test_creator_rejects_a_file_symlink_that_escapes(creator, tmp_path, link):
    path = tmp_path / "apps" / "blender" / link
    path.parent.mkdir(parents=True)
    path.symlink_to(tmp_path / "outside")
    with pytest.raises(ValueError, match="is outside"):
        _create(creator, "blender", tmp_path / "apps")
    assert not (tmp_path / "outside").exists()


def test_creator_rejects_an_os_that_escapes(creator, tmp_path):
    with pytest.raises(ValueError, match="is outside"):
        _create(creator, "blender", tmp_path / "apps", target_os="../../evil")
    assert not list(tmp_path.iterdir())


def test_orchestrator_skips_bad_ids_and_runs_the_rest(creator, monkeypatch, tmp_path):
    from cua_sandbox_apps.pipeline import orchestrator

    catalog = tmp_path / "catalog.jsonl"
    entries = [
        {"id": app_id, "name": "App", "os_support": ["linux"]} for app_id in ("../evil", "blender")
    ]
    catalog.write_text("\n".join(map(json.dumps, entries)), encoding="utf-8")
    created = []

    async def create(entry, *args, **kwargs):
        created.append(entry["id"])
        return {}

    monkeypatch.setattr(creator, "create_installer_from_entry", create)
    asyncio.run(orchestrator.run_orchestrator(catalog, tmp_path / "apps", os_filter=["linux"]))
    assert created == ["blender"]


def test_orchestrator_deletes_the_sandboxes_that_are_left(creator, monkeypatch, tmp_path):
    from cua_sandbox_apps.pipeline import orchestrator, sandbox_tools

    class Sandbox:
        deleted = False

        async def destroy(self):
            self.deleted = True

    left = Sandbox()

    async def create(*args, **kwargs):
        sandbox_tools._all_sandboxes["left"] = left
        return {}

    monkeypatch.setattr(sandbox_tools, "_all_sandboxes", {})
    monkeypatch.setattr(creator, "create_installer_from_entry", create)
    catalog = tmp_path / "catalog.jsonl"
    catalog.write_text('{"id": "app", "name": "App", "os_support": ["linux"]}', encoding="utf-8")
    asyncio.run(orchestrator.run_orchestrator(catalog, tmp_path / "apps", os_filter=["linux"]))
    assert left.deleted


def test_an_entry_without_an_os_does_not_stop_the_others(creator, monkeypatch, tmp_path):
    from cua_sandbox_apps.pipeline import orchestrator

    created = []

    async def create(entry, *args, **kwargs):
        created.append(entry["id"])
        return {}

    monkeypatch.setattr(creator, "create_installer_from_entry", create)
    catalog = tmp_path / "catalog.jsonl"
    entries = [
        {"id": "a", "name": "A", "os_support": None},
        {"id": "b", "name": "B", "os_support": ["linux"]},
    ]
    catalog.write_text("\n".join(json.dumps(e) for e in entries), encoding="utf-8")
    asyncio.run(orchestrator.run_orchestrator(catalog, tmp_path / "apps", os_filter=["linux"]))
    assert created == ["b"]


def _orchestrate(creator, monkeypatch, tmp_path, entries, create):
    from cua_sandbox_apps.pipeline import orchestrator

    monkeypatch.setattr(creator, "create_installer_from_entry", create)
    catalog = tmp_path / "catalog.jsonl"
    catalog.write_text("\n".join(json.dumps(e) for e in entries), encoding="utf-8")
    asyncio.run(orchestrator.run_orchestrator(catalog, tmp_path / "apps", os_filter=["linux"]))


def test_no_installer_is_made_for_software_that_was_not_found(creator, monkeypatch, tmp_path):
    created = []

    async def create(entry, *args, **kwargs):
        created.append(entry["id"])
        return {}

    entries = [
        {"id": "ghost", "name": "Ghost", "os_support": ["linux"], "hallucinated": True},
        {"id": "real", "name": "Real", "os_support": ["linux"], "hallucinated": False},
    ]
    _orchestrate(creator, monkeypatch, tmp_path, entries, create)
    assert created == ["real"]


def test_the_orchestrator_counts_what_was_created(creator, monkeypatch, tmp_path, caplog):
    async def create(entry, *args, **kwargs):
        if entry["id"] == "raises":
            raise RuntimeError("boom")
        return {
            "good": {"verification_passed": True},
            "gave-up": {"verification_passed": False},
            "unfinished": None,
        }[entry["id"]]

    entries = [
        {"id": app_id, "name": app_id, "os_support": ["linux"]}
        for app_id in ("good", "gave-up", "unfinished", "raises")
    ]
    caplog.set_level(logging.INFO)
    _orchestrate(creator, monkeypatch, tmp_path, entries, create)
    assert "1 success, 3 failed out of 4" in caplog.text


def test_a_cancelled_creator_closes_its_log(creator, tmp_path, monkeypatch):
    async def query(**kwargs):
        raise asyncio.CancelledError
        yield

    monkeypatch.setattr(creator, "query", query)
    with pytest.raises(asyncio.CancelledError):
        _create(creator, "cancelled-app", tmp_path / "apps")
    assert logging.getLogger("creator.cancelled-app.linux").handlers == []
