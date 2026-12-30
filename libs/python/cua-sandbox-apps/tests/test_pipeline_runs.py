"""Which agents a pipeline run starts, and what it leaves behind."""

from __future__ import annotations

import asyncio
import json
import shlex
import subprocess
from pathlib import Path
from types import SimpleNamespace

import cua_sandbox_apps
import pytest

pytest.importorskip("claude_agent_sdk")

import claude_agent_sdk  # noqa: E402
from cua_sandbox_apps.discovery import (  # noqa: E402
    batch_enrich,
    discover,
    enrich,
    onet,
)
from cua_sandbox_apps.pipeline import creator_agent, orchestrator  # noqa: E402

APPS = Path(cua_sandbox_apps.__file__).parent / "apps"


# -- the installer queue -------------------------------------------------------


def test_catalog_entries_of_one_app_start_one_agent(monkeypatch, tmp_path):
    """Two agents of one app would write the same files at the same time."""
    started = []

    async def create(entry, os_type, apps_dir, **kwargs):
        started.append((entry["name"], os_type))
        return {"verification_passed": True}

    monkeypatch.setattr(creator_agent, "create_installer_from_entry", create)
    catalog = tmp_path / "catalog.jsonl"
    entries = [
        {"id": "gimp", "name": "GIMP", "os_support": ["linux", "macos"]},
        {"id": "gimp", "name": "GNU Image Manipulation Program", "os_support": ["linux"]},
        {"id": "vim", "name": "Vim", "os_support": ["linux"]},
    ]
    catalog.write_text("".join(json.dumps(e) + "\n" for e in entries), encoding="utf-8")
    asyncio.run(
        orchestrator.run_orchestrator(
            catalog, tmp_path / "out" / "apps", os_filter=["linux", "macos"], limit=3
        )
    )
    assert sorted(started) == [("GIMP", "linux"), ("GIMP", "macos"), ("Vim", "linux")]


# -- the sandbox of the install check ------------------------------------------


class _Sandbox:
    def __init__(self, on_run):
        self.on_run = on_run
        self.destroyed = 0
        self.files = SimpleNamespace(write_text=self._nothing)
        self.shell = SimpleNamespace(run=self._run)

    async def _nothing(self, *args):
        pass

    async def _run(self, command, **kwargs):
        return await self.on_run(command)

    async def destroy(self):
        self.destroyed += 1
        # A cancelled task group cancels every later wait of the task as well.
        if self.destroyed == 1:
            raise asyncio.CancelledError


def test_a_cancelled_install_check_leaves_its_sandbox_to_the_cleanup(monkeypatch, tmp_path):
    import cua_sandbox

    async def passed(*args, **kwargs):
        return True, "PASS"

    async def cancelled(command):
        raise asyncio.CancelledError

    async def syntax_ok(command):
        return SimpleNamespace(returncode=0, stdout="", stderr="")

    verify = _Sandbox(cancelled)

    async def create(*args, **kwargs):
        return verify

    monkeypatch.setattr(creator_agent, "_verify_screenshot", passed)
    monkeypatch.setattr(cua_sandbox, "Sandbox", SimpleNamespace(create=create))
    monkeypatch.setattr(cua_sandbox, "Image", SimpleNamespace(linux=dict, macos=dict, android=dict))
    (tmp_path / "sb.jpg").write_bytes(b"jpg")
    registry = {"sb": _Sandbox(syntax_ok)}
    tool = creator_agent._make_submit_tool([], tmp_path, "App", sandbox_registry=registry)
    result = {
        "sandbox_name": "sb",
        "install_script": "#!/bin/bash\nset -euo pipefail\necho install\n",
        "launch_script": "echo launch",
        "metadata": {"binary_path": "/bin/app", "display_name": "App"},
    }
    with pytest.raises(asyncio.CancelledError):
        asyncio.run(tool.handler({"result": result}))
    # What create_app_installer deletes when the agent has ended
    assert verify in registry.values()


# -- discovery -----------------------------------------------------------------


@pytest.fixture
def agents(monkeypatch):
    """Runs ``session(submit)`` in place of each discovery agent."""
    tools = []
    monkeypatch.setattr(
        claude_agent_sdk, "create_sdk_mcp_server", lambda **kwargs: kwargs["tools"][0]
    )
    monkeypatch.setattr(
        discover, "web_agent_options", lambda **kwargs: SimpleNamespace(submit=kwargs["server"])
    )

    def use(session):
        async def query(*, prompt, options):
            tools.append(options.submit)
            await session(options.submit.handler)
            return
            yield

        monkeypatch.setattr(claude_agent_sdk, "query", query)

    use.sessions = tools
    return use


def _apps(*names):
    return {"apps": [{"name": name, "website": "", "category": ""} for name in names]}


def test_an_agent_is_credited_only_with_its_own_apps(agents, tmp_path):
    catalog = tmp_path / "raw.jsonl"

    async def session(submit):
        onet.write_jsonl([{"name": f"other {len(agents.sessions)}"}], catalog)  # another agent
        await submit(_apps(f"mine {len(agents.sessions)}"))

    agents(session)
    added = asyncio.run(
        discover.discover_software_for_group("15-0000", "IT", catalog, min_new_entries=3)
    )
    assert added == 3
    assert len(agents.sessions) == 3


