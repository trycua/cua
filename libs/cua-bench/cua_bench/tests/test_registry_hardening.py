"""What a dataset registry index may name: https URLs, full commits, inside paths."""

import json
import subprocess
import threading
import urllib.request
from concurrent.futures import ThreadPoolExecutor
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
        "./--stdin",
        "./--cone",
        "./-x",
        "a/-x",
        ".//-x",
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
def test_task_name_cannot_be_a_dot_path(name, no_git, tmp_path):
    with pytest.raises(RegistryError, match="invalid name"):
        registry.materialize(_harbor(name=name), root=tmp_path / "cache")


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


@pytest.mark.parametrize("is_dir", [False, True], ids=["file", "dir"])
def test_nested_symlink_escaping_checkout_is_rejected(is_dir, upstream, tmp_path):
    outside = tmp_path / "outside"
    if is_dir:
        outside.mkdir()
    else:
        outside.write_text("secret")
    commit = upstream({"set/ok/keep.py": "x"}, {"set/ok/main.py": str(outside)})
    with pytest.raises(RegistryError, match="outside the dataset checkout"):
        registry.materialize(_entry(path="set", git_commit_id=commit), root=tmp_path / "cache")


def test_harbor_inner_symlink_escaping_checkout_is_rejected(upstream, tmp_path):
    outside = tmp_path / "outside"
    outside.write_text("secret")
    commit = upstream({"t/keep.txt": "x"}, {"t/task.toml": str(outside)})
    with pytest.raises(RegistryError, match="outside the dataset checkout"):
        registry.materialize(_harbor(path="t", git_commit_id=commit), root=tmp_path / "cache")


@pytest.mark.parametrize(
    ("make", "path", "link", "target"),
    [
        (_entry, "set", "set/gitlink", "../.git"),
        (_entry, "set", "set/ok/gitcfg", "../../.git/config"),
        (_harbor, "t", "t/gitlink", "../.git"),
        (_harbor, "t", "t/sub/gitcfg", "../../.git/config"),
    ],
)
def test_symlink_into_git_metadata_is_rejected(make, path, link, target, upstream, tmp_path):
    commit = upstream({f"{path}/keep.txt": "x"}, {link: target})
    with pytest.raises(RegistryError, match=r"\.git"):
        registry.materialize(make(path=path, git_commit_id=commit), root=tmp_path / "cache")


def test_tasks_may_not_share_a_directory(no_git, tmp_path):
    first, second = (TaskRef(name, URL, COMMIT, name[0]) for name in ("a/b", "c/b"))
    other = TaskRef("a b", URL, COMMIT, "other")
    assert registry._safe(first.name) == registry._safe(other.name)
    entry = DatasetEntry(name="mini", version="1.0", tasks=(first, second, other))
    with pytest.raises(RegistryError, match="'a/b' and 'a b' need the same directory"):
        registry.materialize(entry, root=tmp_path)


def test_harbor_task_path_must_be_a_directory(upstream, tmp_path):
    commit = upstream({"t": "not a directory"})
    with pytest.raises(RegistryError, match="is not in"):
        registry.materialize(_harbor(path="t", git_commit_id=commit), root=tmp_path / "cache")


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
    calls = []

    def fake_git(args, cwd=None):
        calls.append(args)
        return "f" * 40

    monkeypatch.setattr(registry, "_git", fake_git)
    with pytest.raises(RegistryError, match="for the pinned commit"):
        registry.fetch_pinned(URL, COMMIT, ["t"], tmp_path / "repo")
    assert not (tmp_path / "repo").exists()
    assert not any("checkout" in call for call in calls)


def test_fetch_pinned_passes_option_terminator_to_git(monkeypatch, tmp_path):
    calls = []

    def fake_git(args, cwd=None):
        calls.append(args)
        return COMMIT if args[0] == "rev-parse" else ""

    monkeypatch.setattr(registry, "_git", fake_git)
    registry.fetch_pinned(URL, COMMIT, ["datasets/mini"], tmp_path / "repo")
    assert ["remote", "add", "--", "origin", URL] in calls
    assert ["sparse-checkout", "set", "--no-cone", "--", "datasets/mini"] in calls
    assert calls.index(["rev-parse", "FETCH_HEAD"]) < next(
        i for i, call in enumerate(calls) if "checkout" in call
    )


