# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Verify desktop coverage for a queued PR. This is never release evidence."""

from __future__ import annotations

import os
import re
import sys

from cua_driver_certification import WORKFLOW, gate_runs, result_steps
from cua_driver_release_pr_skip import QUEUE_REF, Api, Refuse, commit_sha, gh_api


class RunLanes(Exception):
    """The queue must test its own tree, e.g. a batch or a pre-migration PR."""


def queued_pr(api: Api, repo: str, env: dict) -> dict:
    # GitHub's squash queue ref ends in the *base*, not the PR head. The
    # synthetic commit has only one parent and /commits/{sha}/pulls can be
    # empty. Match its tree to the test merge of this base and the live head.
    base, head = commit_sha(env["QUEUE_BASE"]), commit_sha(env["QUEUE_HEAD"])
    match = QUEUE_REF.fullmatch(env["QUEUE_REF"])
    if not match or not match[0].endswith("-" + base):
        raise RunLanes("unrecognized queue ref")
    number = int(match[1])
    pr = api(f"repos/{repo}/pulls/{number}")
    if (pr["number"] != number or pr["state"] != "open" or pr["draft"] is not False
            or pr["base"]["ref"] != "main" or pr["base"]["repo"]["full_name"] != repo):
        raise Refuse("not an open, ready PR into main")
    sha = commit_sha(pr["head"]["sha"])
    if not pr.get("merge_commit_sha"):
        raise RunLanes("PR test merge is unavailable")

    def tree(commit: str, parents: list[str]) -> str:
        obj = api(f"repos/{repo}/git/commits/{commit}")
        if obj["sha"] != commit or [p["sha"] for p in obj["parents"]] != parents:
            raise RunLanes("queue or test merge has different parents")
        return commit_sha(obj["tree"]["sha"])

    if tree(head, [base]) != tree(commit_sha(pr["merge_commit_sha"]), [base, sha]):
        raise RunLanes("queue tree differs from the PR test merge")
    return pr


def verify(api: Api, env: dict, lanes: str, platform: str) -> str:
    if ((lanes, platform) not in {("desktop", "all"), ("desktop", "linux"),
                                 ("desktop", "windows"), ("verify", "linux")}
            or env["DRIVER_PROOF"] not in ("true", "false")):
        raise RunLanes("unknown desktop scope")
    repo = env["REPO"]
    pr = queued_pr(api, repo, env)
    number, head = pr["number"], pr["head"]
    sha = head["sha"]
    runs = gate_runs(api, repo, f"event=pull_request&head_sha={sha}")
    # Unrelated label events skip the entire workflow. Never look past a
    # pending, cancelled or failed run to find a more convenient green one.
    run = next((r for r in runs if (r["status"], r["conclusion"]) != ("completed", "skipped")), None)
    if not run:
        raise Refuse(f"no desktop gate run for #{number} at {sha}")
    if (run["path"] != f".github/workflows/{WORKFLOW}" or run["event"] != "pull_request"
            or run["repository"]["full_name"] != repo or run["head_sha"] != sha
            or run["head_repository"]["full_name"] != head["repo"]["full_name"]
            or run["head_branch"] != head["ref"] or type(run["run_attempt"]) is not int
            or run["run_attempt"] <= 0):
        raise Refuse("untrusted PR gate run")
    url = f"https://github.com/{repo}/actions/runs/{run['id']}"
    if run["status"] != "completed" or run["conclusion"] != "success":
        raise Refuse(f"desktop gate {run['conclusion'] or run['status']} at {url}")

    # A workflow can pass without running any desktops, or with only the
    # draft quick checks. The result records the PR number even for forks
    # where Actions may leave the workflow run's pull_requests array empty.
    steps = result_steps(api, repo, run)
    verdict = [s for s in steps if s["name"] == "Evaluate lanes" or s["name"].startswith("PR #")]
    if not verdict or verdict[0]["name"] != "Evaluate lanes" or any(
        s["status"] != "completed" or s["conclusion"] not in ("success", "skipped") for s in verdict
    ) or verdict[0]["conclusion"] != "success":
        raise Refuse("PR gate did not evaluate successfully")
    if len(verdict) == 1:
        raise RunLanes("PR gate predates desktop coverage records")
    if len(verdict) != 2 or not verdict[1]["name"].startswith("PR #"):
        raise Refuse("ambiguous PR gate coverage")
    if verdict[1]["conclusion"] == "skipped":
        raise RunLanes("PR did not record successful desktop coverage")
    marker = re.fullmatch(
        rf"PR #{number} desktop checks: (desktop|expanded|verify|quick)/(all|linux|windows)/proof=(true|false)",
        verdict[1]["name"],
    )
    if not marker:
        raise Refuse("desktop coverage record does not match this PR")
    size, scope, proof = marker.groups()
    if ((size in ("expanded", "quick") and scope != "all")
            or (size == "verify" and scope != "linux") or (scope == "windows" and proof == "true")):
        raise Refuse("inconsistent PR desktop selection")
    if lanes == "desktop" and (size not in ("desktop", "expanded") or scope not in ("all", platform)):
        raise RunLanes("queue requires additional desktop lanes")
    if (lanes == "verify" or env["DRIVER_PROOF"] == "true") and proof != "true":
        raise RunLanes("queue requires the Linux verification proof")
    current = api(f"repos/{repo}/pulls/{number}")
    if (current["number"] != number or current["head"]["sha"] != sha
            or current["base"]["ref"] != "main" or current["base"]["repo"]["full_name"] != repo
            or current["state"] != "open" or current["draft"] is not False):
        raise Refuse("PR changed during verification")
    return f"PR #{number} at {sha} passed {url} attempt {run['run_attempt']}"


if __name__ == "__main__":
    try:
        print(verify(gh_api, dict(os.environ), *sys.argv[1:]))
    except RunLanes as exc:
        print(f"Testing the queue tree: {exc}", file=sys.stderr)
        sys.exit(2)
    except Exception as exc:
        sys.exit(f"Cannot verify PR desktop checks: {exc}")
