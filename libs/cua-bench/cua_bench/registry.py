"""Versioned dataset registry: ``name@version`` pinned to a git commit.

``cb run dataset <name>[@<version>]`` and ``cb interact --dataset`` resolve a
dataset through a registry index (JSON), then fetch exactly the pinned
content with a shallow, sparse git checkout into a per-version cache. A plain
name resolves to the highest version. Fetched versions are immutable, so a
cached one is used offline.

Index sources, first match wins:

1. ``CUA_BENCH_REGISTRY``: a path or https URL of a registry JSON;
2. the index bundled with cua-bench (``cua_bench/registry.json``).

Two entry shapes are accepted (both in one list):

* cua-bench: ``{"name", "version", "description", "git_url",
  "git_commit_id", "path", "image"}``: one directory of task directories.
  ``image`` (optional) is the desktop image for tasks that name none: a
  :mod:`cua_bench.images` constant (``BENCH_WEB``) or a registry ref;
* Harbor (``harbor-framework/harbor`` ``registry.json``): ``{"name",
  "version", "description", "tasks": [{"name", "git_url", "git_commit_id",
  "path"}]}``: each task pinned on its own. Harbor task directories
  (``task.toml``) need the Harbor adapter to run; they are fetched as-is.

Entries are executable content, so what they may name is strict: ``git_url`` is
an ``https://`` URL, ``git_commit_id`` a full 40-hex commit (never a branch or
tag, which can move) and ``path`` a directory inside that checkout. The cache is
keyed by a digest of those values, so two registries that reuse a
``name@version`` never share content.

``CUA_REGISTRY_HOME`` (0.2.x) still points at a local ``<dir>/datasets/<name>``
tree and bypasses the index.
"""

from __future__ import annotations

import hashlib
import http.client
import json
import os
import re
import shutil
import subprocess
import urllib.parse
import urllib.request
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Optional

from cua_bench.sessions.manager import exclusive_lock

BUNDLED_INDEX = Path(__file__).resolve().parent / "registry.json"
GIT_TIMEOUT_S = 300
#: Transports git may use, redirects and ``insteadOf`` rewrites included.
GIT_PROTOCOLS = "https"
_GIT_SAFE_CONFIG = (
    "-c",
    "submodule.recurse=false",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
)
#: What ties git to one repository (``git rev-parse --local-env-vars``, without
#: the ``GIT_CONFIG_PARAMETERS``/``GIT_CONFIG_COUNT`` settings). Git sets these for
#: its hooks, and they win over the directory git runs in.
_GIT_REPO_ENV = frozenset(
    {
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_CONFIG",
        "GIT_DIR",
        "GIT_GRAFT_FILE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_REPLACE_REF_BASE",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    }
)


def _public_url(url: str) -> str:
    """``url`` with only its scheme, host and path.

    An index may pin a private repository as ``https://user:token@host/...``,
    and an index URL may carry a ``?token=``.
    """
    scheme, sep, rest = url.partition("://") if "://" in url else ("", "", url)
    authority, slash, path = rest.partition("/")
    host = authority.rpartition("@")[2]
    return scheme + sep + re.split(r"[?#]", host + slash + path)[0]


def _with_public_urls(text: str) -> str:
    """``text`` (such as git's output) with every URL in it reduced to its public part."""
    return re.sub(r"[A-Za-z][A-Za-z0-9+.-]*://[^\s'\"]+", lambda m: _public_url(m[0]), text)


class RegistryError(RuntimeError):
    """A dataset that cannot be resolved or fetched. Its message shows no URL credentials."""

    def __init__(self, message: str) -> None:
        super().__init__(_with_public_urls(message))


@dataclass(frozen=True)
class TaskRef:
    name: str
    git_url: str
    git_commit_id: str
    path: str


