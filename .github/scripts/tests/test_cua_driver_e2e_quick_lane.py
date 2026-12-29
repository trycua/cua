"""The Cua Driver gate runs desktop checks on ready PRs and full checks after merge.

Run: python3 .github/scripts/tests/test_cua_driver_e2e_quick_lane.py
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
WF = ROOT / ".github/workflows"
GATE = (WF / "e2e-cua-driver-release-gate.yml").read_text()
CD = (WF / "cd-rust-cua-driver.yml").read_text()


def job(text: str, name: str) -> str:
    m = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z0-9-]+:\n|\Z)", text, re.S | re.M)
    assert m, name
    return m.group(1)


class QuickLane(unittest.TestCase):
    def test_push_needs_a_complete_forward_diff_from_a_real_full_success(self):
        clean = world("push", files=["docs/readme.md"])
        self.assertEqual(run_decide("push", clean)["run"], "false")
        for count in (0, 300):
            partial = world("push", files=[f"docs/{n}.md" for n in range(count)])
            self.assertEqual(run_decide("push", partial)["run"], "true")
        for key in list(clean):
            if "/actions/" in key or "/compare/" in key:
                self.assertEqual(run_decide("push", {**clean, key: None})["run"], "true", key)
        self.assertEqual(run_decide("push", {})["run"], "true")

    def test_release_gate_fallback_still_runs_every_lane_on_the_tag_sha(self):
        for wf in ("e2e-rust-linux.yml", "e2e-rust-windows.yml", "e2e-rust-macos.yml", "e2e-rust-standalone-browsers.yml"):
            self.assertIn(f"uses: ./.github/workflows/{wf}", CD)
        for name in ("e2e-linux", "e2e-windows", "e2e-macos", "e2e-standalone-browsers"):
            if re.search(rf"^  {name}:", CD, re.M):
                body = job(CD, name)
                self.assertNotIn("harness_filter", body)
                self.assertNotIn("quick", body)
                self.assertNotRegex(body, r"lane:\s")



# --- The cua-driver-rs Release Please skip (.github/scripts/cua_driver_release_pr_skip.py) ---

import copy
import datetime as dt
import importlib.util
import json
import os
import subprocess
import tempfile

_SPEC = importlib.util.spec_from_file_location(
    "cua_driver_release_pr_skip", ROOT / ".github/scripts/cua_driver_release_pr_skip.py"
)
skipper = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(skipper)

REPO = "o/r"
PR = 9748
BEFORE = "1" * 40
AFTER = "2" * 40
PR_HEAD = "3" * 40
QUEUE_REF = f"refs/heads/gh-readonly-queue/main/pr-{PR}-{'4' * 40}"
# The files the real cua-driver-rs 0.77.0 release PR changed.
RELEASE = sorted(skipper.RELEASE_FILES)


def release_pr(**over):
    pr = {
        "number": PR,
        "state": "open",
        "draft": False,
        "merged": False,
        "merge_commit_sha": None,
        "user": {"login": "cua-release-bot[bot]"},
        "base": {"ref": "main"},
        "head": {"ref": skipper.RELEASE_BRANCH, "sha": PR_HEAD, "repo": {"full_name": REPO}},
        "labels": [{"name": "autorelease: pending"}],
        "changed_files": len(RELEASE),
    }
    pr.update(over)
    return pr


def merged_pr(**over):
    return release_pr(**{"state": "closed", "merged": True, "merge_commit_sha": AFTER,
                         "labels": [{"name": "autorelease: tagged"}], **over})


def compare(files, commits=1, status="ahead"):
    return {"status": status, "ahead_by": commits, "total_commits": commits,
            "base_commit": {"sha": BEFORE}, "merge_base_commit": {"sha": BEFORE},
            "commits": [{"sha": AFTER}], "behind_by": 0,
            "files": [{"filename": f, "status": "modified"} for f in files]}


def world(event, *, pr=None, files=None, commits=1, pulls=None, broken=()):
    """API answers for one event: path -> JSON body, or an exception for each path in `broken`."""
    files = RELEASE if files is None else files
    responses = {}
    if event == "pull_request":
        responses[f"repos/{REPO}/pulls/{PR}"] = release_pr() if pr is None else pr
        for page in range(1, 5):
            chunk = files[(page - 1) * 100: page * 100]
            responses[f"repos/{REPO}/pulls/{PR}/files?per_page=100&page={page}"] = [{"filename": f} for f in chunk]
    elif event == "merge_group":
        responses[f"repos/{REPO}/pulls/{PR}"] = release_pr() if pr is None else pr
        responses[f"repos/{REPO}/compare/{BEFORE}...{AFTER}"] = compare(files, commits)
    elif event == "push":
        workflow = "e2e-cua-driver-release-gate.yml"
        run = dict(id=100, event="push", head_sha=BEFORE, head_branch="main", run_attempt=1,
                   repository=dict(full_name=REPO), head_repository=dict(full_name=REPO),
                   path=f".github/workflows/{workflow}", created_at=dt.datetime.now(dt.timezone.utc).isoformat(),
                   html_url=f"https://github.com/{REPO}/actions/runs/100", status="completed", conclusion="success")
        result = dict(name="E2E gate / result", run_id=100, run_attempt=1, head_sha=BEFORE, head_branch="main",
                      status="completed", conclusion="success", steps=[
                          dict(name=name, status="completed", conclusion="success")
                          for name in ("Evaluate lanes", "Certify full desktop matrix on main")])
        responses[f"repos/{REPO}/actions/workflows/{workflow}/runs?branch=main&per_page=100"] = {
            "total_count": 1, "workflow_runs": [run]}
        responses[f"repos/{REPO}/actions/runs/100/attempts/1/jobs?per_page=100"] = {"total_count": 1, "jobs": [result]}
        responses[f"repos/{REPO}/actions/runs/100"] = run
        responses[f"repos/{REPO}/pulls/{PR}"] = merged_pr() if pr is None else pr
        responses[f"repos/{REPO}/compare/{BEFORE}...{AFTER}"] = compare(files, commits)
        responses[f"repos/{REPO}/commits/{AFTER}/pulls"] = [{"number": PR}] if pulls is None else pulls
    for path in broken:
        responses[path] = skipper.Refuse(f"HTTP 502 {path}")
    return responses


def env_for(event, **over):
    env = {"EVENT": event, "REPO": REPO, "PR_NUMBER": "", "PR_HEAD_SHA": "", "QUEUE_REF": "",
           "QUEUE_BASE": "", "QUEUE_HEAD": "", "PUSH_BEFORE": "", "PUSH_AFTER": ""}
    if event == "pull_request":
        env.update(PR_NUMBER=str(PR), PR_HEAD_SHA=PR_HEAD)
    elif event == "merge_group":
        env.update(QUEUE_REF=QUEUE_REF, QUEUE_BASE=BEFORE, QUEUE_HEAD=AFTER)
    elif event == "push":
        env.update(PUSH_BEFORE=BEFORE, PUSH_AFTER=AFTER)
    env.update(over)
    return env


def verdict(event, env=None, **kw):
    """`skip` or `run` for one event, as the helper decides it."""
    responses = world(event, **kw)

    def api(path):
        if path not in responses:
            raise skipper.Refuse(f"HTTP 404 {path}")
        body = responses[path]
        if isinstance(body, Exception):
            raise body
        return copy.deepcopy(body)

    try:
        skipper.decide(env_for(event, **(env or {})), api)
    except skipper.Refuse:
        return "run"
    return "skip"


EVENTS = ("pull_request", "merge_group", "push")


def base_pr(event):
    return merged_pr if event == "push" else release_pr


class ReleasePleaseSkip(unittest.TestCase):
    def test_refresh_while_reading_files_cannot_authorize_an_old_head(self):
        for field in ("head", "base", "labels"):
            responses = world("pull_request")
            pr = responses[f"repos/{REPO}/pulls/{PR}"]

            def api(path):
                if "/files?" in path:
                    if field == "labels":
                        pr["labels"].append({"name": "e2e-gate"})
                    else:
                        pr[field]["sha"] = "4" * 40
                return copy.deepcopy(responses[path])

            with self.subTest(field=field), self.assertRaises(skipper.Refuse):
                skipper.decide(env_for("pull_request"), api)

    def test_a_real_cua_driver_rs_release_skips_on_every_event(self):
        for event in EVENTS:
            self.assertEqual(verdict(event), "skip", event)
        # Release Please swaps `pending` for `tagged` right after the merge; the push may see either.
        self.assertEqual(verdict("push", pr=merged_pr(labels=[{"name": "autorelease: pending"}])), "skip")

    def test_allowlist_is_what_release_please_writes_for_cua_driver_rs(self):
        config = json.loads((ROOT / "release-please-config.json").read_text())
        pkg_dir = "libs/cua-driver"
        pkg = config["packages"][pkg_dir]
        self.assertEqual(pkg["component"], "cua-driver-rs")
        expected = {".release-please-manifest.json", f"{pkg_dir}/{pkg['version-file']}",
                    f"{pkg_dir}/{pkg['changelog-path']}"}
        for extra in pkg["extra-files"]:
            path = extra["path"]
            expected.add(path.lstrip("/") if path.startswith("/") else f"{pkg_dir}/{path}")
        # release-please.yml then synchronizes the lockfiles for a driver release.
        rp = (WF / "release-please.yml").read_text()
        block = rp[rp.index('elif [[ "$DRIVER" == "true" ]]; then'):]
        block = block[:block.index("COMMIT_MESSAGE=")]
        add = re.search(r"git add ((?:[^\n]*\\\n)*[^\n]*)", block).group(1).replace("\\\n", " ").split()
        for pattern in add:
            matches = sorted(str(m.relative_to(ROOT)) for m in ROOT.glob(pattern))
            self.assertTrue(matches, pattern)
            expected.update(matches)
        self.assertEqual(set(skipper.RELEASE_FILES), expected)
        self.assertEqual(skipper.RELEASE_BRANCH, f"release-please--branches--main--components--{pkg['component']}")

    def test_any_change_outside_the_release_files_runs(self):
        for extra in ("libs/cua-driver/rust/crates/platform-macos/src/os/text.rs",
                      ".github/workflows/e2e-cua-driver-release-gate.yml",
                      ".github/workflows/cd-rust-cua-driver.yml",
                      ".github/scripts/cua_driver_e2e_gate_paths.py",
                      ".github/scripts/cua_driver_release_pr_skip.py",
                      "libs/cua-driver/rust/crates/cua-perception/VERSION",
                      "scripts/ci/macos/run-rust-e2e.sh"):
            files = RELEASE + [extra]
            for event in EVENTS:
                pr = base_pr(event)(changed_files=len(files))
                self.assertEqual(verdict(event, files=files, pr=pr), "run", (event, extra))

    def test_a_partial_or_unreadable_file_list_runs(self):
        no_version = [f for f in RELEASE if f != skipper.VERSION_FILE]
        # 300 files or more: the list may be cut off, even when every name repeats a release file.
        big = [RELEASE[i % len(RELEASE)] for i in range(300)]
        for event in EVENTS:
            for files in ([], no_version, big, RELEASE + [skipper.VERSION_FILE]):
                pr = base_pr(event)(changed_files=len(files))
                self.assertEqual(verdict(event, files=files, pr=pr), "run", (event, len(files)))
        # A PR whose file pages disagree with its own count.
        self.assertEqual(verdict("pull_request", pr=release_pr(changed_files=len(RELEASE) + 1)), "run")
        self.assertEqual(verdict("pull_request", pr=release_pr(changed_files=None)), "run")

    def test_a_release_filename_cannot_hide_a_moved_source_file(self):
        with self.assertRaises(skipper.Refuse):
            skipper._filenames([{"filename": skipper.VERSION_FILE, "previous_filename":
                                 "libs/cua-driver/rust/crates/platform-windows/src/input.rs"}], "rename")

    def test_api_errors_run(self):
        paths = {
            "pull_request": [f"repos/{REPO}/pulls/{PR}", f"repos/{REPO}/pulls/{PR}/files?per_page=100&page=1"],
            "merge_group": [f"repos/{REPO}/pulls/{PR}", f"repos/{REPO}/compare/{BEFORE}...{AFTER}"],
            "push": [f"repos/{REPO}/pulls/{PR}", f"repos/{REPO}/compare/{BEFORE}...{AFTER}",
                     f"repos/{REPO}/commits/{AFTER}/pulls"],
        }
        for event, broken in paths.items():
            for path in broken:
                self.assertEqual(verdict(event, broken=[path]), "run", (event, path))

    def test_provenance_must_be_the_release_bots_exact_cua_driver_rs_branch(self):
        def head(ref=skipper.RELEASE_BRANCH, repo={"full_name": REPO}):
            return {"head": {"ref": ref, "sha": PR_HEAD, "repo": repo}}

        bad = {
            "wrong author": {"user": {"login": "someone"}},
            "lookalike bot": {"user": {"login": "cua-release-bot"}},
            "base not main": {"base": {"ref": "release/1.x"}},
            "draft": {"draft": True},
            "draft unknown": {"draft": None},
            "fork head": head(repo={"full_name": "fork/r"}),
            "null head repo": head(repo=None),
            "empty head repo": head(repo={"full_name": ""}),
            "cua-perception branch": head(ref="release-please--branches--main--components--cua-perception"),
            "lookalike suffix": head(ref="release-please--branches--main--fake"),
            "extended branch": head(ref=skipper.RELEASE_BRANCH + "-x"),
            "e2e-gate label": {"labels": [{"name": "autorelease: pending"}, {"name": "e2e-gate"}]},
            "e2e-gate label first": {"labels": [{"name": "e2e-gate"}, {"name": "autorelease: pending"}]},
            "no autorelease label": {"labels": []},
            "unreadable labels": {"labels": None},
        }
        for name, over in bad.items():
            for event in EVENTS:
                self.assertEqual(verdict(event, pr=base_pr(event)(**over)), "run", (event, name))
        # Before the merge, only `autorelease: pending` qualifies.
        tagged = [{"name": "autorelease: tagged"}]
        self.assertEqual(verdict("pull_request", pr=release_pr(labels=tagged)), "run")
        self.assertEqual(verdict("merge_group", pr=release_pr(labels=tagged)), "run")

    def test_pull_request_identity(self):
        self.assertEqual(verdict("pull_request", pr=release_pr(state="closed")), "run")
        self.assertEqual(verdict("pull_request", pr=release_pr(number=PR + 1)), "run")
        # The PR moved after the event: its files are not the commit being gated.
        self.assertEqual(verdict("pull_request", env={"PR_HEAD_SHA": "5" * 40}), "run")
        self.assertEqual(verdict("pull_request", env={"PR_HEAD_SHA": ""}), "run")
        self.assertEqual(verdict("pull_request", env={"PR_NUMBER": ""}), "run")

    def test_merge_group_identity(self):
        for ref in ("refs/heads/gh-readonly-queue/main/pr-9748",
                    "refs/heads/gh-readonly-queue/release/pr-9748-abc123",
                    "refs/heads/gh-readonly-queue/main/pr-9748-abc123/x",
                    "refs/heads/gh-readonly-queue/main/pr-9748-XYZ",
                    "refs/heads/feature/pr-9748-abc123",
                    "x/refs/heads/gh-readonly-queue/main/pr-9748-abc123",
                    ""):
            self.assertEqual(verdict("merge_group", env={"QUEUE_REF": ref}), "run", ref)
        # A batched queue entry is more than one commit.
        self.assertEqual(verdict("merge_group", commits=2), "run")
        self.assertEqual(verdict("merge_group", pr=release_pr(state="closed")), "run")

    def test_queue_and_push_require_a_complete_comparison_of_the_event_commits(self):
        for change in ({"behind_by": 1}, {"merge_base_commit": {"sha": PR_HEAD}},
                       {"base_commit": {"sha": PR_HEAD}}, {"commits": []},
                       {"commits": [{"sha": PR_HEAD}]}, {"commits": [{"sha": AFTER}] * 2}):
            with self.subTest(change=change), self.assertRaises(skipper.Refuse):
                skipper.compare_one_commit(lambda _: {**compare(RELEASE), **change}, REPO, BEFORE, AFTER)
        for base in (AFTER, BEFORE[:7], BEFORE + "\n"):
            with self.assertRaises(skipper.Refuse):
                skipper.compare_one_commit(lambda _: compare(RELEASE), REPO, base, AFTER)

    def test_push_identity(self):
        self.assertEqual(verdict("push", env={"PUSH_BEFORE": "0" * 40}), "run")
        self.assertEqual(verdict("push", env={"PUSH_BEFORE": ""}), "run")
        self.assertEqual(verdict("push", commits=2), "run")
        self.assertEqual(verdict("push", pulls=[]), "run")
        self.assertEqual(verdict("push", pulls=[{"number": PR}, {"number": PR + 1}]), "run")
        self.assertEqual(verdict("push", pulls=[{"number": str(PR)}]), "run")
        self.assertEqual(verdict("push", pr=merged_pr(merged=False)), "run")
        self.assertEqual(verdict("push", pr=merged_pr(state="open")), "run")
        self.assertEqual(verdict("push", pr=merged_pr(merge_commit_sha="6" * 40)), "run")
        self.assertEqual(verdict("push", pr=merged_pr(base={"ref": "dev"})), "run")
        self.assertEqual(verdict("pull_request", env={"EVENT": "schedule"}), "run")


def decide_step_script() -> str:
    import yaml
    steps = yaml.safe_load(GATE)["jobs"]["decide"]["steps"]
    return next(s for s in steps if s.get("id") == "decide")["run"]


# `gh api [--paginate] [--jq EXPR] PATH`, answered from a JSON map of path -> body (null: HTTP error).
GH_STUB = """#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
assert args[0] == "api", args
args = args[1:]
jq = None
rest = []
while args:
    a = args.pop(0)
    if a == "--paginate":
        continue
    if a == "--jq":
        jq = args.pop(0)
        continue
    rest.append(a)
