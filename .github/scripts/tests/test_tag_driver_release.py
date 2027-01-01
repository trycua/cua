"""Exercise the tagger against a real squash merge and a stateful fake GitHub CLI."""

from __future__ import annotations

import json
import subprocess
import sys

import pytest
import yaml

import cua_driver_release_pr_skip as release
from .test_cua_driver_certification import (
    OTHER, REPO, ROOT, RUNS, TAG, answers, comparison, run,
)
from .test_cua_driver_certification import release_checkout as release_checkout  # shared pytest fixture

SCRIPT = ROOT / ".github/scripts/tag_driver_release.py"
NOTES = "## [1.2.3](https://github.com/example/repo/compare/cua-driver-rs-v1.2.2...cua-driver-rs-v1.2.3)\n\n\n### Fixes\n\n* a fix (#41)"

GH = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
path = pathlib.Path("state.json")
state = json.loads(path.read_text())
args = sys.argv[1:]
repo = "repos/" + os.environ["GITHUB_REPOSITORY"]
pr = state[repo + "/pulls/42"]
tag = state["tag"]
assert os.environ["GH_TOKEN"] == ("gate" if "/actions/" in args[1] or "/compare/" in args[1] else "app")
if args[:2] == ["pr", "list"]:
    assert args[args.index("--head")+1] == pr["head"]["ref"]
    assert args[args.index("--state")+1] == "merged"
    label = args[args.index("--label")+1]
    print(json.dumps([{"number": 42, "headRefName": pr["head"]["ref"]}]
                     if {"name": label} in pr["labels"] else []))
elif args[:2] == ["pr", "edit"]:
    assert args[2] == "42"
    assert args[args.index("--remove-label")+1] == "autorelease: pending"
    assert args[args.index("--add-label")+1] == "autorelease: tagged"
    pr["labels"] = [{"name": "autorelease: tagged"}]
    state["writes"].append("labels")
elif args[:3] == ["api", "--method", "POST"]:
    payload = json.load(sys.stdin)
    if args[3] == repo + "/git/refs":
        assert state["ref"] is None
        assert payload["ref"] == "refs/tags/" + tag
        state["ref"] = {"type": "commit", "sha": payload["sha"]}
        state["writes"].append("tag")
    elif args[3] == repo + "/releases":
        if state.get("fail_draft"):
            sys.exit(1)
        assert not state["releases"]
        payload["author"] = {"login": pr["user"]["login"]}
        state["releases"].append(payload)
        state["writes"].append("draft")
    else:
        sys.exit("Unexpected mutation")
    print(json.dumps(payload))
elif args == ["api", repo + "/git/ref/tags/" + tag]:
    if state["ref"] is None:
        print('{"status":"404","message":"Not Found"}')
        sys.exit(1)
    print(json.dumps({"ref": "refs/tags/" + tag, "object": state["ref"]}))
elif args == ["api", repo + "/releases?per_page=100&page=1"]:
    print(json.dumps(state["releases"]))
else:
    assert args[0] == "api" and len(args) == 2, args
    print(json.dumps(state[args[1]]))