@dataclass(frozen=True)
class DatasetEntry:
    name: str
    version: str
    description: str = ""
    #: cua-bench shape: one directory of tasks.
    git_url: Optional[str] = None
    git_commit_id: Optional[str] = None
    path: Optional[str] = None
    #: Harbor shape: each task pinned on its own.
    tasks: tuple[TaskRef, ...] = field(default_factory=tuple)
    #: Desktop image for the dataset's tasks that name none (a
    #: ``cua_bench.images`` constant such as ``BENCH_WEB``, or a registry ref).
    image: Optional[str] = None

    @property
    def default_image(self) -> Optional[str]:
        """``image`` as a ref (constants resolve through :mod:`cua_bench.images`)."""
        if not self.image:
            return None
        from cua_bench import images

        if re.fullmatch(r"BENCH_[A-Z0-9_]+", self.image) and hasattr(images, self.image):
            return images.image(self.image)
        return self.image

    @property
    def ref(self) -> str:
        return f"{self.name}@{self.version}"

    @property
    def is_harbor(self) -> bool:
        return bool(self.tasks) and not self.path


def cache_root() -> Path:
    if os.environ.get("CUA_BENCH_REGISTRY_CACHE"):
        return Path(os.environ["CUA_BENCH_REGISTRY_CACHE"])
    # $CUA_HOME, else ~/.cua (the Rust core's rule).
    home = os.environ.get("CUA_HOME") or str(Path.home() / ".cua")
    return Path(home) / "cbregistry"


def parse_ref(ref: str) -> tuple[str, Optional[str]]:
    """``name@version`` -> (name, version); a plain name has no version."""
    name, sep, version = ref.strip().partition("@")
    if not name:
        raise RegistryError(f"invalid dataset reference {ref!r}")
    return name, (version or None) if sep else None


def _version_key(version: str) -> tuple:
    """Orders versions as SemVer does: ``1.0.0-rc1`` comes before ``1.0.0``."""

    def key(text: str) -> tuple:
        return tuple((0, int(p)) if p.isdigit() else (1, p) for p in re.split(r"[.\-]", text))

    release, dash, prerelease = version.partition("+")[0].partition("-")
    return key(release), (0, key(prerelease)) if dash else (1,)


def _https_url(url: Any, what: str) -> str:
    """``url`` if it is a plain https URL, else a :class:`RegistryError`."""
    text = str(url or "")
    try:
        parts = urllib.parse.urlsplit(text)
        host = parts.hostname or ""
    except ValueError:
        parts, host = None, ""
    if (
        parts is None
        or parts.scheme != "https"
        or not host
        or host.startswith("-")
        or re.search(r"[\s\x00-\x1f\x7f\\]", text)
    ):
        raise RegistryError(f"{what} must be an https:// URL, got {_public_url(text)!r}")
    return text


class _HttpsRedirects(urllib.request.HTTPRedirectHandler):
    """Follow redirects only to https."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        _https_url(newurl, "a dataset registry redirect")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def _read_index_text(source: str) -> str:
    if re.match(r"^[A-Za-z][A-Za-z0-9+.-]*://", source):
        url = _https_url(source, "the dataset registry")
        if "@" in urllib.parse.urlsplit(url).netloc:
            raise RegistryError("the dataset registry URL must not contain a user name or password")
        with urllib.request.build_opener(_HttpsRedirects).open(url, timeout=60) as reply:
            return reply.read().decode("utf-8")
    return Path(source).expanduser().read_text(encoding="utf-8")


def _required(item: Any, key: str, what: str) -> str:
    """``item[key]`` as text, if ``item`` is an object that has it."""
    if not isinstance(item, dict):
        raise RegistryError(f"{what} is not an object")
    if item.get(key) in (None, ""):
        raise RegistryError(f"{what} has no {key!r}")
    return str(item[key])


def _parse_entry(item: Any, what: str) -> DatasetEntry:
    name = _required(item, "name", what)
    raw_tasks = item.get("tasks") or []
    if not isinstance(raw_tasks, list):
        raise RegistryError(f"{what}: 'tasks' is not a list")
    tasks = []
    for number, task in enumerate(raw_tasks):
        where = f"{what}: task {number}"
        path = _required(task, "path", where)
        tasks.append(
            TaskRef(
                name=str(task.get("name") or Path(path).name),
                git_url=_required(task, "git_url", where),
                git_commit_id=_required(task, "git_commit_id", where),
                path=path,
            )
        )
    return DatasetEntry(
        name=name,
        version=str(item.get("version") or "latest"),
        description=str(item.get("description") or ""),
        git_url=item.get("git_url"),
        git_commit_id=item.get("git_commit_id"),
        path=item.get("path"),
        tasks=tuple(tasks),
        image=item.get("image") or None,
    )


def load_index(source: Optional[str] = None) -> list[DatasetEntry]:
    """The registry's datasets (``CUA_BENCH_REGISTRY`` or the bundled index)."""
    source = source or os.environ.get("CUA_BENCH_REGISTRY") or str(BUNDLED_INDEX)
    try:
        raw = json.loads(_read_index_text(source))
    except (OSError, ValueError, http.client.HTTPException) as error:
        raise RegistryError(f"cannot read the dataset registry {source}: {error}") from error
    items = raw.get("datasets", raw) if isinstance(raw, dict) else raw
    if not isinstance(items, list):
        raise RegistryError(f"the dataset registry {source} holds no list of datasets")
    return [
        _parse_entry(item, f"the dataset registry {source}: dataset {number}")
        for number, item in enumerate(items)
    ]


