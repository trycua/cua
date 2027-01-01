#!/usr/bin/env python3
"""Auto-merge release-please pull requests, and alert when one sits green (CUA-3559).

Enable squash auto-merge behind the required checks. Only cua-driver-rs waits
for the daily 16:00 UTC window or a release-ready label, and for full desktop
certification on main. Other components are eligible immediately. To stop a
release, add release-hold (or hold). This script disables auto-merge and
ci-gate fails while either label is present.

    release_pr_automerge.py --repo trycua/cua                # all open release PRs
    release_pr_automerge.py --repo trycua/cua --pr 123       # one PR (pull_request)
    release_pr_automerge.py --repo trycua/cua --alert        # also alert on stale green PRs
    release_pr_automerge.py --repo trycua/cua --guard .github/scripts/release_please_tag_guard.cjs

--guard checks each PR body with the pinned release-please engine before auto-merge is
switched on (NODE_PATH must hold release-please@17.3.0). Release Please tags from the
merged body; text above the version heading makes it tag every component (#6350, 15 stray
v0.20.0 releases). A body that fails is repaired when the fix is only moving the heading
back to the top; otherwise auto-merge is switched off and the run fails.

Other components wait for stale release branches to catch up with main. Driver
commits after the certified parent are intentionally left for the next release.

--alert posts one ReleasePRStuck alert to Alertmanager (same path as
workflow_alerts.py) for each release PR that has been eligible and green for more
than --stale-hours (6) and is still open and not on hold. The alert expires in
an hour unless the next sweep refreshes it, so it clears itself once the PR merges.
Needs the `gh` CLI with GH_TOKEN set. Standard library only.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import workflow_alerts  # noqa: E402
import cua_driver_certification as certification  # noqa: E402
import cua_driver_release_pr_skip as release  # noqa: E402
from cua_driver_release_pr_skip import RELEASE_BRANCH as DRIVER_BRANCH  # noqa: E402
from release_branch_needs_rebase import SHARED_PATHS as RELEASE_SHARED_PATHS  # noqa: E402

BRANCH_PREFIX = "release-please--branches--"
DRIVER_HOUR_UTC = 16
READY_LABEL = "release-ready"
# `release-hold` is the documented label; `hold` is the older name and still works.
# Keep this list in step with the label check in ci-gate.yml.
HOLD_LABELS = release.HOLD_LABELS
GATE_CHECK = "ci-gate"
ALERTNAME = "ReleasePRStuck"


class BadReleaseBody(Exception):
    pass


def is_release_pr(pr: dict, repo: str) -> bool:
    owner = repo.split("/")[0]
    head_owner = (pr.get("headRepositoryOwner") or {}).get("login")
    return str(pr.get("headRefName", "")).startswith(BRANCH_PREFIX) and head_owner == owner and not pr.get("isDraft")


def on_hold(pr: dict) -> bool:
    return any(label.get("name") in HOLD_LABELS for label in pr.get("labels", []))


def parse_time(text: str) -> dt.datetime:
    return dt.datetime.fromisoformat(text.replace("Z", "+00:00"))


def waits_for_window(pr: dict) -> bool:
    return pr["headRefName"] == DRIVER_BRANCH and not any(
        label.get("name") == READY_LABEL for label in pr.get("labels", [])
    )


def eligible_request_time(pr: dict) -> dt.datetime | None:
    """A daily request stays valid even if checks or the queue run past 17:00."""
    enabled = (pr.get("autoMergeRequest") or {}).get("enabledAt")
    if not isinstance(enabled, str):
        return None
    try:
        when = parse_time(enabled)
        if when.tzinfo is None:
            return None
        when = when.astimezone(dt.timezone.utc)
    except (ValueError, OverflowError):
        return None
    return when if when.hour == DRIVER_HOUR_UTC or not waits_for_window(pr) else None


def eligible_since(pr: dict, green: dt.datetime) -> dt.datetime:
    """Don't charge the intentional wait for the first window to ReleasePRStuck."""
    if pr["headRefName"] != DRIVER_BRANCH:
        return green
    armed = eligible_request_time(pr)
    if armed:
        return max(green, armed)
    if not waits_for_window(pr):
        return green
    green = green.astimezone(dt.timezone.utc)
    window = green.replace(hour=DRIVER_HOUR_UTC, minute=0, second=0, microsecond=0)
    if green.hour > DRIVER_HOUR_UTC:
        window += dt.timedelta(days=1)
    return max(green, window)