path = rest[0]
with open(os.environ["GH_STUB_RESPONSES"]) as fh:
    bodies = json.load(fh)
if path.endswith("/files?per_page=100"):
    path += "&page=1"
body = bodies.get(path)
if body is None:
    sys.stderr.write("HTTP 502\\n")
    sys.exit(1)
if jq is None:
    print(json.dumps(body))
elif jq in (".files[] | .filename, (.previous_filename // empty)", ".[] | .filename, (.previous_filename // empty)"):
    for f in body["files"] if jq.startswith(".files") else body:
        print(f["filename"])
        if "previous_filename" in f:
            print(f["previous_filename"])
else:
    sys.exit(f"unsupported jq {jq}")
"""


def run_decide(event, responses, *, cwd=ROOT, script=None, expect_failure=False, **extra):
    """Run the workflow's decide step with a `gh` stub that answers from `responses`."""
    with tempfile.TemporaryDirectory() as d:
        fixtures = Path(d) / "responses.json"
        fixtures.write_text(json.dumps({k: (None if isinstance(v, Exception) else v) for k, v in responses.items()}))
        gh = Path(d) / "gh"
        gh.write_text(GH_STUB, encoding="utf-8")
        gh.chmod(0o755)
        out = Path(d) / "github_output"
        out.touch()
        env = {**os.environ, "PATH": f"{d}:{os.environ['PATH']}", "GITHUB_OUTPUT": str(out),
               "GITHUB_REF_NAME": "main", "GH_STUB_RESPONSES": str(fixtures), "PR_DRAFT": "false",
               "PR_LABELS": "[]", "GITHUB_REPOSITORY": REPO, "GITHUB_RUN_ID": "101",
               "PLATFORM": "all", "DRIVER_GATED": "true", "DRIVER_PROOF": "false", **env_for(event), **extra}
        res = subprocess.run(["bash", "-c", script or decide_step_script()], cwd=cwd, env=env, capture_output=True, text=True)
        if expect_failure:
            assert res.returncode != 0 and not out.read_text(), res
            return res.stderr
        assert res.returncode == 0, res.stderr
        return dict(line.split("=", 1) for line in out.read_text().splitlines())


