"""What the creator accepts from an agent that has read untrusted web pages."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import pytest

pytest.importorskip("claude_agent_sdk")

from cua_sandbox_apps.pipeline import creator_agent  # noqa: E402

RESULT = {
    "app_id": "app",
    "os": "linux",
    "sandbox_name": "sb",
    "install_exit_code": 0,
    "install_script": "#!/bin/bash\nset -euo pipefail\necho install\n",
    "launch_script": "#!/bin/bash\necho launch\n",
    "extract_metadata_script": "which app",
    "metadata": {"binary_path": "/bin/app", "display_name": "App"},
}


@pytest.fixture
def submit(monkeypatch, tmp_path):
    """Submits a result for sandbox ``sb``; the vision and script reviews always pass."""
    seen = []

    async def verify_screenshot(path, *args, **kwargs):
        seen.append(path)
        return True, "PASS"

    async def verify_script(*args):
        return True, "PASS"

    monkeypatch.setattr(creator_agent, "_verify_screenshot", verify_screenshot)
    monkeypatch.setattr(creator_agent, "_verify_metadata_script", verify_script)
    logs = tmp_path / "logs"
    logs.mkdir()
    (logs / "sb.jpg").write_bytes(b"jpg")
    accepted: list = []

    def run(strict=False, **changes):
        tool = creator_agent._make_submit_tool(
            accepted,
            logs,
            "App",
            sandbox_registry={"sb": SimpleNamespace()},
            strict_install_verify=strict,
        )
        result = asyncio.run(tool.handler({"result": {**RESULT, **changes}}))
        return result["content"][0]["text"]

    return SimpleNamespace(run=run, accepted=accepted, seen=seen, logs=logs)


def test_a_complete_result_is_accepted(submit):
    assert submit.run().startswith("OK")
    assert submit.accepted[0]["verification_passed"] is True


def test_a_screenshot_outside_the_logs_is_not_read(submit, tmp_path):
    (tmp_path / "private.png").write_bytes(b"png")
    for name in ("../private", str(tmp_path / "private")):
        assert submit.run(sandbox_name=name).startswith("ERROR")
    assert submit.seen == []
    assert submit.accepted == []


def test_a_deleted_sandbox_does_not_skip_the_install_check(submit):
    (submit.logs / "gone.jpg").write_bytes(b"jpg")
    assert submit.run(strict=True, sandbox_name="gone").startswith("ERROR")
    assert submit.accepted == []


@pytest.mark.parametrize("field", ["install_script", "launch_script"])
@pytest.mark.parametrize("value", ["", "  \n", None])
def test_a_result_without_a_script_is_refused(submit, field, value):
    text = submit.run(**{field: value})
    assert text.startswith("CRITERIA NOT MET")
    assert f"{field} is missing" in text
    assert submit.accepted == []


def _create_with(monkeypatch, apps_dir, results):
    """Creates app ``app`` with an agent that submitted ``results``."""

    async def query(**kwargs):
        for message in ():
            yield message

    monkeypatch.setattr(
        creator_agent, "_make_submit_tool", lambda holder, *a, **k: holder.extend(results)
    )
    monkeypatch.setattr(creator_agent, "make_sandbox_tools", lambda **kwargs: [])
    monkeypatch.setattr(creator_agent, "create_sdk_mcp_server", lambda **kwargs: {})
    monkeypatch.setattr(creator_agent, "query", query)
    entry = {"id": "app", "name": "App"}
    return asyncio.run(creator_agent.create_app_installer(entry, "linux", apps_dir))


def test_the_last_verified_result_is_the_one_saved(submit, monkeypatch, tmp_path):
    submit.run(install_exit_code=-1)  # it gives up, tries again, and improves the script
    submit.run()
    better = RESULT["install_script"] + "echo better\n"
    submit.run(install_script=better)
    submit.run(install_exit_code=-1)
    result = _create_with(monkeypatch, tmp_path / "apps", submit.accepted)
    assert result["verification_passed"] is True
    script = tmp_path / "apps/app/linux/install.sh"
    assert script.read_text(encoding="utf-8") == better


@pytest.mark.parametrize("kind", ["library", "webapp", ""])
def test_the_scripts_of_an_early_exit_are_not_saved(submit, monkeypatch, tmp_path, kind):
    submit.run(install_exit_code=-1, app_type_detected=kind)
    assert len(submit.accepted) == 1
    _create_with(monkeypatch, tmp_path / "apps", submit.accepted)
    assert sorted(path.name for path in (tmp_path / "apps/app/linux").iterdir()) == [
        "logs",
        "result.json",
    ]


def test_only_a_bounded_number_of_icons_is_copied(submit, monkeypatch):
    copied = []

    async def extract_icon(sb, path, *_):
        copied.append(path)

    monkeypatch.setattr(creator_agent, "_extract_icon", extract_icon)
    metadata = {**RESULT["metadata"], "icon_paths": [f"/{i}.png" for i in range(10_000)]}
    assert submit.run(metadata=metadata).startswith("OK")
    assert 0 < len(copied) <= 100


def test_the_transcript_is_converted_off_the_event_loop(tmp_path, monkeypatch):
    import threading

    async def query(**kwargs):
        return
        yield

    threads = []
    monkeypatch.setattr(creator_agent, "make_sandbox_tools", lambda **kwargs: [])
    monkeypatch.setattr(creator_agent, "create_sdk_mcp_server", lambda **kwargs: {})
    monkeypatch.setattr(creator_agent, "query", query)
    monkeypatch.setattr(
        creator_agent, "_save_transcript", lambda *args: threads.append(threading.get_ident())
    )
    entry = {"id": "app", "name": "App"}
    asyncio.run(creator_agent.create_app_installer(entry, "linux", tmp_path / "apps"))
    assert len(threads) == 1 and threads[0] != threading.get_ident()