def find_entry(ref: str, entries: list[DatasetEntry]) -> Optional[DatasetEntry]:
    name, version = parse_ref(ref)
    matches = [e for e in entries if e.name == name]
    if version not in (None, "latest"):
        matches = [e for e in matches if e.version == version]
    if not matches:
        return None
    return max(matches, key=lambda e: _version_key(e.version))


def _git(args: list[str], cwd: Optional[Path] = None) -> str:
    try:
        out = subprocess.run(
            ["git", *_GIT_SAFE_CONFIG, *args],
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=GIT_TIMEOUT_S,
            env={
                **{k: v for k, v in os.environ.items() if k not in _GIT_REPO_ENV},
                "GIT_ALLOW_PROTOCOL": GIT_PROTOCOLS,
                "GIT_TERMINAL_PROMPT": "0",
            },
        )
    except FileNotFoundError as error:
        raise RegistryError("git is not installed") from error
    except subprocess.TimeoutExpired as error:
        raise RegistryError(f"git {' '.join(args[:2])} timed out") from error
    if out.returncode != 0:
        raise RegistryError(f"git {' '.join(args)} failed: {out.stderr.strip()[-500:]}")
    return out.stdout.strip()


def _pinned_commit(commit: Any) -> str:
    text = str(commit or "")
    if not re.fullmatch(r"[0-9a-fA-F]{40}", text):
        raise RegistryError(f"git_commit_id must be a full 40-hex commit, got {text!r}")
    return text.lower()


def _repo_path(path: Any) -> str:
    """``path`` normalized, if it names something below the repository root."""
    text = str(path or "")
    parts = [part for part in text.split("/") if part not in ("", ".")]
    if (
        not parts
        or text.startswith(("/", "-"))
        or re.search(r"[\x00-\x1f\x7f\\:]", text)
        or any(part == ".." or part.lower() == ".git" or part.startswith("-") for part in parts)
    ):
        raise RegistryError(f"path must stay inside the repository, got {text!r}")
    return "/".join(parts)


def _inside(repo: Path, path: Path) -> Path:
    """``path`` if, with symlinks resolved, it is strictly inside ``repo``."""
    root, target = repo.resolve(), path.resolve()
    if target == root or not target.is_relative_to(root):
        raise RegistryError(f"{path.name} resolves outside the dataset checkout")
    if any(part.lower() == ".git" for part in target.relative_to(root).parts):
        raise RegistryError(f"{path.name} resolves into .git")
    return path


def _validate_tree(repo: Path, tree: Path) -> None:
    """Ensure ``tree`` and every directory or file inside it stay inside ``repo``."""
    _inside(repo, tree)
    for dirpath, dirnames, filenames in os.walk(tree, followlinks=False):
        parent = Path(dirpath)
        for name in (*dirnames, *filenames):
            _inside(repo, parent / name)


