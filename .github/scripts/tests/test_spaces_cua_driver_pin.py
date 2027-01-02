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


def step(job, name):
    found, = [s for s in BUMP["jobs"][job]["steps"] if s.get("name") == name]
    return found


class SignOff(unittest.TestCase):
    """The workflow signs off its own PR: only from main, only what it generated, only after bin/ci passes."""

    def test_only_main_can_sign_off_and_each_job_has_the_least_permissions(self):
        jobs = BUMP["jobs"]
        self.assertEqual(BUMP["permissions"], {"contents": "read"})
        self.assertEqual({name: job["permissions"] for name, job in jobs.items()}, {
            "bundle": {"contents": "read", "statuses": "read"},
            "check": {"contents": "read"},
            "signoff": {"statuses": "write"},
            "recheck": {"actions": "write", "contents": "read", "pull-requests": "read"},
        })
        self.assertEqual(jobs["check"]["if"], "github.ref == 'refs/heads/main' && needs.bundle.outputs.head != ''")
        # No always() or failure(): a failed or skipped check skips them.
        self.assertEqual(jobs["signoff"]["if"], "github.ref == 'refs/heads/main'")
        self.assertEqual(jobs["recheck"]["if"],
                         "github.ref == 'refs/heads/main' && needs.signoff.outputs.posted == 'true'")
        self.assertEqual(jobs["signoff"]["needs"], ["bundle", "check"])
        self.assertEqual(jobs["recheck"]["needs"], ["bundle", "signoff"])
        self.assertNotIn("continue-on-error", json.dumps(jobs))

    def test_the_job_that_writes_the_status_runs_no_repository_code(self):
        self.assertEqual([list(s) for s in BUMP["jobs"]["signoff"]["steps"]], [["name", "id", "env", "run"]])
        for name in ("check", "recheck"):
            checkout = BUMP["jobs"][name]["steps"][0]
            self.assertEqual(checkout["with"]["ref"], "refs/heads/main")
            self.assertIs(checkout["with"]["persist-credentials"], False)
        self.assertNotIn("secrets.", json.dumps([BUMP["jobs"][n] for n in ("check", "signoff", "recheck")]))
        names = [s.get("name") for s in BUMP["jobs"]["check"]["steps"]]
        self.assertEqual(names[1:], ["Check out the commit if it is main plus the generated pin", "bin/ci --quick"])

    def test_the_status_is_posted_only_from_main_on_a_commit_without_one(self):
        script = step("signoff", "Set the status")["run"]
        stub = """
gh() {
  echo "$*" >> "$CALLS"
  case "$*" in
    *"-X POST"*) return "$POST_EXIT" ;;
    *"/commits/$HEAD_SHA/statuses"*) printf '%s' "$STATES"; return "$READ_EXIT" ;;
    *) return 1 ;;
  esac
}
"""
        sha = "a" * 40
        green = {"GITHUB_REF": "refs/heads/main", "HEAD_SHA": sha, "STATES": "", "READ_EXIT": "0", "POST_EXIT": "0"}
        cases = [  # changes, exit code, whether it tries to post, whether it reports posted=true
            ({}, 0, True, True),
            ({"POST_EXIT": "1"}, 1, True, False),
            ({"READ_EXIT": "1"}, 1, False, False),
            *(({"STATES": state}, 0, False, False) for state in ("success", "failure", "error", "pending")),
            *(({"GITHUB_REF": ref}, 1, False, False)
              for ref in ("refs/heads/x", "refs/tags/main", "refs/tags/cua-driver-rs-v1.2.3", "main")),
            *(({"HEAD_SHA": bad}, 1, False, False)
              for bad in ("", "main", "a" * 39, "a" * 41, "A" * 40, sha + "\n", sha + "/../x")),
        ]
        for changes, code, posts, posted in cases:
            with self.subTest(changes), tempfile.TemporaryDirectory() as tmp:
                calls, output = Path(tmp, "calls"), Path(tmp, "output")
                calls.touch()
                output.touch()
                done = subprocess.run(
                    ["bash", "-c", stub + script], capture_output=True, text=True,
                    env={"PATH": os.environ["PATH"], "GITHUB_REPOSITORY": "o/r", "RUN_URL": "u", "CALLS": str(calls),
                         "GITHUB_OUTPUT": str(output), **green, **changes})
                self.assertEqual(done.returncode, code, done.stderr)
                self.assertEqual(f"-X POST repos/o/r/statuses/{sha} " in calls.read_text(), posts)
                self.assertEqual(output.read_text(), "posted=true\n" if posted else "")
        self.assertEqual(BUMP["jobs"]["signoff"]["outputs"], {"posted": "${{ steps.post.outputs.posted }}"})
        self.assertEqual(step("signoff", "Set the status")["id"], "post")

    def test_an_existing_status_is_never_replaced(self):
        script = step("bundle", "Find out whether the head still needs a sign-off")["run"]
        for states, output in (("", "head=abc\n"), ("success", ""), ("failure", ""), ("pending", "")):
            with self.subTest(states=states), tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp, "output")
                out.touch()
                subprocess.run(["bash", "-c", 'gh() { printf "%s" "$STATES"; }\n' + script], check=True,
                               env={"PATH": os.environ["PATH"], "GITHUB_OUTPUT": str(out), "STATES": states,
                                    "GITHUB_REPOSITORY": "o/r", "HEAD_SHA": "abc"}, capture_output=True)
                self.assertEqual(out.read_text(), output)

    def test_a_failed_or_skipped_check_blocks_the_sign_off(self):
        script = step("check", "bin/ci --quick")["run"]
        green = {"clean": True, "failed": [], "skipped": [], "passed": ["image-refs"]}
        cases = [(green, 0, 0), (green, 1, 1)] + [
            ({**green, **change}, 0, 1)
            for change in ({"clean": False}, {"failed": ["x"]}, {"skipped": ["x"]}, {"passed": []}, {"head": "b" * 40})]
        self.assertEqual(step("check", "bin/ci --quick")["env"]["PARENT_SHA"], "${{ steps.verify.outputs.parent }}")
        for state, ci_exit, code in cases:
            with self.subTest(state=state, ci_exit=ci_exit), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                env = {"PATH": os.environ["PATH"], "HOME": tmp}
                git = init_repo(root, env)
                last_run = root / ".git/bin-ci/last-run.json"
                last_run.parent.mkdir(exist_ok=True)
                last_run.write_text(json.dumps({"head": git("rev-parse", "HEAD"), **state}))
                done = subprocess.run(["bash", "-c", f'python3() {{ echo "$*" > args; return {ci_exit}; }}\n' + script],
                                      cwd=root, env={**env, "PARENT_SHA": "c" * 40}, capture_output=True)
                self.assertEqual((root / "args").read_text(), f"bin/ci --quick --no-install --base {'c' * 40}\n")
                self.assertEqual(done.returncode, code, done.stderr)

    def test_only_main_plus_the_generated_pin_is_checked_out(self):
        script = step("check", "Check out the commit if it is main plus the generated pin")["run"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {"PATH": os.environ["PATH"], "HOME": tmp}
            git = init_repo(root, env)
            git("init", "-q", "--bare", "remote.git")
            git("--git-dir=remote.git", "config", "uploadpack.allowAnySHA1InWant", "true")
            git("remote", "add", "origin", (root / "remote.git").as_uri())
            (root / "README.md").write_text("second commit")
            git("add", "README.md")
            git("commit", "-qm", "second")
            # A commit on main's side history: it was never main's tip.
            git("checkout", "-qb", "side", "HEAD^")
            (root / "side").write_text("x")
            git("add", "side")
            git("commit", "-qm", "side")
            side = git("rev-parse", "HEAD")
            git("checkout", "-q", "main")
            git("merge", "-q", "--no-ff", "-m", "merge side", "side")
            git("push", "-q", "origin", "main")
            git("fetch", "-q", "origin")

            def commit(files, mode=None):
                for name, text in files.items():
                    (root / name).parent.mkdir(parents=True, exist_ok=True)
                    (root / name).write_text(text)
                    git("add", name)
                if mode:
                    git("update-index", f"--chmod={mode}", PIN_PATH)
                git("commit", "-qm", "x")
                return git("rev-parse", "HEAD")

            def head(build):
                git("checkout", "-qf", "--detach", "origin/main")
                sha = build()
                git("push", "-qf", "origin", f"{sha}:refs/heads/bot")
                git("checkout", "-qf", "main")
                return sha

            def merge():
                left = commit({PIN_PATH: "new pin"})
                git("checkout", "-qf", "--detach", "origin/main")
                commit({"other": "x"})
                git("merge", "-q", "-m", "m", left)
                return git("rev-parse", "HEAD")

            def on_top():
                commit({"bin/ci": "evil"})
                return commit({PIN_PATH: "new pin"})

            def on_side():
                git("checkout", "-qf", "--detach", side)
                return commit({PIN_PATH: "new pin"})

            good = head(lambda: commit({PIN_PATH: "new pin"}))
            blob = git("rev-parse", f"{good}:{PIN_PATH}")
            bad = {
                "another pin": head(lambda: commit({PIN_PATH: "evil pin"})),
                "another file": head(lambda: commit({PIN_PATH: "new pin", "bin/ci": "evil"})),
                "an executable pin": head(lambda: commit({PIN_PATH: "new pin"}, mode="+x")),
                "a parent off main": head(on_top),
                "a parent main only merged": head(on_side),
                "a merge": head(merge),
                "main itself": git("rev-parse", "main"),
                "no commit": "",
            }

            output = root / "output"

            def run(sha, pin_blob=blob):
                git("checkout", "-qf", "main")
                output.write_text("")
                done = subprocess.run(["bash", "-c", script], cwd=root, capture_output=True, text=True,
                                      env={**env, "HEAD_SHA": sha, "PIN_BLOB": pin_blob, "GITHUB_OUTPUT": str(output)})
                return done, git("rev-parse", "HEAD")

            done, at = run(good)
            self.assertEqual((done.returncode, at), (0, good), done.stderr)
            self.assertEqual(output.read_text(), f"parent={git('rev-parse', 'main')}\n")
            self.assertNotEqual(run(good, "")[0].returncode, 0)
            for why, sha in bad.items():
                with self.subTest(why):
                    done, at = run(sha)
                    self.assertEqual((done.returncode, at), (1, git("rev-parse", "main")))
                    self.assertIn("Not signing off", done.stdout)
                    self.assertEqual(output.read_text(), "")
            # Tags that shadow main's short names on the remote, pointing at the attacker's parent.
            evil = git("rev-parse", bad["a parent off main"] + "^")
            for tag in ("origin/main", "main"):
                git("push", "-q", "origin", f"{evil}:refs/tags/{tag}")
            self.assertEqual(run(bad["a parent off main"])[0].returncode, 1)
            self.assertEqual(git("for-each-ref", "refs/tags"), "")
            self.assertEqual(run(good)[0].returncode, 0)
            # A checkout that did bring tags is refused, even for a good commit.
            git("tag", "origin/main", evil)
            done, _ = run(good)
            self.assertEqual(done.returncode, 1)
            self.assertIn("has tags", done.stdout)

    def test_the_check_never_fetches_tags_or_uses_a_short_main(self):
        checkout = BUMP["jobs"]["check"]["steps"][0]["with"]
        self.assertEqual(checkout["fetch-depth"], 1)  # 0 fetches every tag
        self.assertNotIn("fetch-tags", checkout)
        for job in ("check", "signoff", "recheck"):
            for found in BUMP["jobs"][job]["steps"]:
                script = found.get("run", "")
                self.assertNotRegex(script, r"(?<!refs/remotes/)origin/main")
                for line in script.splitlines():
                    if "git fetch" in line:
                        self.assertIn("--no-tags", line)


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
            script = step("bundle", "Open or update the single bump PR")["run"]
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
                (root / "output").write_text("")
                result = subprocess.run(
                    ["bash", "-e", "-c", stub + script], cwd=root, capture_output=True, text=True,
                    env={**env, "OPEN_PR": number, "GITHUB_OUTPUT": str(root / "output")}, timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((root / "calls").read_text().splitlines(), expected_calls)
                if not expected_calls:
                    self.assertEqual(git("rev-parse", "HEAD"), git("rev-parse", "main"))
                head = git("--git-dir=remote.git", "rev-parse", branch)
                # The sign-off jobs get the exact commit and pin, also when the PR was already up to date.
                outputs = dict(line.split("=", 1) for line in (root / "output").read_text().splitlines())
                self.assertEqual(outputs, {"head": head, "pin": git("rev-parse", f"{head}:{PIN_PATH}")})
                return head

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