def test_a_group_whose_every_session_failed_has_failed(agents, tmp_path):
    async def session(submit):
        raise RuntimeError("rate limited")

    agents(session)
    with pytest.raises(RuntimeError, match="rate limited"):
        asyncio.run(discover.discover_software_for_group("15-0000", "IT", tmp_path / "raw.jsonl"))


def test_a_session_that_fails_after_it_found_apps_still_counts(agents, tmp_path):
    async def session(submit):
        await submit(_apps(f"app {len(agents.sessions)}"))
        raise RuntimeError("rate limited")

    agents(session)
    run = discover.discover_software_for_group("15-0000", "IT", tmp_path / "raw.jsonl")
    assert asyncio.run(run) == 3


# -- enrichment ----------------------------------------------------------------


def test_an_app_the_agent_renamed_is_not_enriched_again(monkeypatch, tmp_path):
    asked = []

    async def query(*, prompt, options):
        asked.append(prompt.splitlines()[0])
        await options.submit.handler({"entry": {"name": "Visual Studio Code"}})
        return
        yield

    monkeypatch.setattr(claude_agent_sdk, "query", query)
    monkeypatch.setattr(
        claude_agent_sdk, "create_sdk_mcp_server", lambda **kwargs: kwargs["tools"][0]
    )
    monkeypatch.setattr(
        enrich, "web_agent_options", lambda **kwargs: SimpleNamespace(submit=kwargs["server"])
    )
    raw, enriched = tmp_path / "raw.jsonl", tmp_path / "enriched.jsonl"
    onet.write_jsonl([{"name": "VS Code"}], raw)
    for _ in range(2):
        asyncio.run(enrich.run_enrichment(raw, enriched))
    assert len(asked) == 1
    assert [entry["name"] for entry in onet.read_jsonl(enriched)] == ["Visual Studio Code"]


def test_an_app_a_batch_renamed_is_not_submitted_again(tmp_path):
    entry = {"name": "VS Code", "website": "https://code.visualstudio.com"}
    record = batch_enrich._make_batch_record(entry, "model")
    # Bedrock returns each record's input next to its output.
    answer = {"content": [{"type": "text", "text": '{"name": "Visual Studio Code"}'}]}
    parsed = batch_enrich._parse_batch_line(json.dumps({**record, "modelOutput": answer}))
    assert parsed["name"] == "Visual Studio Code"
    enriched = tmp_path / "enriched.jsonl"
    onet.write_jsonl([parsed], enriched)
    assert "vs code" in batch_enrich._already_enriched(enriched)


# -- the bundled scripts -------------------------------------------------------


def _run_script(tmp_path, app, name, stubs, paths=None):
    """Runs a script as ``Apps.install`` and ``Apps.launch`` do, with fake tools on PATH."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    log = 'printf "%s\\n" "${0##*/} $*" >>"$LOG"\n'
    for tool, body in stubs.items():
        path = bin_dir / tool
        path.write_text(f"#!/bin/bash\n{log}{body}\n", encoding="utf-8")
        path.chmod(0o755)
    script = (APPS / app / "linux" / name).read_text(encoding="utf-8")
    for path, instead in (paths or {}).items():
        script = script.replace(path, instead)
    env = {"PATH": f"{bin_dir}:/usr/bin:/bin", "LOG": str(tmp_path / "log"), "HOME": str(tmp_path)}
    res = subprocess.run(
        ["bash", "-c", script], env=env, capture_output=True, text=True, timeout=30, cwd=tmp_path
    )
    log_file = tmp_path / "log"
    return res, log_file.read_text(encoding="utf-8") if log_file.exists() else ""


def _until_logged(text):
    """A ``sleep`` that ends once the program started in the background has run."""
    return f'for _ in {{1..100}}; do ! grep -q {shlex.quote(text)} "$LOG" || exit 0; /bin/sleep 0.1; done'


def test_emacs_is_launched(tmp_path):
    stubs = {"emacs": "", "import": "", "sleep": _until_logged("emacs ")}
    res, log = _run_script(tmp_path, "emacs", "launch.sh", stubs)
    assert res.returncode == 0, res.stderr
    assert "emacs " in log


def test_the_ansible_terminal_runs_ansible(tmp_path):
    # The terminal runs what follows -x.
    terminal = 'while [ "$1" != -x ]; do shift; done; shift; exec "$@" </dev/null'
    stubs = {"xfce4-terminal": terminal, "ansible": "", "sleep": _until_logged("--version")}
    res, log = _run_script(tmp_path, "ansible", "launch.sh", stubs)
    assert res.returncode == 0, res.stderr
    assert "ansible --version" in log


@pytest.mark.parametrize("status", [0, 8])
def test_a_failed_jenkins_download_fails_the_install(tmp_path, status):
    war = tmp_path / "jenkins.war"
    # Everything the script changes goes through sudo, which runs nothing here.
    # wget creates the file before it knows whether the download works.
    sudo = f"""case "$*" in
*wget*) : >{shlex.quote(str(war))}; exit {status} ;;
"tee "*) cat >/dev/null ;;
*systemctl*) exit 1 ;;
esac"""
    paths = {"/opt/jenkins/jenkins.war": str(war), "/run/systemd/system": str(tmp_path / "none")}
    res, log = _run_script(tmp_path, "jenkins", "install.sh", {"sudo": sudo}, paths)
    assert "wget" in log
    assert (res.returncode == 0) == (status == 0), res.stderr
    assert ("Installation Complete" in res.stdout) == (status == 0)
