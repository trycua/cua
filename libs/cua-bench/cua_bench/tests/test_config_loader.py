"""Project config discovery: ``.cua/config.yaml`` (or agents.yaml) in the
task's directory or an ancestor below ``$HOME``. ``~/.cua`` is the cua CLI's
state directory and is never read as a project config. Temp HOME only."""

from __future__ import annotations

from pathlib import Path

import pytest
from cua_bench.config import ConfigLoader


@pytest.fixture
def home(tmp_path, monkeypatch) -> Path:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("USERPROFILE", raising=False)
    return home


def _write(path: Path, text: str = "defaults:\n  max_steps: 7\n") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    return path


def test_cua_cli_state_dir_in_home_is_not_a_project_config(home):
    # What the cua CLI keeps in ~/.cua, and even a config.yaml there.
    (home / ".cua" / "sandboxes").mkdir(parents=True)
    _write(home / ".cua" / "config.yaml")
    task = home / "work" / "tasks" / "first-task"
    task.mkdir(parents=True)
    loader = ConfigLoader(task)
    assert loader.find_config_dir() is None
    assert loader.load_config() is None
    assert loader.get_effective_config({}) == {}


def test_nearest_project_config_below_home_is_found(home):
    project = home / "work" / "bench"
    _write(project / ".cua" / "config.yaml")
    task = project / "tasks" / "first-task"
    task.mkdir(parents=True)
    loader = ConfigLoader(task)
    assert loader.find_config_dir() == (project / ".cua").resolve()
    assert loader.load_config().defaults.max_steps == 7


def test_agents_yaml_alone_marks_a_project(home):
    project = home / "work" / "bench"
    _write(project / ".cua" / "agents.yaml", "agents: []\n")
    assert ConfigLoader(project).find_config_dir() == (project / ".cua").resolve()


def test_a_bare_cua_dir_is_skipped_for_a_real_one_above(home):
    project = home / "work"
    _write(project / ".cua" / "config.yaml")
    (project / "nested" / ".cua").mkdir(parents=True)  # no config files
    loader = ConfigLoader(project / "nested")
    assert loader.find_config_dir() == (project / ".cua").resolve()


def test_search_outside_home_walks_to_the_root(home, tmp_path):
    outside = tmp_path / "elsewhere"
    _write(outside / ".cua" / "config.yaml")
    task = outside / "a" / "b"
    task.mkdir(parents=True)
    assert ConfigLoader(task).find_config_dir() == (outside / ".cua").resolve()


def test_nothing_above_home_is_read(tmp_path, monkeypatch):
    parent = tmp_path / "users"
    _write(parent / ".cua" / "config.yaml")
    home = parent / "me"
    (home / "work").mkdir(parents=True)
    monkeypatch.setenv("HOME", str(home))
    assert ConfigLoader(home / "work").find_config_dir() is None


@pytest.fixture
def agent_project(home):
    project = home / "work" / "bench"
    _write(
        project / ".cua" / "config.yaml",
        """defaults:
  model: project-model
  max_steps: 7
agent:
  name: first
  import_path: project.first:Agent
  model: config-model
  max_steps: 12
  environments:
    webtop:
      model: environment-model
      max_steps: 25
""",
    )
    _write(
        project / ".cua" / "agents.yaml",
        """agents:
  - name: first
    import_path: agents.first:Agent
    defaults:
      model: first-model
      max_steps: 15
  - name: second
    import_path: agents.second:Agent
    defaults:
      model: second-model
      max_steps: 20
  - name: docker-only
    image: example/agent:latest
""",
    )
    return project


def test_cli_agent_uses_its_own_import_and_defaults(agent_project):
    effective = ConfigLoader(agent_project).get_effective_config({"agent": "second"})
    assert effective["agent"] == "second"
    assert effective["agent_import_path"] == "agents.second:Agent"
    assert effective["model"] == "second-model"
    assert effective["max_steps"] == 20


def test_configuration_layers_follow_documented_priority(agent_project):
    loader = ConfigLoader(agent_project)
    assert loader.get_effective_config({})["model"] == "first-model"
    effective = loader.get_effective_config({"agent": "second"}, "webtop")
    assert effective["model"] == "environment-model"
    assert effective["max_steps"] == 25
    effective = loader.get_effective_config(
        {"agent": "second", "model": "cli-model", "max_steps": 30}, "webtop"
    )
    assert effective["model"] == "cli-model"
    assert effective["max_steps"] == 30