class MetadataOnlyPR(unittest.TestCase):
    def test_only_verified_metadata_can_skip(self):
        import yaml
        workflow = yaml.safe_load((WF / "ci-driver-release-pr.yml").read_text())
        job = workflow["jobs"]["identify"]
        self.assertIn("github.event_name == 'pull_request'", job["if"])
        self.assertIn(skipper.RELEASE_BRANCH, job["if"])
        self.assertIn("head.repo.full_name == github.repository", job["if"])
        checkout, check = job["steps"]
        self.assertEqual(checkout["with"]["ref"], "${{ github.event.pull_request.base.sha }}")
        self.assertEqual(checkout["with"]["sparse-checkout"], "/.github/scripts/cua_driver_release_pr_skip.py")
        self.assertEqual(check["env"]["PR_HEAD_SHA"], "${{ github.event.pull_request.head.sha }}")
        self.assertEqual(check["env"]["PR_NUMBER"], "${{ github.event.pull_request.number }}")

        def may_skip(responses, **kwargs):
            return run_decide("pull_request", responses, script=check["run"], **kwargs).get("metadata_only") == "true"

        valid = world("pull_request")
        self.assertTrue(may_skip(valid))
        self.assertFalse(may_skip(valid, PR_HEAD_SHA="4" * 40))
        self.assertFalse(may_skip({}))
        with tempfile.TemporaryDirectory() as d:
            self.assertFalse(may_skip(valid, cwd=d))
        for pr in (release_pr(user={"login": "other"}), release_pr(draft=True),
                   release_pr(changed_files=len(RELEASE) + 1), release_pr(labels=[]),
                   release_pr(labels=[{"name": "autorelease: pending"}, {"name": "e2e-gate"}])):
            self.assertFalse(may_skip(world("pull_request", pr=pr)))
        for path in ("docs/content/docs/cua-driver/reference/a.mdx", "scripts/docs-generators/runner.ts",
                     "libs/cua-spacesd/crates/cua-relay/Dockerfile", "tests/e2e/local-runtimes/tests/oci_any.rs",
                     ".github/workflows/ci-driver-release-pr.yml", "libs/cua-driver/rust/crates/cua-driver/src/main.rs"):
            self.assertFalse(may_skip(world("pull_request", files=RELEASE + [path],
                                            pr=release_pr(changed_files=len(RELEASE) + 1))), path)

    def test_only_selected_heavy_pr_work_is_gated(self):
        import yaml
        expected = {
            "ci-check-docs.yml": ["scope", "check-docs-sync"],
            "ci-cua-oci-spacesd.yml": ["static"],
            "ci-platform-linux-portability.yml": ["platform-linux-off-linux"],
            "ci-test-scripts.yml": ["macos-uninstall", "windows-uninstall"],
            "ci-cua-driver-quick.yml": ["focused"],
        }
        call = "./.github/workflows/ci-driver-release-pr.yml"
        self.assertEqual({path.name for path in WF.glob("*.yml") if call in path.read_text()}, set(expected))
        for name, lanes in expected.items():
            jobs = yaml.safe_load((WF / name).read_text())["jobs"]
            self.assertEqual(jobs["driver-release"]["uses"], call)
            for key in lanes:
                self.assertIn("driver-release", jobs[key]["needs"])
                self.assertIn("needs.driver-release.outputs.metadata_only != 'true'", jobs[key]["if"])
                # Ordinary PRs and pushes have a skipped identification job.
                self.assertRegex(jobs[key]["if"], r"!cancelled\(\)|always\(\)")
            if name == "ci-check-docs.yml":
                self.assertIn("needs.scope.result == 'success'", jobs["native-reference"]["if"])
            if name == "ci-cua-oci-spacesd.yml":
                self.assertIn("needs.static.result == 'success'", jobs["containers"]["if"])
            if name == "ci-test-scripts.yml":
                test = jobs["test"]
                self.assertIn("driver-release", test["needs"])
                steps = {step.get("name"): step for step in test["steps"]}
                self.assertIn("metadata_only != 'true'", steps["Run tests"]["if"])
                self.assertIn("metadata_only == 'true'", steps["Check driver release wiring"]["if"])
                self.assertNotIn("if", steps["Preview component release behavior offline"])


