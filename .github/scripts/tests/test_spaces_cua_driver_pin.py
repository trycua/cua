"""Offline contract for the Cua Spaces driver pin automation."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / ".github/scripts"))
import spaces_cua_driver_pin as pin  # noqa: E402

PIN_PATH = "apps/cua-spaces-macos/cua-driver.release.json"
CHECKER_PATH = ".github/scripts/spaces_cua_driver_pin.py"
BUMP_PATH = ".github/workflows/release-spaces-bundle-cua-driver.yml"
CHECK_PATH = ".github/workflows/ci-cua-spaces-driver-pin.yml"
BUMP = yaml.safe_load((ROOT / BUMP_PATH).read_text())
CHECK = yaml.safe_load((ROOT / CHECK_PATH).read_text())


def init_repo(root, env):
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=root, env=env, text=True).strip()

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    path = root / PIN_PATH
    path.parent.mkdir(parents=True)
    path.write_text("old pin")
    git("add", PIN_PATH)
    git("commit", "-qm", "base")
    return git


class PinFile(unittest.TestCase):
    def test_pin_is_self_consistent(self):
        p = json.loads(pin.PIN.read_text())
        v = p["version"]
        self.assertEqual(p["tag"], f"cua-driver-rs-v{v}")
        self.assertEqual(p["asset"], f"cua-driver-rs-{v}-darwin-universal-binary.tar.gz")
        self.assertRegex(p["sha256"], r"^[0-9a-f]{64}$")
        self.assertGreater(p["bytes"], 0)

    def test_tags(self):
        self.assertEqual(pin.version_of("cua-driver-rs-v0.44.0"), (0, 44, 0))
        self.assertLess(pin.version_of("cua-driver-rs-v0.9.0"), pin.version_of("cua-driver-rs-v0.10.0"))
        for bad in ("cua-driver-rs-v0.44.0-nightly.20261108.1", "cua-spaces-v0.15.0", "cua-driver-v1.0.0"):
            with self.assertRaises(SystemExit):
                pin.version_of(bad)


class Workflows(unittest.TestCase):
    def on(self, wf):
        return wf.get("on") or wf[True]

    def test_offline_pin_test_always_runs_and_only_prs_filter_the_live_check(self):
        on = self.on(CHECK)
        self.assertIn("schedule", on)
        self.assertIn("workflow_dispatch", on)
        self.assertCountEqual(on["pull_request"]["paths"], [PIN_PATH, CHECKER_PATH, BUMP_PATH, CHECK_PATH])
        job = CHECK["jobs"]["pin-is-current"]
        self.assertNotIn("if", job)
        checkout, offline, scope, live = job["steps"]
        self.assertEqual(checkout["with"]["fetch-depth"], 2)
        self.assertEqual(offline["run"], "python3 .github/scripts/tests/test_spaces_cua_driver_pin.py")
        self.assertNotIn("if", offline)
        self.assertEqual(scope["id"], "scope")
        self.assertEqual(scope["if"], "github.event_name == 'pull_request'")
        self.assertEqual(live["if"], "github.event_name != 'pull_request' || steps.scope.outputs.changed == 'true'")
        self.assertEqual(live["run"], f"python3 -I {CHECKER_PATH} check --grace-hours 24")

    def test_live_pin_check_uses_the_whole_pr_against_its_base(self):
        script = next(step["run"] for step in CHECK["jobs"]["pin-is-current"]["steps"] if step.get("id") == "scope")
        for paths, live in (
            ([BUMP_PATH], False),
            ([CHECK_PATH], False),
            ([BUMP_PATH, CHECK_PATH, "README.md"], False),
            ([PIN_PATH], True),
            ([CHECKER_PATH], True),
            ([PIN_PATH, BUMP_PATH], True),
            ([CHECKER_PATH, CHECK_PATH], True),
        ):
            with self.subTest(paths=paths), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                output = root / "output"
                output.touch()
                env = {"PATH": os.environ["PATH"], "HOME": tmp, "GITHUB_OUTPUT": str(output)}
                git = init_repo(root, env)
                git("checkout", "-qb", "topic")
                for path in paths:
                    (root / path).parent.mkdir(parents=True, exist_ok=True)
                    (root / path).write_text("changed")
                    git("add", path)
                    git("commit", "-qm", path)
                git("checkout", "-q", "main")
                if PIN_PATH not in paths:
                    # A pin change on main while the PR is open is not part of the PR.
                    (root / PIN_PATH).write_text("new pin on main")
                    git("commit", "-qam", "advance main")
                git("merge", "-q", "--no-ff", "-m", "PR merge", "topic")
                subprocess.run(["bash", "-c", script], cwd=root, env=env, check=True)
                self.assertEqual(output.read_text(), "changed=true\n" if live else "")

    def test_bump_triggers(self):
        on = self.on(BUMP)
        self.assertIn("schedule", on)  # GITHUB_TOKEN-made releases do not fire `release`

    def test_bump_does_not_skip_prereleases(self):
        # Every published driver release carries the prerelease flag.
        self.assertNotIn("prerelease", json.dumps(BUMP["jobs"]["bundle"]["if"]))

    def test_bump_uses_app_token_and_queues_automerge(self):
        text = (ROOT / BUMP_PATH).read_text()
        self.assertIn("create-github-app-token", text)
        self.assertIn("gh pr merge --auto --squash", text)
        self.assertIn("gh pr edit", text)  # updates the open PR, never a second one

    def test_only_a_changed_pin_replaces_the_open_pr(self):
        # Exercise the workflow's real Git commands against a local bare remote.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {"PATH": os.environ["PATH"], "HOME": tmp, "GITHUB_REPOSITORY": "test/repo", "VERSION": "1.2.3"}
            git = init_repo(root, env)
            git("init", "-q", "--bare", "remote.git")
            git("remote", "add", "origin", (root / "remote.git").as_uri())
            path = root / PIN_PATH
            branch = "chore/spaces-bundle-cua-driver"
            script = BUMP["jobs"]["bundle"]["steps"][-1]["run"]
            stub = """