def gate_green_since(check_runs: list[dict]) -> dt.datetime | None:
    """When the latest ci-gate run on the head commit went green, or None if it is not green."""
    gates = [run for run in check_runs if run.get("name") == GATE_CHECK and run.get("completed_at")]
    if not gates:
        return None
    latest = max(gates, key=lambda run: run["completed_at"])
    return parse_time(latest["completed_at"]) if latest.get("conclusion") == "success" else None


def build_alert(pr: dict, repo: str, green_since: dt.datetime, now: dt.datetime, stale_hours: float) -> dict:
    hours = (now - green_since).total_seconds() / 3600
    url = "https://github.com/%s/pull/%s" % (repo, pr["number"])
    return {
        "labels": {
            "alertname": ALERTNAME,
            "source": "github-actions",
            "severity": "warning",
            "environment": "release",
            "repo": repo,
            "pr": str(pr["number"]),
        },
        "annotations": {
            "summary": "Release PR #%s has been green for %.0f h without merging in %s" % (pr["number"], hours, repo),
            "description": "%s (%s) passed ci-gate more than %g h ago and is still open and not on hold. "
            "Check that auto-merge is on and which required check is missing." % (pr.get("title", ""), url, stale_hours),
            "pr_url": url,
        },
        "startsAt": workflow_alerts.iso(green_since + dt.timedelta(hours=stale_hours)),
        "endsAt": workflow_alerts.iso(now + dt.timedelta(hours=1)),
    }


def gh(*args: str, gate: bool = False) -> str:
    # Only the workflow token needs Actions access. Keep using the release
    # App for merges so that they trigger Release Please.
    env = dict(os.environ, GH_TOKEN=os.environ["GATE_TOKEN"]) if gate and os.getenv("GATE_TOKEN") else None
    done = subprocess.run(["gh", *args], capture_output=True, text=True, env=env, timeout=30 if gate else None)
    if done.returncode != 0:
        if gate and args[0] == "api" and "HTTP 404" in done.stderr:
            raise release.NotFound(f"GitHub API could not find {args[1]}")
        raise SystemExit("gh %s failed: %s" % (" ".join(args[:3]), done.stderr.strip()))
    return done.stdout


def body_guard(pr: dict, repo: str, guard: str) -> str | None:
    """None when the PR body tags only its own component; otherwise why not.

    Repairs the body in place when moving the version heading to the top is enough.
    """
    n = str(pr["number"])
    view = gh("pr", "view", n, "--repo", repo, "--json", "number,title,headRefName,body,mergeCommit")
    with tempfile.TemporaryDirectory() as tmp:
        src = os.path.join(tmp, "pr.json")
        with open(src, "w") as fh:
            fh.write(view)
        if subprocess.run(["node", guard, "check", src], capture_output=True).returncode == 0:
            return None
        fixed = subprocess.run(["node", guard, "repair", src], capture_output=True, text=True)
        if fixed.returncode != 0:
            return "#%s: body would tag other components and cannot be repaired" % n
        out = os.path.join(tmp, "body.md")
        with open(out, "w") as fh:
            fh.write(fixed.stdout)
        gh("pr", "edit", n, "--repo", repo, "--body-file", out)
        print("#%s: moved the version heading back to the top of the body" % n)
    return None


FIELDS = "number,title,headRefName,headRepositoryOwner,isDraft,labels,autoMergeRequest,headRefOid,mergeable"


