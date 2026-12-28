"""What a dataset registry index may name: https URLs, full commits, inside paths."""

import json
import subprocess
import urllib.request
from pathlib import Path

import pytest

from cua_bench import registry
from cua_bench.registry import DatasetEntry, RegistryError, TaskRef

URL = "https://registry.test/upstream.git"
COMMIT = "0123456789abcdef0123456789abcdef01234567"


def _entry(**overrides) -> DatasetEntry:
    fields = {"git_url": URL, "git_commit_id": COMMIT, "path": "datasets/mini", **overrides}
    return DatasetEntry(name="mini", version="1.0", **fields)


def _harbor(**overrides) -> DatasetEntry:
    fields = {"name": "t", "git_url": URL, "git_commit_id": COMMIT, "path": "t", **overrides}
    return DatasetEntry(name="mini", version="1.0", tasks=(TaskRef(**fields),))


@pytest.fixture
def no_git(monkeypatch):
    def fail(*args, **kwargs):
        pytest.fail("git must not run for a rejected entry")

    monkeypatch.setattr(registry, "_git", fail)


@pytest.fixture
def upstream(tmp_path, monkeypatch):
    """A local repo that git reaches through an https URL; returns a commit function."""
    repo = tmp_path / "upstream"
    repo.mkdir()
    gitconfig = tmp_path / "gitconfig"
    gitconfig.write_text(
        f'[user]\n\tname = t\n\temail = t@t\n[url "{repo.as_uri()}"]\n\tinsteadOf = {URL}\n'
    )
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", str(gitconfig))
    monkeypatch.setattr(registry, "GIT_PROTOCOLS", "file")

    def git(*args) -> str:
        return subprocess.run(
            ["git", *args], cwd=repo, check=True, capture_output=True, text=True
        ).stdout.strip()

    git("init", "-q")
    git("config", "uploadpack.allowAnySHA1InWant", "true")

    def commit(files: dict[str, str], links: dict[str, str] | None = None) -> str:
        for name, text in files.items():
            (repo / name).parent.mkdir(parents=True, exist_ok=True)
            (repo / name).write_text(text)
        for name, target in (links or {}).items():
            (repo / name).parent.mkdir(parents=True, exist_ok=True)
            (repo / name).symlink_to(target)
        git("add", "-A")
        git("commit", "-qm", "c")
        return git("rev-parse", "HEAD")

    return commit


@pytest.mark.parametrize(
    "url",
    [
        "http://github.com/trycua/cua.git",
        "file:///srv/repo",
        "git://github.com/trycua/cua.git",
        "ssh://git@github.com/trycua/cua.git",
        "git@github.com:trycua/cua.git",
        "ext::sh -c id",
        "--upload-pack=id",
        "https://-oProxyCommand=id/x",
        "https://",
        "https://host/a b",
        "https://host/a\nb",
        "/srv/repo",
        "https://[bad/x",
    ],
)
@pytest.mark.parametrize("make", [_entry, _harbor])
def test_git_url_must_be_https(make, url, no_git, tmp_path):
    with pytest.raises(RegistryError, match="git_url must be an https:// URL"):
        registry.materialize(make(git_url=url), root=tmp_path)


@pytest.mark.parametrize(
    "commit", ["main", "HEAD", "v1.0", COMMIT[:12], COMMIT + "0", "g" * 40, "--all", COMMIT + "\n"]
)
@pytest.mark.parametrize("make", [_entry, _harbor])
def test_commit_must_be_a_full_hash(make, commit, no_git, tmp_path):
    with pytest.raises(RegistryError, match="full 40-hex commit"):
        registry.materialize(make(git_commit_id=commit), root=tmp_path)


@pytest.mark.parametrize(
    "path",
    [
        "../x",
        "a/../../x",
        "a/..",
        "/etc",
        ".",
        "./",
        "-x",
        "a\\..\\b",
        "C:/x",
        ".git/hooks",
        "a\nb",
    ],
)
@pytest.mark.parametrize("make", [_entry, _harbor])
def test_path_must_stay_inside(make, path, no_git, tmp_path):
    with pytest.raises(RegistryError, match="path must stay inside"):
        registry.materialize(make(path=path), root=tmp_path)