path.write_text(json.dumps(state))
'''


@pytest.fixture
def candidate(checkout):
    workspace, data, env, parent = checkout
    (workspace / "gh").write_text(GH)
    env.update(GITHUB_REF="refs/heads/main", GH_TOKEN="app", GATE_TOKEN="gate")
    data.update(tag=TAG, ref=None, releases=[], writes=[])
    pr = data[f"repos/{REPO}/pulls/42"]
    pr.update(labels=[{"name": release.PENDING}], title="chore(main): release cua-driver-rs 1.2.3",
              body=f"Release Please\n---\n\n\n{NOTES}\n\n---\nFooter")
    return workspace, data, env, parent


def invoke(candidate, *, success=True):
    workspace, data, env, _ = candidate
    path = workspace / "state.json"
    path.write_text(json.dumps(data))
    result = subprocess.run([sys.executable, str(SCRIPT)], env=env, cwd=workspace, capture_output=True,
                            text=True, timeout=20)
    assert (result.returncode == 0) == success, result.stdout + result.stderr
    data.update(json.loads(path.read_text()))
    return result


def test_tag_head_after_merge_and_retry_after_failure_creating_the_draft(candidate):
    _, data, env, parent = candidate
    head = env["CERTIFIED_SHA"]
    pr = data[f"repos/{REPO}/pulls/42"]
    assert pr["merge_commit_sha"] != head
    # Newer main is red on code that won't ship in this version.
    later = pr["merge_commit_sha"]
    data.update(answers(run(parent), run(later, number=124, conclusion="failure")))
    data[f"repos/{REPO}/compare/{parent}...{later}"] = comparison(
        "libs/cua-driver/rust/later.rs", base=parent, head=later)
    data["fail_draft"] = True
    invoke(candidate, success=False)
    assert data["ref"] == {"type": "commit", "sha": head}
    assert data["writes"] == ["tag"]
    data["fail_draft"] = False
    invoke(candidate)
    assert data["releases"] == [{
        "tag_name": TAG, "name": TAG, "target_commitish": head, "body": NOTES, "draft": True,
        "author": {"login": release.RELEASE_BOT},
    }]
    assert data["writes"] == ["tag", "draft", "labels"]
    invoke(candidate)
    assert data["writes"] == ["tag", "draft", "labels"]


@pytest.mark.parametrize("draft", [True, False])
def test_failure_after_release_creation_only_needs_relabeling(candidate, draft):
    _, data, env, _ = candidate
    head = env["CERTIFIED_SHA"]
    data["ref"] = {"type": "commit", "sha": head}
    data["releases"] = [{"tag_name": TAG, "target_commitish": head, "draft": draft,
                         "author": {"login": release.RELEASE_BOT}}]
    invoke(candidate)
    assert data["writes"] == ["labels"]


def test_a_newer_failure_on_the_same_inputs_blocks_the_tag(candidate):
    _, data, _, parent = candidate
    data.update(answers(run(parent), run(OTHER, number=124, conclusion="failure")))
    data[f"repos/{REPO}/compare/{parent}...{OTHER}"] = comparison("docs/notes.md", base=parent, head=OTHER)
    assert "full gate failure" in invoke(candidate, success=False).stderr
    assert data["writes"] == []


@pytest.mark.parametrize("problem", [
    "wrong-tag", "annotated", "wrong-draft", "wrong-author", "fork", "not-merged", "draft",
    "title", "body", "leading-heading", "missing-gate", "red", "release-hold", "hold",
])
def test_refuses_before_any_mutation(candidate, problem):
    _, data, env, _ = candidate
    pr = data[f"repos/{REPO}/pulls/42"]
    if problem == "wrong-tag":
        data["ref"] = {"type": "commit", "sha": pr["merge_commit_sha"]}
    elif problem == "annotated":
        data["ref"] = {"type": "tag", "sha": env["CERTIFIED_SHA"]}
    elif problem == "wrong-draft":
        data["releases"] = [{"tag_name": TAG, "target_commitish": OTHER, "draft": True}]
    elif problem == "wrong-author":
        pr["user"]["login"] = "somebody"
    elif problem == "fork":
        pr["head"]["repo"]["full_name"] = "fork/repo"
    elif problem == "not-merged":
        pr["merged"] = False
    elif problem == "draft":
        pr["draft"] = True
    elif problem in ("title", "body"):
        pr[problem] = pr[problem].replace("1.2.3", "1.2.4")
    elif problem == "leading-heading":
        pr["body"] = pr["body"].replace(NOTES, "## Unrelated\n\n" + NOTES)
    elif problem == "missing-gate":
        data[RUNS] = answers()[RUNS]
    elif problem == "red":
        data[RUNS]["workflow_runs"][0]["conclusion"] = "failure"
    else:
        pr["labels"].append({"name": problem})
    result = invoke(candidate, success=False)
    if problem == "wrong-tag":
        assert "already exists" in result.stderr
    assert data["writes"] == []


@pytest.mark.parametrize("checkout", ["two-commits", "merge", "mixed"], indirect=True)
def test_malformed_merged_head_cannot_be_tagged(candidate, checkout):
    invoke(candidate, success=False)
    assert candidate[1]["writes"] == []


def test_app_tagger_precedes_the_pending_body_guard_and_engine():
    config = json.loads((ROOT / "release-please-config.json").read_text())
    assert config["packages"]["libs/cua-driver"]["skip-github-release"] is True
    workflow = yaml.safe_load((ROOT / ".github/workflows/release-please.yml").read_text())
    assert workflow["permissions"]["actions"] == "read"
    steps = workflow["jobs"]["release-please"]["steps"]
    tagger = next(step for step in steps if "tag_driver_release.py" in step.get("run", ""))
    guard = next(step for step in steps if step.get("name", "").startswith("Guard merged release PRs"))
    assert steps.index(tagger) < steps.index(guard)
    assert tagger["env"] == {"GH_TOKEN": "${{ steps.app-token.outputs.token }}", "GATE_TOKEN": "${{ github.token }}"}
