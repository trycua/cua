#!/usr/bin/env python3
"""Decide whether a pull request needs the `E2E: cua SDK` suite.

The workflow's `paths:` filter (e2e-cua-sdk.yml) decides whether the workflow
starts at all. The package graph narrows the libraries the suite builds,
and standalone driver test targets never enter the reference images.
For `docs/content/docs/**`, the suite runs the test= blocks from
tests/e2e/cua-sdk/docs/extract.py in page order and joins results by block ID.
Prose, skipped examples and unassociated illustrations can change independently.
CI: Check Docs Links already validates standalone cli-shape blocks on MDX pages.

Output (stdout and $GITHUB_OUTPUT): `run=true|false` and `reason=...`.

It runs the suite (fails closed) when:
  * the event is not a pull request (nightly, manual dispatch);
  * the changed-file list is empty, or any file or git object cannot be read;
  * a changed path matches PATHS and is an input of the build or suite;
  * a changed docs page changes a runnable block or its linked output, outside
    the standalone CLI check;
  * a tagged page is renamed or copied, or a required guide loses its last tag.

Changed files outside both lists (the repo README, other apps) are ignored, as
the workflow's own `paths:` filter ignores them. Docs files that are not pages
(meta.json, redirects, images) are ignored: the suite does not read them.
"""

from __future__ import annotations

import importlib.util
import os
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Optional, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_graph  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
EXTRACT = REPO / "tests" / "e2e" / "cua-sdk" / "docs" / "extract.py"

DOCS_ROOT = "docs/content/docs/"
DOCS_GLOB = DOCS_ROOT + "**"
PAGE_SUFFIXES = (".md", ".mdx")

# Everything in e2e-cua-sdk.yml `on.pull_request.paths` except DOCS_GLOB.
PATHS = (
    "libs/cua/**",
    "libs/cua-spacesd/**",
    "libs/images/**",
    "libs/python/cua-sandbox/**",
    # The cua-driver crates the static cua-spacesd build compiles, the closure
    # `cargo metadata --filter-platform x86_64-unknown-linux-musl` reports from
    # libs/cua-spacesd, and the files they include at compile time. Their
    # manifests inherit from the driver workspace root. The macOS and Windows
    # platform crates are not compiled on this Linux runner, but cargo's
    # lockfile covers them, so only their manifests count (`--locked`).
    # test_driver_closure_is_listed walks the Cargo.toml path dependencies and
    # fails when a crate is missing here.
    *(
        f"libs/cua-driver/rust/crates/{crate}/**"
        for crate in (
            "cua-driver-contract",
            "cua-driver-core",
            "cua-driver-os-api",
            "cua-driver-sdk",
            "cursor-overlay",
            "platform-linux",
        )
    ),
    "libs/cua-driver/rust/crates/platform-macos/Cargo.toml",
    "libs/cua-driver/rust/crates/platform-windows/Cargo.toml",
    "libs/cua-driver/rust/Cargo.toml",
    "libs/cua-driver/rust/Skills/**",  # include_str! in cua-driver-core
    "libs/cua-driver/rust/include/**",  # include_str! in cua-driver-sdk
    "libs/cua-driver/wayland-helper/**",  # include_str! in platform-linux
    "tests/e2e/cua-sdk/**",
    # The browse-the-web scenario's MCP client session.
    "tests/e2e/browse/**",
    # The docs lane's tag policy.
    "docs/code-block-policy.json",
    # What the job runs around the suite: gVisor, the toolchain, the cache, the scope script.
    "scripts/images/install-gvisor.sh",
    "scripts/ci/lib/docker-sccache.sh",
    ".github/actions/linux-rust-prep/**",
    ".github/actions/setup-protoc/**",
    ".github/actions/rust-cache/**",
    ".github/scripts/e2e_cua_sdk_scope.py",
    ".github/scripts/ci_graph.py",
    ".github/workflows/e2e-cua-sdk.yml",
)


def _glob(pattern: str) -> re.Pattern[str]:
    """A GitHub `paths:` glob: `**` crosses `/`, `*` and `?` do not."""
    out, i = [], 0
    while i < len(pattern):
        if pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            out.append("[^/]")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out) + r"\Z")


_INPUTS = [_glob(p) for p in PATHS]


