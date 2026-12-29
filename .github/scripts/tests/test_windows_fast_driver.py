# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Exercise the PR artifact boundary without a Windows runner or live Actions API."""

import hashlib
import importlib.util
import io
import json
from pathlib import Path
import zipfile

import pytest
import yaml

GITHUB = Path(__file__).resolve().parents[2]
ACTION = GITHUB / "actions/windows-fast-driver"
HELPER = Path("scripts/ci/lib/windows_fast_driver.py")
SPEC = importlib.util.spec_from_file_location("fast_driver", GITHUB.parent / HELPER)
fast = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(fast)
HEAD, MERGE = "1" * 40, "2" * 40


def test_compatible_pr_jobs_share_the_queue_and_recipe():
    groups = set()
    toolchains = set()
    jobs = {"ci-check-docs": "native-reference", "smoke-cua-driver-live": "windows",
            "e2e-rust-windows": "desktop-driver"}
    for workflow, key in jobs.items():
        wf = yaml.safe_load((GITHUB / "workflows" / f"{workflow}.yml").read_text())
        job = wf["jobs"][key]
        assert job.get("permissions", wf["permissions"]) == {"contents": "read", "actions": "read"}
        lock = job["concurrency"]
        assert set(lock) == {"group", "queue"} and lock["queue"] == "max"
        group, fallback = lock["group"].split(" || ")
        assert "github.run_id" in fallback
        groups.add(" ".join(group[group.index("github.event_name"):].split()))
        call, = [s for s in job["steps"] if s.get("uses") == "./.github/actions/windows-fast-driver"]
        toolchains.add(next(s["uses"] for s in job["steps"] if s.get("uses", "").startswith("dtolnay/")))
        if key == "desktop-driver":
            assert "matrix" not in group
            assert call["if"] == "github.event_name == 'pull_request'"
            assert "windows-fast-driver" not in str(wf["jobs"]["desktop-tests"])
            assert "CUA_E2E_PR_DRIVER" in str(job["steps"])
        if key == "native-reference":
            assert call["if"] in group
            assert str(job["steps"]).count("CUA_DRIVER_BINARY") == 2
    assert groups == {"github.event_name == 'pull_request' && github.event.pull_request.head.repo.id == "
                      "github.event.repository.id && format('windows-fast-driver-{0}-{1}', github.event.pull_request.number, github.sha)"}
    assert len(toolchains) == 1
    prepare, cache, build, share = yaml.safe_load((ACTION / "action.yml").read_text())["runs"]["steps"]
    assert cache["with"] == {"shared-key": "cua-driver-fast", "fast-link": "true", "save-if": "false"}
    assert build["run"] == "cargo build --release --locked -p cua-driver"
    assert build["env"]["CUA_DRIVER_SOURCE_SHA"] == "${{ github.sha }}"
    assert cache["if"] == build["if"] == "steps.prepare.outputs.found != 'true'"
    assert "steps.prepare.outputs.artifact != ''" in share["if"] and build["if"] in share["if"]
    assert share["with"]["retention-days"] == 1 and "overwrite" not in share["with"]
    assert prepare["run"] == f"python {HELPER.as_posix()}"
    assert "runner.environment == 'github-hosted'" in prepare["env"]["HOSTED"]


@pytest.mark.parametrize("change", [
    "match", "api", "missing", "digest", "expired", "foreign", "fork", "head", "merge", "path",
    "trigger", "number", "malformed", "extra", "oversize", "checkout", "compiler", "consumer-fork",
    "self-hosted", "workflow_dispatch", "merge_group", "push",
])
def test_prepare_never_executes_unverified_bytes(tmp_path, monkeypatch, change):
    event = tmp_path / "event"
    out = tmp_path / "outputs"
    pr = dict(number=123, head=dict(repo={"id": 2 if change == "consumer-fork" else 1}, sha=HEAD, ref="feature"),
              base=dict(repo={"id": 1}))
    event.write_text(json.dumps({"pull_request": pr}))
    trigger = change if change in {"workflow_dispatch", "merge_group", "push"} else "pull_request"
    for key, value in dict(GITHUB_WORKSPACE=tmp_path, GITHUB_EVENT_PATH=event, GITHUB_EVENT_NAME=trigger,
                           GITHUB_OUTPUT=out, GITHUB_SHA=MERGE, HOSTED=str(change != "self-hosted").lower()).items():
        monkeypatch.setenv(key, str(value))

    def command(args, **kwargs):
        if args[0] == "git":
            return HEAD if change == "checkout" else MERGE
        assert args == ["rustc", "-vV"]
        return "other" if change == "compiler" else "host: x86_64-pc-windows-msvc\nrelease: 1.97.1"

    monkeypatch.setattr(fast.subprocess, "check_output", command)
    name = f"driver-fast-x64-msvc-default-1.97.1-pr123-{MERGE}"
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        archive.writestr(fast.EXE, b"binary")
        if change == "extra":
            archive.writestr("../unexpected", b"other")
    data = b"bad" if change == "malformed" else buf.getvalue()
    artifact = dict(id=4, name="other" if change == "merge" else name, expired=change == "expired",
                    size_in_bytes=fast.MAX_BYTES + 1 if change == "oversize" else len(data),
                    digest="bad" if change == "digest" else "sha256:" + hashlib.sha256(data).hexdigest(),
                    workflow_run=dict(id=3, repository_id=2 if change == "foreign" else 1,
                                      head_repository_id=2 if change == "fork" else 1,
                                      head_sha=MERGE if change == "head" else HEAD, head_branch="feature"))
    run = dict(event="push" if change == "trigger" else "pull_request", head_sha=HEAD,
               path="other.yml" if change == "path" else ".github/workflows/ci-check-docs.yml",
               head_repository={"id": 1}, pull_requests=[dict(number=42 if change == "number" else 123)])
    calls = []

    def get(path):
        calls.append(path)
        if change == "api":
            raise OSError("unavailable")
        return {f"actions/artifacts?name={name}": json.dumps({"artifacts": [] if change == "missing" else [artifact]}),
                "actions/runs/3": json.dumps(run), "actions/artifacts/4/zip": data}[path]

    monkeypatch.setattr(fast, "api", get)
    if change == "checkout":
        with pytest.raises(SystemExit, match="checkout"):
            fast.main()
        return
    fast.main()
    outputs = dict(line.split("=", 1) for line in out.read_text().splitlines())
    binary = Path(outputs.pop("binary"))
    if change == "match":
        assert binary.read_bytes() == b"binary" and outputs == {"artifact": name, "found": "true"}
    else:
        assert not binary.exists() and "found" not in outputs
    if trigger != "pull_request" or change in {"compiler", "consumer-fork", "self-hosted"}:
        assert not calls and not outputs
    else:
        assert calls and outputs["artifact"] == name
