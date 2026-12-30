"""A malformed ``.cua/`` config is one clear error, and an empty section is empty."""

import os
import subprocess
import sys
from types import SimpleNamespace

import pytest
from cua_bench.agents import get_agent
from cua_bench.cli.commands import run
from cua_bench.config import ConfigLoader


@pytest.fixture
def project(tmp_path, monkeypatch):
    """``project(**files)`` writes ``.cua/<name>.yaml`` files and returns the project."""
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    monkeypatch.chdir(tmp_path)

    def write(**files):
        config = tmp_path / ".cua"
        config.mkdir()
        for name, text in files.items():
            (config / f"{name}.yaml").write_bytes(
                text if isinstance(text, bytes) else text.encode("utf-8")
            )
        return tmp_path

    return write


@pytest.mark.parametrize(
    "files",
    [
        {"config": "agent:\n  name: a\n  environments:\n    webtop:\n"},
        {"config": "agent:\n  name: a\n", "agents": "agents:\n"},
        {"config": "agent:\n  name: a\n", "agents": "agents:\n  - name: a\n    defaults:\n"},
    ],
)
def test_section_left_empty_sets_nothing(project, files):
    effective = ConfigLoader(project(**files)).get_effective_config({}, "webtop")
    assert effective == {"agent": "a"}


@pytest.mark.parametrize(
    ("files", "message"),
    [
        ({"config": "defaults: [unclosed\n"}, "config.yaml"),
        ({"config": b"defaults:\n  model: \xff\xfe\n"}, "config.yaml"),
        ({"config": "- defaults\n"}, "config.yaml"),
        ({"config": "defaults: fast\n"}, "defaults"),
        ({"config": "agent: cua-agent\n"}, "agent"),
        ({"config": "agent:\n  environments: webtop\n"}, "environments"),
        ({"config": "agent:\n  environments:\n    webtop: fast\n"}, "webtop"),
        ({"config": "agent:\n  environments:\n    webtop:\n      max_steps: ten\n"}, "max_steps"),
        ({"config": "defaults:\n  max_steps: '50'\n"}, "max_steps"),
        ({"config": "agent:\n  max_steps: true\n"}, "max_steps"),
        ({"config": "agent:\n  name: a\n", "agents": "- name: a\n"}, "agents.yaml"),
        ({"config": "agent:\n  name: a\n", "agents": "agents:\n  name: a\n"}, "agents"),
        ({"config": "agent:\n  name: a\n", "agents": "agents:\n  - a\n"}, "agents"),
        ({"config": "agent:\n  name: a\n", "agents": "agents:\n  - import_path: m:A\n"}, "name"),
        (
            {
                "config": "agent:\n  name: a\n",
                "agents": "agents:\n  - name: a\n    defaults:\n      max_steps: many\n",
            },
            "max_steps",
        ),
    ],
)
def test_malformed_config_is_an_error_message_of_cb_run(project, capsys, files, message):
    path = project(**files)
    args = SimpleNamespace(task_path=str(path / "webtop-task"), run_command="task")
    assert run.execute(args) == 1
    out = capsys.readouterr().out
    error = next(line for line in out.splitlines() if "Error: " in line)
    assert ".yaml" in error
    assert message in error


def test_config_is_read_as_utf8_in_any_locale(project):
    path = project(config="defaults:\n  output_dir: résultats\n")
    code = (
        "import pathlib, sys; from cua_bench.config import ConfigLoader; "
        "config = ConfigLoader(pathlib.Path(sys.argv[1])).load_config(); "
        "print(ascii(config.defaults.output_dir))"
    )
    ascii_locale = {"LC_ALL": "C", "PYTHONUTF8": "0", "PYTHONCOERCECLOCALE": "0"}
    out = subprocess.run(
        [sys.executable, "-c", code, str(path)],
        env={**os.environ, **ascii_locale},
        capture_output=True,
        text=True,
    )
    assert out.returncode == 0, out.stderr
    assert out.stdout.strip() == ascii("résultats")


def test_builtin_agent_entry_uses_the_built_in_agent(project):
    path = project(agents="agents:\n  - name: gemini\n    builtin: true\n")
    assert get_agent("gemini", ConfigLoader(path)) is get_agent("gemini")