def open_release_prs(repo: str, only: int | None) -> list[dict]:
    if only is not None:
        pr = json.loads(gh("pr", "view", str(only), "--repo", repo, "--json", FIELDS + ",state"))
        # Release Please also labels the merged PR when it tags the release.
        if pr["headRefName"] == DRIVER_BRANCH and pr["state"] != "OPEN":
            return []
        prs = [pr]
    else:
        prs = json.loads(gh("pr", "list", "--repo", repo, "--state", "open", "--base", "main", "--limit", "100", "--json", FIELDS))
        # A driver PR can wait a day while newer PRs push it off the first page.
        if len(prs) == 100 and not any(pr["headRefName"] == DRIVER_BRANCH and is_release_pr(pr, repo) for pr in prs):
            prs.extend(json.loads(gh("pr", "list", "--repo", repo, "--state", "open", "--base", "main",
                                     "--head", DRIVER_BRANCH, "--json", FIELDS)))
    return [pr for pr in prs if is_release_pr(pr, repo)]


def driver_certification(pr: dict, repo: str, now: dt.datetime) -> str | None:
    pr_path = f"repos/{repo}/pulls/{pr['number']}"

    def api(path: str) -> object:
        body = json.loads(gh("api", path, gate=True))
        if path == pr_path:
            live = dict(pr, labels=body["labels"])
            if on_hold(live) or waits_for_window(live) != waits_for_window(pr):
                raise release.Refuse("release labels changed during the sweep")
            if body.get("mergeable") is False:
                raise release.Refuse("driver release conflicts with main")
        return body

    head = release.commit_sha(pr["headRefOid"])
    release.decide(dict(EVENT="pull_request", REPO=repo, PR_NUMBER=str(pr["number"]),
                        PR_HEAD_SHA=head), api)
    main = certification.main_head(api, repo)
    parent = certification.pinned_parent(api, repo, head, main)
    evidence = certification.find(api, repo, parent, now)
    if not evidence:
        # An expired PR needs a refresh. Don't start another matrix when a
        # usable pin already exists or a newer gate is pending or failed.
        if certification.newest_certified(api, repo, main, now) or (
            parent != main and certification.find(api, repo, main, now)
        ):
            raise release.Refuse("waiting for Release Please to refresh the certified pin")
    return evidence


def reconcile(pr: dict, repo: str, guard: str | None = None, config: dict | None = None,
              *, now: dt.datetime | None = None) -> str:
    n = str(pr["number"])
    driver = pr["headRefName"] == DRIVER_BRANCH

    def disable() -> None:
        if pr.get("autoMergeRequest"):
            gh("pr", "merge", n, "--repo", repo, "--disable-auto")

    if on_hold(pr):
        disable()
        return f"#{n}: hold label, auto-merge off"
    now = now or dt.datetime.now(dt.timezone.utc)
    try:
        if driver and pr.get("mergeable") == "CONFLICTING":
            raise release.Refuse("driver release conflicts with main")
        reason = staleness(pr, repo, config) if not driver and config is not None else None
        if reason:
            raise release.Refuse(f"stale ({reason}), waiting for Release Please to refresh")
        problem = body_guard(pr, repo, guard) if guard else None
        if problem:
            raise BadReleaseBody(problem)
        if driver:
            if (waits_for_window(pr) and now.astimezone(dt.timezone.utc).hour != DRIVER_HOUR_UTC
                    and not eligible_request_time(pr)):
                raise release.Refuse("until 16:00 UTC or release-ready")
            evidence = driver_certification(pr, repo, now)
    except release.Refuse as exc:
        disable()
        return f"#{n}: auto-merge off ({exc})"
    except (Exception, SystemExit) as exc:
        # A failed API call must also disarm a previously green request.
        if driver or isinstance(exc, BadReleaseBody):
            disable()
        raise
    if driver:
        if not evidence:
            disable()
            gh("workflow", "run", certification.WORKFLOW, "--repo", repo, "--ref", "main", gate=True)
            return f"#{n}: requested full gate on main, auto-merge off until a green sweep"
        print(f"#{n}: {evidence}")
    if pr.get("autoMergeRequest"):
        return "#%s: auto-merge already on" % n
    # Release Please can refresh a waiting driver PR while the guards run.
    match = ("--match-head-commit", pr["headRefOid"]) if driver else ()
    gh("pr", "merge", n, "--repo", repo, "--auto", "--squash", *match)
    return "#%s: auto-merge (squash) enabled" % n