# The package graph narrows the two broad entries of PATHS (CUA-3558): a file under libs/cua/ or
# libs/cua-spacesd/ is an input only when it belongs to the dependency closure of what the suite
# builds and runs. The roots are the SDK and CLI crates, the static cua-spacesd, the cua-test-fixtures
# crate (libs/cua-spacesd/tests/spaces-e2e), the Rust half of the suite and the TypeScript package.
GRAPH_SCOPED = ("libs/cua/", "libs/cua-spacesd/")
ROOT_NAMES = ("cua-sdk", "cua-sdk-native", "cua-cli", "cua-spacesd", "cua-sdk-e2e", "cua-spaces-e2e")
ROOT_DIRS = ("libs/cua/typescript", "libs/cua/python")
# Directories of libs/cua that the suite never builds, loads or runs.
NOT_INPUT_DIRS = ("libs/cua/swift/", "libs/cua/kotlin/", "libs/cua/vz/", "libs/cua/bench/")


def closure(graph: "ci_graph.Graph") -> set[str]:
    roots = {d for n in ROOT_NAMES for d in graph.by_name(n)} | {d for d in ROOT_DIRS if d in graph.packages}
    return graph.closure(roots)


# Release notes and a package's top-level README are read by no build or test.
_NOT_BUILT = re.compile(r"(^|.*/)CHANGELOG\.md\Z|libs/cua(-spacesd)?/[^/]+\.md\Z")


def _graph_input(path: str, graph: "ci_graph.Graph", closed: set[str]) -> bool:
    if _NOT_BUILT.match(path):
        return False
    if graph.workspace_file(path):
        return True  # a workspace root manifest, lockfile or toolchain pin affects every member
    if path.startswith(NOT_INPUT_DIRS):
        return False
    owner = graph.owner(path)
    if owner is None:
        return True  # scripts, protos, images, config: no package to ask, so it counts
    # A package nested in a closure package (a crate's web/ folder) is built into it.
    return owner in closed or any(owner.startswith(d + "/") for d in closed)


def is_input(path: str, graph: Optional["ci_graph.Graph"] = None) -> bool:
    if not any(rx.match(path) for rx in _INPUTS):
        return False
    # The reference images link the driver libraries through cua-spacesd.
    # Cargo never builds a path dependency's standalone test targets.
    if ci_graph.is_integration_test(path, "libs/cua-driver/rust"):
        return False
    if graph is not None and path.startswith(GRAPH_SCOPED):
        return _graph_input(path, graph, closure(graph))
    return True


def is_page(path: str) -> bool:
    return path.startswith(DOCS_ROOT) and path.endswith(PAGE_SUFFIXES)


@dataclass(frozen=True)
class Change:
    status: str  # git name-status letter: A, M, D, R, C, T
    path: str  # the path at the head (at the base for D)
    old_path: Optional[str] = None  # the path at the base, for R and C


Reader = Callable[[str, str], Optional[str]]  # (side: "base" | "head", path) -> text or None


class Unreadable(Exception):
    pass


def _extract():
    spec = importlib.util.spec_from_file_location("e2e_docs_extract", EXTRACT)
    if spec is None or spec.loader is None:
        raise Unreadable(f"cannot load {EXTRACT}")
    module = importlib.util.module_from_spec(spec)
    # dataclasses resolves string annotations through sys.modules.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class _Text:
    """The one thing extract.fences asks of a path: read_text."""

    def __init__(self, text: str) -> None:
        self._text = text

    def read_text(self, encoding: str = "utf-8") -> str:
        return self._text


def _fences(extract, text: Optional[str], path: str):
    if text is None:
        raise Unreadable(f"{path} is not readable")
    return extract.fences(_Text(text), path)


def _tagged(fences) -> bool:
    return any("test" in f.attrs for f in fences)


def _cli_only(f) -> bool:
    # cli_shape.py reads *.mdx only. Leave generated blocks, mixed lanes and
    # anything with setup or session metadata on the conservative path.
    return (
        f.page.endswith(".mdx")
        and not f.generated
        and f.disposition == "test"
        and f.attrs["test"] == "cli-shape"
        and bool(f.block_id)
        and f.attrs.keys() <= {"test", "id", "title"}
    )


def _signature(fences) -> list[tuple[str, str, str, bool]]:
    # Order matters for cumulative sessions. The full info string retains
    # language, flags, preludes, env and every attribute. Only a test without
    # a stable ID depends on its absolute fence index (see extract.Block.id).
    signature = []
    for f in fences:
        if "test" in f.attrs and not _cli_only(f):
            signature.append((f.qualified_id, f.info, f.code, f.generated))
        elif "output-of" in f.attrs:
            signature.append((f.attrs["output-of"], f.info, f.code, f.generated))
    return signature