def test_git_isolates_config_and_disables_prompts(monkeypatch):
    seen = {}

    def fake_run(cmd, **kwargs):
        seen["cmd"] = cmd
        seen["env"] = kwargs["env"]
        return subprocess.CompletedProcess(cmd, 0, stdout="ok\n", stderr="")

    monkeypatch.setattr(subprocess, "run", fake_run)
    assert registry._git(["status"]) == "ok"
    assert seen["cmd"][:7] == [
        "git",
        "-c",
        "submodule.recurse=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
    ]
    assert seen["cmd"][7:] == ["status"]
    assert seen["env"]["GIT_ALLOW_PROTOCOL"] == "https"
    assert seen["env"]["GIT_TERMINAL_PROMPT"] == "0"


def test_git_refuses_other_transports(tmp_path):
    """Also after a redirect or an insteadOf rewrite in the user's git config."""
    for target in (tmp_path.as_uri(), "ssh://example.test/repo.git"):
        with pytest.raises(RegistryError, match="not allowed"):
            registry._git(["ls-remote", target])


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


def test_concurrent_downloads_do_not_clobber_each_other(monkeypatch, tmp_path):
    """Two callers of one dataset overlap: both get the complete checkout."""
    fetching = []
    overlap = threading.Event()

    def fake_git(args, cwd=None):
        if args[0] == "fetch":
            (cwd / "data").write_text("x")
            fetching.append(cwd)
            if len(fetching) > 1:
                overlap.set()
            overlap.wait(0.5)  # give the other caller time to interfere
        elif "checkout" in args:
            assert (cwd / "data").read_text() == "x"
        return COMMIT if args[0] == "rev-parse" else ""

    monkeypatch.setattr(registry, "_git", fake_git)
    dest = tmp_path / "base" / "repo"
    stale = tmp_path / "base" / "repo.partial-killed"
    stale.mkdir(parents=True)
    with ThreadPoolExecutor(2) as pool:
        calls = [pool.submit(registry.fetch_pinned, URL, COMMIT, ["t"], dest) for _ in range(2)]
        assert [call.result(timeout=30) for call in calls] == [dest, dest]
    assert len(fetching) == 1
    assert (dest / "data").read_text() == "x"
    assert sorted(p.name for p in dest.parent.iterdir()) == [".repo.lock", "repo"]


def test_failed_download_leaves_no_partial_copy(monkeypatch, tmp_path):
    def fake_git(args, cwd=None):
        raise RegistryError("network down")

    monkeypatch.setattr(registry, "_git", fake_git)
    with pytest.raises(RegistryError, match="network down"):
        registry.fetch_pinned(URL, COMMIT, ["t"], tmp_path / "repo")
    assert [p.name for p in tmp_path.iterdir()] == [".repo.lock"]


def test_a_download_from_a_git_hook_leaves_the_users_repository_alone(
    upstream, monkeypatch, tmp_path
):
    """Git sets GIT_DIR and others for its hooks; they name the user's repository."""
    commit = upstream({"t/main.py": "x = 1"})
    mine = tmp_path / "mine"
    mine.mkdir()

    def git(*args) -> str:
        return subprocess.run(
            ["git", *args], cwd=mine, check=True, capture_output=True, text=True
        ).stdout.strip()

    def state() -> tuple:
        return (
            git("symbolic-ref", "HEAD"),
            git("rev-parse", "HEAD"),
            (mine / ".git" / "config").read_text(),
            git("ls-files", "--stage", "-v"),
            sorted(p.name for p in mine.iterdir()),
        )

    git("init", "-q")
    (mine / "work.txt").write_text("mine")
    git("add", "-A")
    git("commit", "-qm", "mine")
    before = state()

    with monkeypatch.context() as hook:
        hook.setenv("GIT_DIR", str(mine / ".git"))
        hook.setenv("GIT_WORK_TREE", str(mine))
        hook.setenv("GIT_INDEX_FILE", str(mine / ".git" / "index"))
        hook.setenv("GIT_PREFIX", "")
        try:
            repo = registry.fetch_pinned(URL, commit, ["t"], tmp_path / "cache" / "repo")
        except RegistryError as error:
            repo = error

    assert state() == before
    assert isinstance(repo, Path), repo
    assert (repo / "t" / "main.py").read_text() == "x = 1"


def test_git_keeps_the_settings_that_ci_passes_in_the_environment(monkeypatch):
    monkeypatch.setenv("GIT_CONFIG_COUNT", "1")
    monkeypatch.setenv("GIT_CONFIG_KEY_0", "cua.test")
    monkeypatch.setenv("GIT_CONFIG_VALUE_0", "kept")
    assert registry._git(["config", "--get", "cua.test"]) == "kept"