class PlatformGate(unittest.TestCase):
    def test_ready_pr_owns_the_desktop_matrix_and_a_label_never_narrows_it(self):
        for platform in ("linux", "windows", "macos", "all", ""):
            expected = platform if platform in ("linux", "windows") else "all"
            with self.subTest(platform=platform):
                out = run_decide("pull_request", {}, PLATFORM=platform, PR_LABELS='["other"]')
                self.assertEqual((out["run"], out["mode"], out["lanes"], out["platform"]),
                                 ("true", "pr", "desktop", expected))
                out = run_decide("pull_request", {}, PLATFORM=platform, PR_LABELS='["other","e2e-gate"]')
                self.assertEqual((out["run"], out["lanes"], out["platform"]), ("true", "expanded", "all"))

    def test_drafts_unrelated_paths_and_proof_only_prs(self):
        for params in ({"PR_DRAFT": "true"}, {"DRIVER_GATED": "false"}):
            self.assertEqual(run_decide("pull_request", {}, **params)["run"], "false")
            quick = run_decide("pull_request", {}, PR_LABELS='["e2e-gate"]', **params)
            self.assertEqual((quick["run"], quick["lanes"], quick["platform"]), ("true", "quick", "all"))
        out = run_decide("pull_request", {}, DRIVER_GATED="false", DRIVER_PROOF="true")
        self.assertEqual((out["run"], out["lanes"], out["platform"]), ("true", "verify", "linux"))
        self.assertEqual(run_decide("pull_request", {}, DRIVER_GATED="")["lanes"], "desktop")
        self.assertEqual(run_decide("pull_request", world("pull_request"))["run"], "false")

    def test_platform_selection_applies_to_queue_fallback_but_never_to_main(self):
        for event in ("merge_group", "push"):
            for platform in ("linux", "windows", "macos"):
                path = f"libs/cua-driver/rust/crates/platform-{platform}/src/input.rs"
                out = run_decide(event, world(event, files=[path]), PLATFORM=platform)
                self.assertEqual(out["run"], "true")
                self.assertEqual(out["platform"], "all" if event == "push" or platform == "macos" else platform)
                self.assertEqual(out["lanes"], "full" if event == "push" else "desktop")

    def test_full_runs_and_rename_fallbacks(self):
        for event in ("schedule", "workflow_dispatch"):
            out = run_decide(event, {})
            self.assertEqual((out["run"], out["lanes"], out["platform"]), ("true", "full", "all"))
        responses = world("push", files=["docs/moved.md"])
        responses[f"repos/{REPO}/compare/{BEFORE}...{AFTER}"]["files"][0]["previous_filename"] = (
            "libs/cua-driver/rust/crates/cua-driver-core/src/input.rs"
        )
        self.assertEqual(run_decide("push", responses)["run"], "true")

    def test_only_an_explicit_trusted_path_decision_skips_unrelated_changes(self):
        # An API list that omits a source path cannot narrow the Git decision.
        responses = world("merge_group", files=["docs/readme.md"])
        for gated in ("", "true", "unknown", "false"):
            out = run_decide("merge_group", responses, DRIVER_GATED=gated)
            self.assertEqual(out["run"], "false" if gated == "false" else "true")
        out = run_decide("merge_group", responses, DRIVER_GATED="false", DRIVER_PROOF="true")
        self.assertEqual((out["run"], out["lanes"], out["platform"]), ("true", "verify", "linux"))

    def test_broadening_windows_keeps_tauri_and_restores_the_linux_proof(self):
        import yaml
        out = run_decide("pull_request", {}, PLATFORM="windows", PR_LABELS='["e2e-gate"]')
        self.assertEqual((out["platform"], out["lanes"]), ("all", "expanded"))
        jobs = yaml.safe_load(GATE)["jobs"]
        self.assertIn("needs.quick.outputs.driver_platform == 'windows' && 'electron,tauri'",
                      jobs["windows"]["with"]["harness_filter"])
        proof = jobs["linux"]["with"]["verify_skill"]
        linux = yaml.safe_load((WF / "e2e-rust-linux.yml").read_text())
        self.assertEqual(set(linux[True]), {"workflow_call", "workflow_dispatch"})
        self.assertNotIn("quick", linux["jobs"])
        self.assertIn("inputs.verify_skill", linux["jobs"]["verify-skill"]["if"])
        self.assertTrue(linux[True]["workflow_call"]["inputs"]["ref"]["required"])
        self.assertEqual(jobs["linux"]["with"]["ref"], "${{ github.sha }}")
        self.assertIn("needs.decide.outputs.lanes == 'quick'", proof)
        self.assertIn("needs.quick.outputs.driver_proof == 'true'", proof)
        self.assertIn("needs.decide.outputs.lanes == 'verify' && 'verify'", jobs["linux"]["with"]["lane"])
        for lane in ("macos", "browsers"):
            self.assertIn("needs.decide.outputs.lanes == 'full'", jobs[lane]["if"])
        self.assertIn("github.event.pull_request.head.repo.full_name == github.repository", jobs["macos-pr"]["if"])
        self.assertIn("needs.decide.outputs.lanes == 'quick' || needs.decide.outputs.lanes == 'expanded'",
                      jobs["macos-pr"]["if"])
        self.assertIn("needs.decide.outputs.lanes == 'desktop' && 'native,capture,installer'",
                      jobs["windows"]["with"]["lane"])

    def test_mac_dispatch_cannot_reuse_a_live_smoke_for_the_same_head(self):
        import yaml
        mac = yaml.safe_load((WF / "e2e-rust-macos.yml").read_text())
        self.assertIn("inputs.mode == 'hosted' && inputs.quick && format('Hosted quick {0}', inputs.source_sha)",
                      mac["run-name"])
        dispatch = yaml.safe_load(GATE)["jobs"]["macos-pr"]["steps"][0]["run"]
        self.assertIn(r'.headSha==\"$HEAD_SHA\" and .displayTitle==\"Hosted quick $HEAD_SHA\"', dispatch)

    def test_deferred_pr_has_a_successful_result_and_no_desktop_jobs(self):
        import yaml
        jobs = yaml.safe_load(GATE)["jobs"]
        for name in ("linux", "windows", "macos", "macos-pr", "browsers"):
            self.assertIn("needs.decide.outputs.run == 'true'", jobs[name]["if"])
        result = jobs["result"]
        self.assertEqual(result["name"], "E2E gate / result")
        self.assertIn("always()", result["if"])
        for decide, expected in (("success", 0), ("failure", 1), ("skipped", 1)):
            env = dict(os.environ, EVENT="pull_request", DECIDE=decide, RUN="false", REASON="no gated paths", GITHUB_STEP_SUMMARY=os.devnull)
            rc = subprocess.run(["bash", "-c", result["steps"][0]["run"]], env=env, capture_output=True).returncode
            self.assertEqual(rc, expected)

    def test_result_rejects_missing_required_lanes_and_unexpected_failures(self):
        import yaml
        script = yaml.safe_load(GATE)["jobs"]["result"]["steps"][0]["run"]
        for event, size, platform, required in (
            ("merge_group", "verify", "linux", ["quick", "linux"]),
            ("merge_group", "desktop", "linux", ["quick", "linux"]),
            ("pull_request", "quick", "all", ["quick", "linux", "windows", "macos-pr"]),
            ("pull_request", "expanded", "all", ["quick", "linux", "windows", "macos-pr"]),
            ("pull_request", "verify", "linux", ["quick", "linux"]),
            ("pull_request", "desktop", "linux", ["quick", "linux"]),
            ("pull_request", "desktop", "windows", ["quick", "windows"]),
            ("pull_request", "desktop", "all", ["quick", "linux", "windows"]),
            ("merge_group", "desktop", "windows", ["quick", "windows"]),
            ("merge_group", "desktop", "all", ["quick", "linux", "windows"]),
            ("push", "full", "all", ["linux", "windows", "macos", "browsers"]),
            ("schedule", "full", "all", ["linux", "windows", "macos", "browsers"]),
            ("workflow_dispatch", "full", "all", ["linux", "windows", "macos", "browsers"]),
        ):
            lanes = {key: {"result": "success" if key in required else "skipped"}
                     for key in ("linux", "windows", "quick", "macos", "macos-pr", "browsers")}
            if size == "full":
                lanes["windows"]["outputs"] = {"windows_browsers": "success"}
                lanes["browsers"]["outputs"] = {"linux_browsers": "success"}

            def check():
                env = dict(os.environ, EVENT=event, LANES_SIZE=size, PLATFORM=platform, SAME_REPO="true",
                           DECIDE="success", RUN="true", LANES=json.dumps(lanes), GITHUB_STEP_SUMMARY=os.devnull)
                return subprocess.run(["bash", "-c", script], env=env, capture_output=True).returncode

            self.assertEqual(check(), 0, (event, platform))
            for lane in required:
                lanes[lane]["result"] = "skipped"
                self.assertNotEqual(check(), 0, (event, platform, lane))
                lanes[lane]["result"] = "success"
            lanes["browsers"]["result"] = "failure"
            self.assertNotEqual(check(), 0)


