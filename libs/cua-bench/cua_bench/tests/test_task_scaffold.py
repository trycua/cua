"""`cb task create` and `cb task generate` write valid TOML whatever is typed."""

import tomllib
from types import SimpleNamespace

from cua_bench.cli.commands import task

HOSTILE = 'a "2048" game \\ caf\u00e9 \U0001f600"\ndependencies = ["evil"]\n#'


def test_generate_quotes_the_prompt(tmp_path):
    env = tmp_path / "game_env"
    task._scaffold_starter(HOSTILE, env, {"name": 'Ann "A" O\'Neil', "email": "a@b.c"})
    config = tomllib.loads((env / "pyproject.toml").read_text(encoding="utf-8"))
    assert config["tool"]["cua-bench"]["description"] == HOSTILE
    assert config["tool"]["cua-bench"]["tags"] == []
    assert config["project"]["authors"] == [{"name": 'Ann "A" O\'Neil', "email": "a@b.c"}]
    assert "evil" not in config["project"]["dependencies"]


def test_create_quotes_every_answer(tmp_path, monkeypatch):
    answers = {"Task description": HOSTILE, "Tags (comma-separated)": 'one, "two"'}
    monkeypatch.setattr(task, "_prompt_input", lambda text, default=None: answers.get(text, "x"))
    assert task.cmd_create(SimpleNamespace(path=str(tmp_path / "my_task"))) == 0
    text = (tmp_path / "my_task" / "pyproject.toml").read_text(encoding="utf-8")
    config = tomllib.loads(text)["tool"]["cua-bench"]
    assert config["description"] == HOSTILE
    assert config["tags"] == ["one", '"two"']