def relevant_paths(config: dict, branch: str) -> tuple[list[str], list[str]]:
    """(component paths, paths Release Please ignores) for a release branch."""
    component = branch[len(BRANCH_PREFIX) :].split("components--", 1)[-1]
    paths: list[str] = []
    excluded: list[str] = []
    for path, package in config.get("packages", {}).items():
        if package.get("component") == component:
            paths.extend([path, *package.get("additional-paths", [])])
            excluded.extend(package.get("exclude-paths", []))
    return paths, excluded


def _under(file: str, prefixes: list[str]) -> bool:
    return any(file == p or file.startswith(p.rstrip("/") + "/") for p in prefixes)


def stale_files(files: list[str], paths: list[str], excluded: list[str]) -> list[str]:
    """Files that landed on main after the release branch was built and that change its release."""
    watched = [*paths, *RELEASE_SHARED_PATHS]
    return [f for f in files if _under(f, watched) and not _under(f, excluded)]


def staleness(pr: dict, repo: str, config: dict) -> str | None:
    """Why the PR body may miss merged work, or None when it is current.

    Release Please runs once per main push, but GitHub keeps only one pending run, so
    a burst of pushes drops runs. A release PR merged before the surviving run finishes
    ships a changelog without the dropped PR, and the attribution preflight then fails
    the release (cua-driver-rs 0.41.5, #6834 merged 13 s after #6766).
    """
    paths, excluded = relevant_paths(config, pr["headRefName"])
    if not paths:
        return None
    compare = json.loads(gh("api", "repos/%s/compare/%s...main" % (repo, pr["headRefOid"])))
    entries = compare["files"]
    if compare["ahead_by"] and not entries:
        return "cannot verify the files changed on main"
    if len(entries) >= release.MAX_FILES:
        return "main moved by 300+ files since the branch was built"
    files = [f["filename"] for f in entries]
    files.extend(f["previous_filename"] for f in entries if f.get("previous_filename"))
    hit = stale_files(files, paths, excluded)
    if hit:
        return "main changed %d relevant file(s) after the branch was built, e.g. %s" % (len(hit), hit[0])
    return None


def stale_alerts(prs: list[dict], repo: str, stale_hours: float, now: dt.datetime) -> list[dict]:
    alerts = []
    for pr in prs:
        if on_hold(pr):
            continue
        path = "repos/%s/commits/%s/check-runs?check_name=%s&per_page=100" % (repo, pr["headRefOid"], GATE_CHECK)
        green = gate_green_since(json.loads(gh("api", path))["check_runs"])
        if green is not None:
            since = eligible_since(pr, green)
            if now - since > dt.timedelta(hours=stale_hours):
                alerts.append(build_alert(pr, repo, since, now, stale_hours))
    return alerts


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--repo", required=True)
    ap.add_argument("--pr", type=int)
    ap.add_argument("--alert", action="store_true", help="post ReleasePRStuck alerts for stale green release PRs")
    ap.add_argument("--guard", help="release_please_tag_guard.cjs: check each body before enabling auto-merge")
    ap.add_argument("--config", default="release-please-config.json", help="skip auto-merge while main has newer relevant commits")
    ap.add_argument("--stale-hours", type=float, default=6.0)
    ap.add_argument("--dry-run", action="store_true", help="print the alerts instead of posting them")
    args = ap.parse_args(argv)
    now = dt.datetime.now(dt.timezone.utc)
    prs = open_release_prs(args.repo, args.pr)
    failed = False
    config = None
    if os.path.exists(args.config):
        with open(args.config, encoding="utf-8") as fh:
            config = json.load(fh)
    for pr in prs:
        try:
            print(reconcile(pr, args.repo, args.guard, config, now=now))
        except BadReleaseBody as bad:
            print("::error::%s. Keep the version heading (## [x.y.z](...)) first after '---'; put added notes below it." % bad)
            failed = True
    if not prs:
        print("no open release PRs")
    if args.alert:
        alerts = stale_alerts(prs, args.repo, args.stale_hours, now)
        for alert in alerts:
            print("ALERT " + alert["annotations"]["summary"])
        if not args.dry_run:
            workflow_alerts.post(alerts, workflow_alerts.ALERTMANAGER_URL)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