class ReleasePleaseSkipInTheWorkflow(unittest.TestCase):
    def test_the_decide_step_skips_only_a_real_cua_driver_rs_release(self):
        mode = {"pull_request": "pr", "merge_group": "queue", "push": "post-merge"}
        for event in EVENTS:
            out = run_decide(event, world(event))
            self.assertEqual((out["run"], out["mode"]), ("false", mode[event]), (event, out))
            self.assertIn(f"#{PR}", out["reason"])

    def test_the_decide_step_runs_the_lanes_for_lookalikes(self):
        rs = RELEASE + ["libs/cua-driver/rust/crates/platform-macos/src/os/text.rs"]
        for event in EVENTS:
            pr = base_pr(event)

            def head(ref=skipper.RELEASE_BRANCH, repo={"full_name": REPO}):
                return {"head": {"ref": ref, "sha": PR_HEAD, "repo": repo}}

            cases = {
                "touches a .rs file": world(event, files=rs, pr=pr(changed_files=len(rs))),
                "e2e-gate label": world(event, pr=pr(labels=[{"name": "autorelease: pending"},
                                                            {"name": "e2e-gate"}])),
                "fork": world(event, pr=pr(**head(repo={"full_name": "fork/r"}))),
                "null head repo": world(event, pr=pr(**head(repo=None))),
                "cua-perception": world(event, pr=pr(**head(
                    ref="release-please--branches--main--components--cua-perception"))),
            }
            for name, responses in cases.items():
                # The release files include gated paths (the driver Cargo.toml and Cargo.lock), so
                # once the skip is refused the normal path rule runs the lanes.
                out = run_decide(event, responses)
                self.assertEqual(out["run"], "true", (event, name, out))

    def test_without_the_helper_the_decide_step_runs_the_lanes(self):
        # A checkout without the helper (bootstrap, or a broken base branch) never skips.
        with tempfile.TemporaryDirectory() as d:
            for event in ("merge_group", "push"):
                out = run_decide(event, world(event), cwd=Path(d))
                self.assertEqual(out["run"], "true", event)

    def test_the_workflow_has_no_wildcard_branch_or_tsv_parsing(self):
        decide = job(GATE, "decide")
        self.assertNotIn("release-please--branches--*", decide)
        self.assertNotIn("@tsv", decide)
        self.assertNotIn("IFS=$'\\t'", decide)
        self.assertIn("if reason=$(release_skip); then", decide)
        self.assertIn("cua_driver_certification.py push", decide)
        self.assertIn("github.event.pull_request.base.sha || github.event.merge_group.base_sha || github.sha", decide)


if __name__ == "__main__":
    unittest.main()
