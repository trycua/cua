"""Regression tests for the expensive Nix workflow's ordered path filters."""

import json
from pathlib import Path
import unittest

import yaml


REPO_ROOT = Path(__file__).resolve().parents[3]
WORKFLOW_PATH = REPO_ROOT / ".github/workflows/ci-nix-linux.yml"


def event_paths(workflow: str, event: str) -> list[str]:
    """Read one event's double-quoted paths without YAML 1.1 `on` coercion."""
    lines = workflow.splitlines()
    event_start = lines.index(f"  {event}:")
    event_end = next(
        (
            index
            for index in range(event_start + 1, len(lines))
            if lines[index].startswith("  ")
            and not lines[index].startswith("    ")
        ),
        len(lines),
    )
    paths_start = lines.index("    paths:", event_start, event_end)

    paths: list[str] = []
    for line in lines[paths_start + 1 : event_end]:
        if not line.startswith("      - "):
            if line.strip():
                break
            continue
        paths.append(json.loads(line.removeprefix("      - ")))
    return paths


def pattern_matches(pattern: str, path: str) -> bool:
    """Match the exact and directory-recursive globs used by this workflow."""
    if pattern.endswith("/**"):
        prefix = pattern.removesuffix("/**")
        return path == prefix or path.startswith(f"{prefix}/")
    if "*" in pattern or "?" in pattern:
        raise AssertionError(f"test matcher does not support workflow glob: {pattern}")
    return path == pattern


def path_selected(patterns: list[str], path: str) -> bool:
    """Apply GitHub's ordered positive/negative `paths` semantics to one path."""
    selected = False
    for raw_pattern in patterns:
        excluded = raw_pattern.startswith("!")
        pattern = raw_pattern.removeprefix("!")
        if pattern_matches(pattern, path):
            selected = not excluded
    return selected


class TestCiNixLinuxPaths(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = WORKFLOW_PATH.read_text()
        self.pull_request_paths = event_paths(self.workflow, "pull_request")
        self.push_paths = event_paths(self.workflow, "push")

    def test_only_the_nightly_run_saves_a_trimmed_store(self) -> None:
        workflow = yaml.safe_load(self.workflow)
        self.assertTrue(workflow[True]["schedule"])
        steps = workflow["jobs"]["rust-source"]["steps"]
        cache, = [s["with"] for s in steps if s.get("uses", "").startswith("nix-community/cache-nix-action@")]
        self.assertEqual(cache["save"], "${{ github.event_name == 'schedule' }}")
        self.assertEqual(cache["gc-max-store-size"], "2G")
        self.assertIn(".github/workflows/ci-nix-linux.yml", cache["primary-key"])
        self.assertTrue(cache["primary-key"].startswith(cache["restore-prefixes-first-match"]))

    def workflow_selected(self, changed_paths: tuple[str, ...]) -> bool:
        """Does a main push of these paths run the workflow (the full list)?"""
        return any(path_selected(self.push_paths, path) for path in changed_paths)

    def pull_request_selected(self, changed_paths: tuple[str, ...]) -> bool:
        return any(path_selected(self.pull_request_paths, path) for path in changed_paths)

    def test_pull_requests_run_only_on_nix_paths_and_main_runs_the_full_list(self) -> None:
        # Driver source changes are built on main and nightly, not on every pull request.
        self.assertTrue(set(self.pull_request_paths) < set(self.push_paths))
        for path in ("flake.nix", "flake.lock", "nix/cua-driver/package.nix",
                     "libs/cua-driver/rust/Cargo.lock", ".github/workflows/ci-nix-linux.yml"):
            with self.subTest(path=path):
                self.assertTrue(self.pull_request_selected((path,)))
        for path in ("libs/cua-driver/rust/crates/cua-driver/src/main.rs",
                     "libs/cua-driver/rust/crates/platform-linux/src/lib.rs"):
            with self.subTest(path=path):
                self.assertFalse(self.pull_request_selected((path,)))
                self.assertTrue(self.workflow_selected((path,)))

    def test_production_nix_and_workflow_changes_still_select_the_matrix(self) -> None:
        covered_changes = (
            "libs/cua-driver/rust/crates/cursor-overlay/src/raster.rs",
            "libs/cua-driver/rust/crates/cursor-overlay/assets/Inter.ttf",
            "libs/cua-driver/rust/crates/cua-driver/src/main.rs",
            "nix/cua-driver/package.nix",
            "flake.lock",
            ".github/workflows/ci-nix-linux.yml",
        )

        for path in covered_changes:
            with self.subTest(path=path):
                self.assertTrue(self.workflow_selected((path,)))


if __name__ == "__main__":
    unittest.main()