def fetch_pinned(git_url: str, commit: str, paths: list[str], dest: Path) -> Path:
    """Shallow, sparse checkout of ``paths`` at ``commit`` into ``dest``.

    Concurrent callers for the same ``dest`` take turns: the first downloads,
    the others use its result.
    """
    git_url = _https_url(git_url, "git_url")
    commit = _pinned_commit(commit)
    paths = sorted({_repo_path(path) for path in paths})
    if (dest / ".cb-complete").exists():
        return dest
    with exclusive_lock(dest.with_name(f".{dest.name}.lock")):
        if not (dest / ".cb-complete").exists():
            # The lock is ours, so these are left over from killed downloads.
            for stale in dest.parent.glob(f"{dest.name}.partial-*"):
                shutil.rmtree(stale, ignore_errors=True)
            _download_pinned(git_url, commit, paths, dest)
    return dest


def _download_pinned(git_url: str, commit: str, paths: list[str], dest: Path) -> None:
    """Fetch into a directory of its own, then rename it to ``dest``."""
    tmp = dest.with_name(f"{dest.name}.partial-{uuid.uuid4().hex}")
    tmp.mkdir(parents=True)
    try:
        _git(["init", "-q"], tmp)
        _git(["remote", "add", "--", "origin", git_url], tmp)
        _git(["sparse-checkout", "set", "--no-cone", "--", *paths], tmp)
        _git(["fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", commit], tmp)
        fetched = _git(["rev-parse", "FETCH_HEAD"], tmp)
        if fetched != commit:
            raise RegistryError(f"{git_url} served {fetched} for the pinned commit {commit}")
        _git(["-c", "advice.detachedHead=false", "checkout", "-q", "FETCH_HEAD"], tmp)
        head = _git(["rev-parse", "HEAD"], tmp)
        if head != commit:
            raise RegistryError(f"{git_url} served {head} for the pinned commit {commit}")
        # The checkout is complete: the cache needs no credentials to fetch more.
        public_url = _public_url(git_url)
        _git(["remote", "set-url", "--", "origin", public_url], tmp)
        (tmp / ".git" / "FETCH_HEAD").unlink(missing_ok=True)  # it names the URL too
        (tmp / ".cb-complete").write_text(f"{public_url} {commit}\n")
        shutil.rmtree(dest, ignore_errors=True)
        tmp.rename(dest)
    except BaseException:
        shutil.rmtree(tmp, ignore_errors=True)
        raise


def _safe(name: str) -> str:
    safe = re.sub(r"[^A-Za-z0-9._@-]+", "_", name)
    if not safe.strip("."):
        raise RegistryError(f"invalid name {name!r} in the dataset registry")
    return safe


def _cache_key(ref: str, tasks: list[TaskRef]) -> str:
    """``ref`` plus a digest of everything that decides the cached content."""
    pins = sorted([t.git_url, t.git_commit_id, t.path, t.name] for t in tasks)
    digest = hashlib.sha256(json.dumps([ref, pins]).encode()).hexdigest()
    return f"{_safe(ref)}-{digest[:20]}"


def _validated(task: TaskRef, *, require_name: bool = False) -> TaskRef:
    if require_name or task.name:
        _safe(task.name)
    return TaskRef(
        name=task.name,
        git_url=_https_url(task.git_url, "git_url"),
        git_commit_id=_pinned_commit(task.git_commit_id),
        path=_repo_path(task.path),
    )