@pytest.mark.parametrize("name", ["..", ".", ""])
def test_task_name_cannot_be_a_dot_path(name, upstream, tmp_path):
    commit = upstream({"t/main.py": "x"})
    with pytest.raises(RegistryError, match="invalid name"):
        registry.materialize(_harbor(name=name, git_commit_id=commit), root=tmp_path / "cache")


@pytest.mark.parametrize("make", [_entry, _harbor])
def test_path_that_is_an_escaping_symlink_is_rejected(make, upstream, tmp_path):
    outside = tmp_path / "outside"
    outside.mkdir()
    commit = upstream({"README": "x"}, {"evil": str(outside)})
    with pytest.raises(RegistryError, match="outside the dataset checkout"):
        registry.materialize(make(path="evil", git_commit_id=commit), root=tmp_path / "cache")


def test_task_that_is_an_escaping_symlink_is_rejected(upstream, tmp_path):
    commit = upstream({"set/ok/main.py": "x"}, {"set/evil": "../../../../.."})
    with pytest.raises(RegistryError, match="outside the dataset checkout"):
        registry.materialize(_entry(path="set", git_commit_id=commit), root=tmp_path / "cache")


@pytest.mark.parametrize("make", [_entry, _harbor])
def test_cache_is_keyed_by_the_pin(make, upstream, tmp_path):
    first = upstream({"t/a/main.py": "one"})
    second = upstream({"t/a/main.py": "two"})
    cache = tmp_path / "cache"

    def text(commit):
        tasks = registry.materialize(make(path="t", git_commit_id=commit), root=cache)
        return next(tasks.rglob("main.py") if make is _entry else tasks.glob("*/a/main.py"))

    one, two = text(first), text(second)
    assert (one.read_text(), two.read_text()) == ("one", "two")
    assert text(first) == one  # the same pin is the same cached directory


def test_cache_key_covers_url_commit_and_path():
    pin = TaskRef("t", URL, COMMIT, "t")
    others = [
        TaskRef("t", "https://other.test/upstream.git", COMMIT, "t"),
        TaskRef("t", URL, "f" * 40, "t"),
        TaskRef("t", URL, COMMIT, "u"),
    ]
    keys = {registry._cache_key("mini@1.0", [p]) for p in [pin, *others]}
    assert len(keys) == 4
    assert registry._cache_key("mini@1.0", [pin]) in keys


def test_served_commit_must_be_the_pinned_one(monkeypatch, tmp_path):
    monkeypatch.setattr(registry, "_git", lambda args, cwd=None: "f" * 40)
    with pytest.raises(RegistryError, match="for the pinned commit"):
        registry.fetch_pinned(URL, COMMIT, ["t"], tmp_path / "repo")
    assert not (tmp_path / "repo").exists()


def test_git_refuses_other_transports(tmp_path):
    """Also after a redirect or an insteadOf rewrite in the user's git config."""
    with pytest.raises(RegistryError, match="not allowed"):
        registry._git(["ls-remote", tmp_path.as_uri()])


@pytest.mark.parametrize(
    "source", ["http://example.test/r.json", "file:///etc/passwd", "ftp://example.test/r.json"]
)
def test_index_url_must_be_https(source, monkeypatch):
    def fail(*args, **kwargs):
        pytest.fail("a rejected index must not be fetched")

    monkeypatch.setattr(urllib.request, "build_opener", fail)
    monkeypatch.setenv("CUA_BENCH_REGISTRY", source)
    with pytest.raises(RegistryError, match="must be an https:// URL"):
        registry.load_index()


def test_index_redirect_must_stay_on_https():
    request = urllib.request.Request("https://example.test/r.json")
    redirect = registry._HttpsRedirects().redirect_request
    with pytest.raises(RegistryError, match="redirect must be an https:// URL"):
        redirect(request, None, 302, "Found", {}, "http://example.test/r.json")
    followed = redirect(request, None, 302, "Found", {}, "https://cdn.test/r.json")
    assert followed.full_url == "https://cdn.test/r.json"


def test_bundled_index_is_valid():
    for item in json.loads(Path(registry.BUNDLED_INDEX).read_text())["datasets"]:
        registry._validated(TaskRef("", item["git_url"], item["git_commit_id"], item["path"]))
