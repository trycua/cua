"""Run the release workflow's Driver steps against a local remote and fake GitHub."""

from __future__ import annotations

import json
import os
import shutil
import subprocess

import yaml

import cua_driver_release_pr_skip as release
from .test_cua_driver_certification import REPO, ROOT, answers, release_pr, run
from .test_release_attribution import git
from .test_replay_release_branch import write


def test_driver_workflow_replays_only_metadata_and_leaves_a_finished_pin_alone(tmp_path):
    steps = yaml.safe_load((ROOT / ".github/workflows/release-please.yml").read_text())["jobs"]["release-please"]["steps"]
    automatic = next(s for s in steps if s.get("name", "").startswith("Open or update automatic"))
    targeted = next(s for s in steps if s.get("name", "").startswith("Open or update the targeted"))
    select = next(s for s in steps if s.get("id") == "driver-range")
    prepare = next(s for s in steps if s.get("id") == "driver-pr")
    sync = next(s for s in steps if s.get("name", "").startswith("Synchronize generated"))
    assert automatic["env"]["RELEASE_PLEASE_EXCLUDE_PATH"] == "libs/cua-driver"
    assert "inputs.component != 'cua-driver-rs'" in targeted["if"]
    assert "inputs.component == 'cua-driver-rs'" in select["if"]
    assert prepare["env"]["RELEASE_PLEASE_FROM"] == "${{ steps.driver-range.outputs.from }}"
    assert prepare["env"]["RELEASE_PLEASE_TO"] == sync["env"]["DRIVER_PIN"] == "${{ steps.driver-range.outputs.pin }}"
    assert sync["env"]["DRIVER_HEAD"] == "${{ steps.driver-pr.outputs.head }}"

    repo = tmp_path / "repo"
    repo.mkdir()
    git(tmp_path, "init", "--bare", "-q", "remote")
    git(repo, "init", "-q", "-b", "main")
    git(repo, "config", "user.name", "CI")
    git(repo, "config", "user.email", "ci@example.org")
    git(repo, "remote", "add", "origin", str(tmp_path / "remote"))

    def commit(subject):
        git(repo, "add", ".")
        git(repo, "commit", "-qm", subject)
        return git(repo, "rev-parse", "HEAD")

    def manifest(driver, other):
        write(repo, ".release-please-manifest.json", json.dumps({
            "libs/cua-driver": driver, "libs/lume": "1.0.0", "libs/cua": other,
        }, indent=2) + "\n")

    def script(base, name, content):
        write(base, name, "#!/bin/bash\nset -eu\n" + content)
        (base / name).chmod(0o755)

    scripts = repo / ".github/scripts"
    scripts.mkdir(parents=True)
    for tool in ("cua_driver_certification.py", "cua_driver_release_pr_skip.py", "cua_driver_e2e_gate_paths.py",
                 "release_branch_needs_rebase.py", "replay_release_branch.sh", "merge_release_please_manifests.py",
                 "tag_driver_release.py"):
        shutil.copy(ROOT / ".github/scripts" / tool, scripts)
    write(scripts, "validate_release_versions.py", "assert open('libs/cua-driver/rust/Cargo.lock').read().strip() == '1.2.3'")
    # The Node preview tests the real engine's bounded commit iterator. Stand
    # in for its GitHub writes here with a branch cut on the *newer* main.
    script(scripts, "release_please.sh", '''
[[ "$*" == *"--path libs/cua-driver --release-as=1.2.3"* ]]
git push -q origin "engine:refs/heads/$BRANCH"
''')
    script(tmp_path, "cargo", '''
while [[ "$1" != --manifest-path ]]; do shift; done
cp libs/cua-driver/rust/VERSION "$(dirname "$2")/Cargo.lock"
''')
    script(tmp_path, "gh", '''
case "$1 $2" in
  "pr list") echo 42 ;;
  "pr view") jq -c '.view' "$RUNNER_TEMP/api" ;;
  "api graphql") jq -c '.graphql' "$RUNNER_TEMP/api" ;;
  "api repos/"*"/pulls?state=open"*) jq -c '.open // empty' "$RUNNER_TEMP/api" ;;
  "api repos/"*) jq -ce --arg path "$2" '.[$path]' "$RUNNER_TEMP/api" ;;
  *) exit 1 ;;
esac
''')
    write(repo, "release-please-config.json", '{"packages":{"libs/cua-driver":{"component":"cua-driver-rs"}}}')
    write(repo, release.VERSION_FILE, "1.2.2\n")
    locks = [path for path in release.RELEASE_FILES if path.endswith("Cargo.lock")]
    for lock in locks:
        write(repo, lock, "1.2.2\n")
        write(repo, lock.replace(".lock", ".toml"), "")
    manifest("1.2.2", "2.0.0")
    previous = commit("chore(main): release cua-driver-rs 1.2.2")
    git(repo, "tag", "cua-driver-rs-v1.2.2")
    source = "libs/cua-driver/rust/src/main.rs"
    write(repo, source, "certified")
    pin = commit("fix(cua-driver): shipped")
    write(repo, source, "unshipped")
    manifest("1.2.2", "2.1.0")
    main = commit("fix(cua-driver): unshipped")
    git(repo, "push", "-q", "--tags", "origin", "main")
    git(repo, "switch", "-qc", "engine")
    manifest("1.2.3", "2.1.0")
    write(repo, release.VERSION_FILE, "1.2.3\n")
    raw = commit("chore(main): release cua-driver-rs 1.2.3")
    git(repo, "switch", "-q", "--detach", main)
    branch = release.RELEASE_BRANCH
    pr = release_pr()
    files = [{"filename": path} for path in git(repo, "diff", "--name-only", main, raw).splitlines()]
    pr["head"]["sha"] = raw
    pr["changed_files"] = len(files)
    data = {
        **answers(run(pin)),
        "view": {"headRefName": branch, "headRepositoryOwner": {"login": REPO.split("/")[0]},
                 "files": [{"path": release.VERSION_FILE}]},
        f"repos/{REPO}/pulls/42": pr,
        f"repos/{REPO}/pulls/42/files?per_page=100&page=1": files,
    }

    def execute(step, **overrides):
        (tmp_path / "api").write_text(json.dumps(data))
        output = tmp_path / "output"
        output.write_text("")
        env = dict(os.environ, GITHUB_REPOSITORY=REPO, GITHUB_REF="refs/heads/main", GITHUB_SHA=main,
                   RUNNER_TEMP=str(tmp_path), GITHUB_OUTPUT=str(output), BRANCH=branch, RELEASE_AS="1.2.3",
                   GH_TOKEN="fake", PATH=str(tmp_path) + os.pathsep + os.environ["PATH"], **overrides)
        result = subprocess.run(["bash", "-ec", step["run"]], cwd=repo, capture_output=True, text=True, env=env)
        assert result.returncode == 0, result.stdout + result.stderr
        return dict(line.split("=", 1) for line in output.read_text().splitlines())

    assert execute(select) == {"from": previous, "pin": pin}
    assert execute(prepare, RELEASE_PLEASE_FROM=previous, RELEASE_PLEASE_TO=pin, PREVIOUS_HEAD="") == {"head": raw}
    execute(sync, DRIVER_PIN=pin, DRIVER_HEAD=raw)
    head = git(repo, "rev-parse", f"origin/{branch}")
    assert release.local_metadata_parent(head, main, cwd=repo) == pin
    assert git(repo, "show", f"{head}:{source}") == "certified"
    assert json.loads(git(repo, "show", f"{head}:.release-please-manifest.json")) == {
        "libs/cua-driver": "1.2.3", "libs/lume": "1.0.0", "libs/cua": "2.0.0",
    }
    for lock in locks:
        assert git(repo, "show", f"{head}:{lock}") == "1.2.3"
    assert git(repo, "rev-parse", "HEAD") == main

    pr["head"]["sha"] = head
    files.extend({"filename": lock} for lock in locks)
    pr["changed_files"] = len(files)
    data["open"] = pr
    data["graphql"] = {"data": {"repository": {"pullRequest": {
        "state": "OPEN", "headRefOid": head, "mergeable": "MERGEABLE", "autoMergeRequest": None,
        "isInMergeQueue": False,
    }}}}
    assert execute(select) == {}
    execute(sync, DRIVER_PIN="", DRIVER_HEAD="")
    assert git(repo, "rev-parse", f"origin/{branch}") == head

    # An adjacent edit to the shared manifest conflicts with the existing
    # release. Once that change is certified it can repair even a queued PR.
    git(repo, "switch", "-q", "main")
    target = repo / ".release-please-manifest.json"
    target.write_text(target.read_text().replace('"libs/lume": "1.0.0"', '"libs/lume": "1.1.0"'))
    next_pin = commit("chore(main): release lume 1.1.0")
    git(repo, "push", "-q", "origin", "main")
    data.update(answers(run(next_pin)))
    data["graphql"]["data"]["repository"]["pullRequest"]["isInMergeQueue"] = True
    assert execute(select) == {"from": previous, "pin": next_pin, "previous_head": head}