def materialize(entry: DatasetEntry, root: Optional[Path] = None) -> Path:
    """The local directory of an entry's tasks (fetched once per pinned content)."""
    if entry.path and not (entry.git_url and entry.git_commit_id):
        raise RegistryError(f"{entry.ref} has a path but no git_url/git_commit_id")
    if not entry.path and not entry.tasks:
        raise RegistryError(f"{entry.ref} lists no tasks")
    pins = (
        [TaskRef("", entry.git_url or "", entry.git_commit_id or "", entry.path)]
        if entry.path
        else list(entry.tasks)
    )
    try:
        pins = [_validated(pin, require_name=not entry.path) for pin in pins]
    except RegistryError as error:
        raise RegistryError(f"{entry.ref}: {error}") from error
    by_directory: dict[str, TaskRef] = {}
    for pin in pins if not entry.path else ():
        other = by_directory.setdefault(_safe(pin.name), pin)
        if other != pin:
            raise RegistryError(
                f"{entry.ref}: tasks {other.name!r} and {pin.name!r} need the same "
                f"directory name {_safe(pin.name)!r}"
            )
    base = (root or cache_root()) / _cache_key(entry.ref, pins)
    if entry.path:
        pin = pins[0]
        repo = fetch_pinned(pin.git_url, pin.git_commit_id, [pin.path], base / "repo")
        dataset = _inside(repo, repo / pin.path)
        if not dataset.is_dir():
            raise RegistryError(f"{entry.ref}: {pin.path} is not in {pin.git_url}")
        _validate_tree(repo, dataset)
        return dataset
    groups: dict[tuple[str, str], list[TaskRef]] = {}
    for task in pins:
        groups.setdefault((task.git_url, task.git_commit_id), []).append(task)
    tasks_dir = base / "tasks"
    tasks_dir.mkdir(parents=True, exist_ok=True)
    for index, ((url, commit), tasks) in enumerate(sorted(groups.items())):
        repo = fetch_pinned(url, commit, [t.path for t in tasks], base / f"repo{index}")
        for task in tasks:
            target = _inside(repo, repo / task.path)
            if not target.is_dir():
                raise RegistryError(f"{entry.ref}: {task.path} is not in {url}")
            _validate_tree(repo, target)
            link = tasks_dir / _safe(task.name)
            if not link.exists():
                # Replaced atomically: another process may be linking it too.
                tmp = base / f".link-{uuid.uuid4().hex}"
                tmp.symlink_to(os.path.relpath(target, tasks_dir), target_is_directory=True)
                os.replace(tmp, link)
    return tasks_dir


#: The public registry browser (the same datasets, with task previews).
REGISTRY_URL = "https://cua.ai/cuabench/registry"


def resolve_entry(ref: str, *, index: Optional[str] = None) -> tuple[Path, Optional[DatasetEntry]]:
    """A dataset reference to its local directory and index entry.

    The entry is None for a ``CUA_REGISTRY_HOME`` dataset (no index).
    """
    legacy = os.environ.get("CUA_REGISTRY_HOME")
    if legacy:
        name, _ = parse_ref(ref)
        path = Path(legacy) / "datasets" / name
        if path.is_dir():
            return path, None
        raise RegistryError(f"{name} is not in CUA_REGISTRY_HOME ({legacy})")
    entries = load_index(index)
    entry = find_entry(ref, entries)
    if entry is None:
        known = ", ".join(sorted({e.ref for e in entries})) or "none"
        raise RegistryError(
            f"dataset {ref!r} is not in the registry (known: {known}). "
            f"List them with `cb dataset list`; browse {REGISTRY_URL}"
        )
    return materialize(entry), entry


def resolve(ref: str, *, index: Optional[str] = None) -> Path:
    """A dataset reference (``name`` or ``name@version``) to a local directory."""
    return resolve_entry(ref, index=index)[0]


def list_entries(index: Optional[str] = None) -> list[dict[str, Any]]:
    return [
        {
            "name": e.name,
            "version": e.version,
            "ref": e.ref,
            "description": e.description,
            "format": "harbor" if e.is_harbor else "cua-bench",
            "source": (
                f"{_public_url(str(e.git_url))}@{str(e.git_commit_id or '')[:12]}:{e.path}"
                if e.path
                else None
            ),
            "tasks": len(e.tasks) if e.tasks else None,
            "image": e.image,
        }
        for e in load_index(index)
    ]
