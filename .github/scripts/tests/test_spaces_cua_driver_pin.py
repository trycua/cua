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

BUMP = yaml.safe_load((ROOT / ".github/workflows/release-spaces-bundle-cua-driver.yml").read_text())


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

    def test_bump_triggers(self):
        on = self.on(BUMP)
        self.assertIn("schedule", on)  # GITHUB_TOKEN-made releases do not fire `release`

    def test_bump_does_not_skip_prereleases(self):
        # Every published driver release carries the prerelease flag.
        self.assertNotIn("prerelease", json.dumps(BUMP["jobs"]["bundle"]["if"]))

    def test_bump_uses_app_token_and_queues_automerge(self):
        text = (ROOT / ".github/workflows/release-spaces-bundle-cua-driver.yml").read_text()
        self.assertIn("create-github-app-token", text)
        self.assertIn("gh pr merge --auto --squash", text)
        self.assertIn("gh pr edit", text)  # updates the open PR, never a second one

    def test_only_a_changed_pin_replaces_the_open_pr(self):
        # Exercise the workflow's real Git commands against a local bare remote.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {"PATH": os.environ["PATH"], "HOME": tmp, "GITHUB_REPOSITORY": "test/repo", "VERSION": "1.2.3"}

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, env=env, text=True).strip()

            git("init", "-q", "-b", "main")
            git("init", "-q", "--bare", "remote.git")
            git("remote", "add", "origin", (root / "remote.git").as_uri())
            git("config", "user.name", "Test")
            git("config", "user.email", "test@example.com")
            path = root / "apps/cua-spaces-macos/cua-driver.release.json"
            path.parent.mkdir(parents=True)
            path.write_text("old pin")
            git("add", str(path))
            git("commit", "-qm", "base")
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