def page_effect(change: Change, read: Reader, extract) -> Optional[str]:
    """Why this docs page change can change a suite result, or None."""
    base_path = change.old_path or change.path
    base, head = [], []
    if change.status != "A":
        base = _fences(extract, read("base", base_path), base_path)
    if change.status != "D":
        head = _fences(extract, read("head", change.path), change.path)
    if not (_tagged(base) or _tagged(head)):
        return None  # no tagged block before or after: nothing the suite runs
    if change.status not in ("M", "A", "D"):
        return f"{change.path} ({change.status}) has tagged blocks"
    # test_guides_are_tagged also counts CLI blocks toward the last tag.
    if not _tagged(head) and change.path.removeprefix(DOCS_ROOT) in extract.GUIDES:
        return f"{change.path} loses its last tagged block"
    if _signature(base) != _signature(head):
        return f"{change.path} changes a runnable block or its output"
    return None


def decide(
    changes: Sequence[Change],
    read: Reader,
    event: str = "pull_request",
    head_ref: str = "",
    extract=None,
    graph: Optional["ci_graph.Graph"] = None,
) -> tuple[bool, str]:
    if event != "pull_request":
        return True, f"{event} runs the suite"
    if head_ref.startswith("release-please--"):
        return True, "release PR runs the suite"
    if not changes:
        return True, "no changed files listed, failing closed"
    pages: list[Change] = []
    for change in changes:
        touched = [change.path] + ([change.old_path] if change.old_path else [])
        for path in touched:
            if is_input(path, graph):
                return True, f"{path} is an input of the suite"
        if any(is_page(p) for p in touched):
            pages.append(change)
    if pages:
        try:
            extract = extract or _extract()
            for change in pages:
                why = page_effect(change, read, extract)
                if why:
                    return True, why
        except Exception as exc:  # noqa: BLE001 - any doubt runs the suite
            return True, f"cannot compare docs blocks ({exc}), failing closed"
        return False, f"{len(pages)} docs page(s) leave SDK blocks unchanged (CLI shape checked by CI: Check Docs Links)"
    return False, "no changed path is an input of the suite"


def _git(repo: Path, *args: str) -> bytes:
    done = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, check=False)
    if done.returncode != 0:
        raise Unreadable(f"git {' '.join(args)} failed: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout


def parse_name_status(raw: bytes) -> list[Change]:
    """`git diff --name-status -z -M` output."""
    parts = raw.decode("utf-8").split("\0")
    if parts and parts[-1] == "":
        parts.pop()
    changes, i = [], 0
    while i < len(parts):
        status = parts[i][:1]
        if status in ("R", "C"):
            changes.append(Change(status, parts[i + 2], parts[i + 1]))
            i += 3
        else:
            changes.append(Change(status, parts[i + 1]))
            i += 2
    return changes


def git_changes(repo: Path, base: str, head: str) -> list[Change]:
    return parse_name_status(_git(repo, "diff", "--name-status", "-z", "-M", base, head))


def git_reader(repo: Path, base: str, head: str) -> Reader:
    def read(side: str, path: str) -> Optional[str]:
        try:
            return _git(repo, "show", f"{base if side == 'base' else head}:{path}").decode("utf-8")
        except (Unreadable, UnicodeDecodeError):
            return None

    return read


def main(argv: Sequence[str]) -> int:
    import argparse

    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n")[0])
    ap.add_argument("--repo", type=Path, default=Path.cwd())
    ap.add_argument("--base", default="HEAD^1", help="default: the merge commit's first parent")
    ap.add_argument("--head", default="HEAD")
    args = ap.parse_args(argv)
    event = os.environ.get("EVENT", "pull_request")
    head_ref = os.environ.get("HEAD_REF", "")
    try:
        if event != "pull_request":
            run, why = True, f"{event} runs the suite"
        else:
            try:
                graph = ci_graph.load(args.repo)
            except Exception:  # noqa: BLE001 - no graph, no narrowing: the old, wider filter
                graph = None
            run, why = decide(
                git_changes(args.repo, args.base, args.head),
                git_reader(args.repo, args.base, args.head),
                event,
                head_ref,
                graph=graph,
            )
    except Exception as exc:  # noqa: BLE001 - any doubt runs the suite
        run, why = True, f"cannot list the changed files ({exc}), failing closed"
    out = {"run": str(run).lower(), "reason": why}
    for key, value in out.items():
        print(f"{key}={value}")
    target = os.environ.get("GITHUB_OUTPUT")
    if target:
        with open(target, "a", encoding="utf-8") as fh:
            fh.writelines(f"{k}={v}\n" for k, v in out.items())
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