gh() {
  case "$1 $2" in
    "api repos/test/repo/pulls?state=open&base=main&head=test:chore/spaces-bundle-cua-driver") echo "$OPEN_PR" ;;
    "pr create") echo create >> calls; echo https://example.com/pull/17 ;;
    "pr edit"|"pr merge") echo "$2" >> calls ;;
    *) exit 1 ;;
  esac
}
"""

            def propose(contents, expected_calls, number="17"):
                git("checkout", "-qf", "main")
                path.write_text(contents)
                (root / "calls").write_text("")
                result = subprocess.run(
                    ["bash", "-e", "-c", stub + script], cwd=root, capture_output=True, text=True,
                    env={**env, "OPEN_PR": number}, timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((root / "calls").read_text().splitlines(), expected_calls)
                if not expected_calls:
                    self.assertEqual(git("rev-parse", "HEAD"), git("rev-parse", "main"))
                return git("--git-dir=remote.git", "rev-parse", branch)

            pin = '{"version":"1.2.3","sha256":"aaa"}'
            head = propose(pin, ["create", "merge"], number="")
            self.assertEqual(propose(pin, []), head)
            (root / "unrelated").write_text("another merge")
            git("add", "unrelated")
            git("commit", "-qm", "advance main", "--only", "unrelated")
            self.assertEqual(propose(pin, []), head)
            # A republished asset can change the pin without changing its version.
            updated = propose(pin.replace("aaa", "bbb"), ["edit", "merge"])
            self.assertNotEqual(updated, head)
            self.assertEqual(git("rev-parse", f"{updated}^"), git("rev-parse", "main"))


if __name__ == "__main__":
    unittest.main()