@pytest.mark.parametrize("agent", ["cua-agent", "docker-only"])
def test_switching_agent_does_not_inherit_another_import(agent_project, agent):
    effective = ConfigLoader(agent_project).get_effective_config({"agent": agent})
    assert effective["agent"] == agent
    assert effective.get("agent_import_path") is None


def test_explicit_cli_import_still_wins(agent_project):
    effective = ConfigLoader(agent_project).get_effective_config(
        {"agent": "second", "agent_import_path": "cli.custom:Agent"}
    )
    assert effective["agent_import_path"] == "cli.custom:Agent"


def test_registered_agent_without_import_preserves_configured_import(agent_project):
    _write(agent_project / ".cua" / "agents.yaml", "agents:\n  - name: first\n    builtin: true\n")
    effective = ConfigLoader(agent_project).get_effective_config({})
    assert effective["agent_import_path"] == "project.first:Agent"


def test_cli_applies_the_selected_custom_agent(agent_project):
    from argparse import Namespace

    from cua_bench.cli.commands.run import _apply_config_defaults_for_task

    args = _apply_config_defaults_for_task(Namespace(task_path=str(agent_project), agent="second"))
    assert args.agent == "second"
    assert args.agent_import_path == "agents.second:Agent"
    assert args.model == "environment-model"


def _agent_options(project, *flags):
    """What ``cb run <project> <flags>`` runs, from the command line to AgentOptions."""
    from cua_bench.cli.commands.run import _apply_config_defaults_for_task, agent_options
    from cua_bench.cli.main import build_parser

    args = build_parser().parse_args(["run", "task", str(project), *flags])
    return agent_options(_apply_config_defaults_for_task(args))


def test_import_path_flag_runs_that_agent_and_not_the_projects(agent_project):
    opts = _agent_options(agent_project, "--agent-import-path", "mine.agent:Agent")
    assert opts.agent_import_path == "mine.agent:Agent"
    # Results are filed under the label: not the name of an agent that did not run.
    assert opts.agent is None
    assert opts.label == "mine.agent:Agent"


@pytest.mark.parametrize("name", ["first", "second", "docker-only"])
def test_import_path_flag_wins_over_the_named_agents_entry(agent_project, name):
    opts = _agent_options(agent_project, "--agent", name, "--agent-import-path", "mine.agent:Agent")
    assert (opts.agent, opts.agent_import_path) == (name, "mine.agent:Agent")


def test_import_path_flag_does_not_take_another_agents_defaults(agent_project):
    flags = {"agent_import_path": "mine.agent:Agent"}
    effective = ConfigLoader(agent_project).get_effective_config(flags)
    # config.yaml's settings are the project's; agents.yaml's are the agent's own.
    assert (effective["model"], effective["max_steps"]) == ("config-model", 12)


def test_import_path_flag_wins_over_an_environments_agent(agent_project):
    _write(
        agent_project / ".cua" / "config.yaml",
        "agent:\n  name: first\n  environments:\n    webtop:\n      agent: second\n"
        "      max_steps: 25\n",
    )
    opts = _agent_options(agent_project, "--agent-import-path", "mine.agent:Agent")
    assert (opts.agent, opts.agent_import_path) == (None, "mine.agent:Agent")
    assert opts.max_steps == 25


@pytest.mark.parametrize(
    ("flags", "agent", "import_path"),
    [
        ((), "first", "agents.first:Agent"),
        (("--agent", "second"), "second", "agents.second:Agent"),
        (("--agent", "cua-agent"), "cua-agent", None),
    ],
)
def test_without_the_flag_the_entrys_import_path_is_used(agent_project, flags, agent, import_path):
    opts = _agent_options(agent_project, *flags)
    assert (opts.agent, opts.agent_import_path) == (agent, import_path)


def test_a_docker_agent_without_an_import_path_is_refused(agent_project):
    with pytest.raises(ValueError, match="Docker image agent"):
        _agent_options(agent_project, "--agent", "docker-only")
