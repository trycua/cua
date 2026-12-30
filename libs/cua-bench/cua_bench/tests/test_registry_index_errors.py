"""Registry failures: no credentials in what is printed or cached, no tracebacks."""

import json
import subprocess
from types import SimpleNamespace

import pytest
from cua_bench import registry
from cua_bench.cli.commands import registry as cli_registry
from cua_bench.registry import DatasetEntry, RegistryError

TOKEN = "s3cr3t-token"
COMMIT = "0123456789abcdef0123456789abcdef01234567"
GIT_URL = f"https://ci-user:{TOKEN}@git.test/org/repo.git?private_token={TOKEN}#{TOKEN}"


def _entry(**overrides) -> DatasetEntry:
    fields = {"git_url": GIT_URL, "git_commit_id": COMMIT, "path": "datasets/mini", **overrides}
    return DatasetEntry(name="mini", version="1.0", **fields)


def test_failed_git_command_does_not_show_the_credentials(tmp_path, monkeypatch):
    def run(cmd, **kwargs):
        failed = "fetch" in cmd or "remote" in cmd
        return SimpleNamespace(
            returncode=128 if failed else 0,
            stdout="",
            stderr=f"fatal: Authentication failed for '{GIT_URL}'",
        )

    monkeypatch.setattr(registry.subprocess, "run", run)
    with pytest.raises(RegistryError, match="Authentication failed") as caught:
        registry.materialize(_entry(), root=tmp_path)
    assert TOKEN not in str(caught.value)
    assert "git.test/org/repo.git" in str(caught.value)


@pytest.fixture
def private_upstream(tmp_path, monkeypatch):
    """A repo that git reaches through a URL with credentials; returns its commit."""
    repo = tmp_path / "upstream"
    task = repo / "datasets" / "mini" / "task"
    task.mkdir(parents=True)
    (task / "main.py").write_text("")
    config = tmp_path / "gitconfig"
    config.write_text(
        f'[user]\n\tname = t\n\temail = t@t\n[url "{repo.as_uri()}"]\n\tinsteadOf = "{GIT_URL}"\n'
    )
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", str(config))
    monkeypatch.setattr(registry, "GIT_PROTOCOLS", "file")

    def git(*args) -> str:
        return subprocess.run(
            ["git", *args], cwd=repo, check=True, capture_output=True, text=True
        ).stdout.strip()

    git("init", "-q")
    git("config", "uploadpack.allowAnySHA1InWant", "true")
    git("add", "-A")
    git("commit", "-qm", "c")
    return git("rev-parse", "HEAD")


def test_cached_dataset_does_not_keep_the_credentials(tmp_path, private_upstream):
    cache = tmp_path / "cache"
    dataset = registry.materialize(_entry(git_commit_id=private_upstream), root=cache)
    assert (dataset / "task" / "main.py").is_file()
    leaked = [
        str(path.relative_to(cache))
        for path in cache.rglob("*")
        if path.is_file() and TOKEN.encode() in path.read_bytes()
    ]
    assert leaked == []
    # git writes the URL here with its query; the fixture's insteadOf hides that.
    assert list(cache.rglob("FETCH_HEAD")) == []


def test_dataset_missing_from_the_repo_does_not_show_the_credentials(tmp_path, private_upstream):
    entry = _entry(git_commit_id=private_upstream, path="datasets/other")
    with pytest.raises(RegistryError, match="is not in") as caught:
        registry.materialize(entry, root=tmp_path / "cache")
    assert TOKEN not in str(caught.value)


@pytest.mark.parametrize(
    "url", [f"ftp://ci-user:{TOKEN}@git.test/x", f"https://ci-user:{TOKEN} @git.test/x"]
)
def test_rejected_url_does_not_show_the_credentials(tmp_path, url):
    with pytest.raises(RegistryError, match="must be an https:// URL") as caught:
        registry.materialize(_entry(git_url=url), root=tmp_path)
    assert TOKEN not in str(caught.value)


def test_dataset_list_does_not_show_the_credentials(tmp_path):
    index = tmp_path / "registry.json"
    index.write_text(
        json.dumps(
            [{"name": "mini", "git_url": GIT_URL, "git_commit_id": COMMIT, "path": "datasets/mini"}]
        )
    )
    (row,) = registry.list_entries(str(index))
    assert TOKEN not in json.dumps(row)
    assert row["source"].startswith("https://git.test/org/repo.git")
    assert row["source"].endswith(":datasets/mini")


def test_unreadable_index_url_does_not_show_its_token(monkeypatch):
    class Opener:
        def open(self, url, timeout):
            raise OSError("connection refused")

    monkeypatch.setattr(registry.urllib.request, "build_opener", lambda *handlers: Opener())
    with pytest.raises(RegistryError, match="connection refused") as caught:
        registry.load_index(f"https://index.test/registry.json?token={TOKEN}")
    assert TOKEN not in str(caught.value)


def test_index_url_with_a_password_is_a_registry_error():
    # urllib has no userinfo support: it took the password for a port number.
    with pytest.raises(RegistryError) as caught:
        registry.load_index(f"https://ci-user:{TOKEN}@index.test/registry.json")
    assert TOKEN not in str(caught.value)


PINNED = {"git_url": "https://git.test/r.git", "git_commit_id": COMMIT, "path": "t"}


@pytest.mark.parametrize(
    "index",
    [
        None,
        3,
        {"datasets": None},
        {"datasets": {"mini": PINNED}},
        ["mini"],
        [PINNED],
        [{"name": "mini", "tasks": "all"}],
        [{"name": "mini", "tasks": ["t"]}],
        [{"name": "mini", "tasks": [{**PINNED, "path": None}]}],
        [{"name": "mini", "tasks": [{"name": "t", "path": "t", "git_commit_id": COMMIT}]}],
        [{"name": "mini", "tasks": [{"name": "t", "path": "t", "git_url": PINNED["git_url"]}]}],
    ],
)
def test_malformed_index_is_a_registry_error(tmp_path, monkeypatch, capsys, index):
    path = tmp_path / "registry.json"
    path.write_text(json.dumps(index))
    with pytest.raises(RegistryError, match="registry.json"):
        registry.load_index(str(path))
    # What `cb run dataset mini` does with it: one line, no traceback.
    monkeypatch.delenv("CUA_REGISTRY_HOME", raising=False)
    monkeypatch.setenv("CUA_BENCH_REGISTRY", str(path))
    assert cli_registry.resolve_dataset("mini") == (None, None)
    assert "Error: " in capsys.readouterr().out
