"""Jobs that use the release App run from main or a release tag."""

import os
from pathlib import Path
import shutil
import subprocess

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"
MAIN = "github.ref == 'refs/heads/main'"
DOCS = "cd-cua-driver-docs.yml"
REFERENCE = "docs/content/docs/cua-driver/reference"
SPECS = "scripts/docs-generators/cli-specs"
SPEC_FILES = ["cua-driver.json"] + [f"cua-driver-mcp-{p}.json" for p in ("macos", "linux", "windows")]

# Jobs whose manual runs are validated by another job, or never reach the App:
# (workflow, job) -> text that must stay in the workflow.
VALIDATED = {
    ("cd-cua-spaces.yml", "request-staging-smoke"): '"$WORKFLOW_REF" == "refs/heads/main"',
    ("cd-cua-spaces.yml", "site-follows-release"): '"$WORKFLOW_REF" == "refs/heads/main"',
    ("cd-rust-cua-driver.yml", "advance-installer-version"): '"$WORKFLOW_REF" == "refs/heads/main"',
    ("ci-cua-spaces-macos.yml", "core"): "AUTOFIX: ${{ github.event_name == 'pull_request' &&",
    ("ci-cua-spaces-macos.yml", "bindings"): "AUTOFIX: ${{ github.event_name == 'pull_request' &&",
}


def load(name):
    return yaml.load((WORKFLOWS / name).read_text(), Loader=yaml.BaseLoader)


def app_jobs():
    for path in sorted(WORKFLOWS.glob("*.y*ml")):
        workflow = load(path.name)
        if not {"workflow_dispatch", "workflow_call"} & set(workflow["on"]):
            continue
        for name, job in workflow["jobs"].items():
            if "secrets.RELEASE_APP_PRIVATE_KEY" in str(job):
                yield path.name, name, job


@pytest.mark.parametrize("workflow,name,job", [pytest.param(*j, id=f"{j[0]}:{j[1]}") for j in app_jobs()])
def test_app_jobs_are_limited_to_release_refs(workflow, name, job):
    if (workflow, name) in VALIDATED:
        assert VALIDATED[workflow, name] in (WORKFLOWS / workflow).read_text()
    else:
        assert MAIN in job.get("if", "")


def test_docs_generation_is_read_only_and_publishing_uses_main():
    workflow = load(DOCS)
    assert workflow["permissions"] == {"contents": "read"}
    jobs = workflow["jobs"]
    for name, job in jobs.items():
        assert job.get("permissions", {"contents": "read"}) == {"contents": "read"}, name
        assert name == "publish" or "secrets." not in str(job), name
    publish = jobs["publish"]
    assert publish["environment"] == "cua-driver-release-signing"
    steps = publish["steps"]
    checkout = next(s for s in steps if s.get("uses", "").startswith("actions/checkout@"))
    assert checkout["with"] == {"ref": "main", "persist-credentials": "false"}
    token = next(i for i, s in enumerate(steps) if s.get("id") == "app-token")
    assert token > next(i for i, s in enumerate(steps) if s.get("id") == "commit")
    granted = {k: v for k, v in steps[token]["with"].items() if k.startswith("permission-")}
    assert granted == {"permission-contents": "write", "permission-pull-requests": "write"}


def test_bench_catalog_runs_apart_from_the_image_build():
    jobs = load("cd-bench-images.yml")["jobs"]
    assert [n for n, j in jobs.items() if "RELEASE_APP_PRIVATE_KEY" in str(j)] == ["catalog"]
    checkouts = [s for s in jobs["catalog"]["steps"] if s.get("uses", "").startswith("actions/checkout@")]
    assert [s["with"]["ref"] for s in checkouts] == ["main"]


@pytest.fixture
def repo(tmp_path):
    """A release commit, and a main that moved on after it."""
    env = {
        "PATH": os.environ["PATH"], "HOME": str(tmp_path), "RUNNER_TEMP": str(tmp_path),
        "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
        "GITHUB_REF_NAME": "cua-driver-rs-v1.2.3", "GITHUB_OUTPUT": str(tmp_path / "output"),
        "GENERATED": str(tmp_path / "reference"),
    }
    origin, work = tmp_path / "origin", tmp_path / "work"
    origin.mkdir()

    def git(*args, cwd=origin):
        return subprocess.run(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
            cwd=cwd, env=env, check=True, capture_output=True, text=True,
        ).stdout.strip()

    def write(root, path, text):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_text(text)

    git("init", "-q", "-b", "main")
    git("config", "uploadpack.allowAnySHA1InWant", "true")
    for path in [f"{REFERENCE}/a.mdx", f"{REFERENCE}/gone.mdx", *(f"{SPECS}/{f}" for f in SPEC_FILES)]:
        write(origin, path, "old\n")
    write(origin, "helper.sh", "release\n")
    git("add", "-A")
    git("commit", "-qm", "release")
    env["GITHUB_SHA"] = git("rev-parse", "HEAD")
    for path in (REFERENCE, SPECS):
        shutil.copytree(origin / path, tmp_path / "reference" / path)
    write(origin, "helper.sh", "main\n")
    write(origin, f"{REFERENCE}/newer.mdx", "added on main\n")
    git("add", "-A")
    git("commit", "-qm", "main moved on")
    git("clone", "-q", "--depth=1", origin.as_uri(), str(work), cwd=tmp_path)

    def run():
        script = next(s for s in load(DOCS)["jobs"]["publish"]["steps"] if s.get("id") == "commit")["run"]
        return subprocess.run(["bash", "-e", "-c", script], cwd=work, env=env, capture_output=True, text=True)

    return run, lambda *a: git(*a, cwd=work), tmp_path, origin


def test_the_refresh_lands_on_main_and_keeps_newer_files(repo):
    run, git, tmp, _ = repo
    (tmp / "reference" / REFERENCE / "a.mdx").write_text("new\n")
    (tmp / "reference" / REFERENCE / "gone.mdx").unlink()
    # Files outside the reference are ignored.
    (tmp / "reference/helper.sh").write_text("artifact\n")
    result = run()
    assert result.returncode == 0, result.stderr
    assert (tmp / "output").read_text() == "changed=true\n"
    assert git("rev-parse", "HEAD^") == git("rev-parse", "origin/main")
    assert git("diff", "--name-status", "HEAD^", "HEAD").split() == [
        "M", f"{REFERENCE}/a.mdx", "D", f"{REFERENCE}/gone.mdx"]
    assert (tmp / "work/helper.sh").read_text() == "main\n"


def test_no_change_opens_nothing_and_leaves_main_checked_out(repo):
    run, git, tmp, _ = repo
    result = run()
    assert result.returncode == 0, result.stderr
    assert (tmp / "output").read_text() == "changed=false\n"
    assert git("rev-parse", "HEAD") == git("rev-parse", "origin/main")


def test_only_regular_files_are_accepted(repo):
    run, _, tmp, _ = repo
    (tmp / "reference" / REFERENCE / "link.mdx").symlink_to("a.mdx")
    result = run()
    assert result.returncode == 1
    assert "only regular files" in result.stdout
