"""Workflow shell steps neither run their inputs as code nor hide a failure.

Steps are run as GitHub runs them: a `run:` without `shell:` uses `bash -e`,
which has no pipefail, so `check | tee log` succeeds when `check` fails.
"""

import json
import os
from pathlib import Path
import re
import subprocess

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"
FILES = sorted(WORKFLOWS.glob("*.y*ml")) + sorted((ROOT / ".github/actions").glob("*/action.yml"))


def load(path: Path) -> dict:
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def run_steps():
    """(label, shell or None, script) of every `run:` step."""
    for path in FILES:
        data = load(path)
        top = ((data.get("defaults") or {}).get("run") or {}).get("shell")
        for job_id, job in (data.get("jobs") or {"action": data.get("runs")}).items():
            default = ((job.get("defaults") or {}).get("run") or {}).get("shell") or top
            for step in job.get("steps") or []:
                if "run" in step:
                    label = f"{path.name}:{job_id}:{step.get('name') or step.get('id')}"
                    yield label, step.get("shell") or default, step["run"]


def step(workflow: str, job: str, name: str) -> dict:
    steps = load(WORKFLOWS / workflow)["jobs"][job]["steps"]
    return next(s for s in steps if name in (s.get("name"), s.get("id")))


def execute(found: dict, tmp_path: Path, values: dict | None = None, tools: dict | None = None, **env: str):
    """Run a step with `values` for its expressions and `tools` as fake commands."""
    def fill(text: str) -> str:
        return re.sub(r"\$\{\{\s*(.*?)\s*\}\}", lambda m: (values or {}).get(m[1], ""), text)

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(exist_ok=True)
    for name, body in (tools or {}).items():
        (bin_dir / name).write_text(f"#!/bin/bash\n{body}\n")
        (bin_dir / name).chmod(0o755)
    output = tmp_path / "output"
    output.write_text("")
    flags = ["-e", "-o", "pipefail"] if found.get("shell") == "bash" else ["-e"]
    result = subprocess.run(
        ["bash", "--noprofile", "--norc", *flags, "-c", fill(found["run"])],
        cwd=tmp_path, capture_output=True, text=True, timeout=30,
        env={
            "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}", "HOME": str(tmp_path),
            "RUNNER_TEMP": str(tmp_path), "GITHUB_OUTPUT": str(output),
            "GITHUB_ENV": str(tmp_path / "env"), "GITHUB_STEP_SUMMARY": str(tmp_path / "summary"),
            "GITHUB_REPOSITORY": "trycua/cua",
            **{k: fill(str(v)) for k, v in (found.get("env") or {}).items()}, **env,
        },
    )
    return result, output.read_text()


# --- inputs are data ---

CALLER_TEXT = re.compile(
    r"(?<![\w.])(?:inputs\.[\w-]+|github\.event\.inputs\.[\w-]+|secrets\.\w+"
    r"|github\.(?:ref|ref_name|head_ref|base_ref|actor|triggering_actor)\b"
    r"|github\.event\.(?:pull_request|issue|comment|review|discussion|release|workflow_run|head_commit|commits)"
    r"\.(?:title|body|tag_name|name|message|head_branch|display_title|(?:head|base)\.(?:ref|label))\b)"
)


def pasted(script: str) -> list[str]:
    found = []
    for expression in re.findall(r"\$\{\{(.*?)\}\}", script, re.S):
        found += CALLER_TEXT.findall(expression)
    return found


def test_no_script_pastes_caller_text() -> None:
    """`${{ inputs.x }}` in a script is code by the time the shell reads it.
    Give it to the step as an environment variable."""
    assert pasted('VERSION="${{ inputs.version }}"') and pasted("${{ github.event.pull_request.title }}")
    assert not pasted("${{ github.event.pull_request.number }} ${{ github.sha }} ${{ steps.a.outputs.b }}")
    offenders = {label: pasted(script) for label, _, script in run_steps() if pasted(script)}
    assert offenders == {}, json.dumps(offenders, indent=2)


HOSTILE = "1.2.3$(touch${IFS}owned)"
RESOLVERS = [
    ("cd-rust-cua-driver.yml", job, "RELEASE_REF", "refs/tags/cua-driver-rs-v")
    for job in ("build-linux", "build-windows", "build-macos-universal", "verify-release-artifacts",
                "verify-mcp-client-discovery")
] + [
    ("cd-cua-spaces.yml", job, "RELEASE_REF_NAME", "cua-spaces-v")
    for job in ("build-macos", "build-linux-windows", "electron-web")
]


@pytest.mark.parametrize("workflow,job,variable,prefix", RESOLVERS)
def test_release_version_from_a_tag_cannot_carry_shell(tmp_path, workflow, job, variable, prefix) -> None:
    """Later steps paste the version output into scripts that hold signing keys."""
    subprocess.run(["git", "check-ref-format", f"refs/tags/v{HOSTILE}"], check=True)  # a legal tag name
    found = step(workflow, job, "version")
    values = {"github.event_name": "push"}
    result, output = execute(found, tmp_path, values, **{variable: prefix + HOSTILE})
    assert result.returncode != 0 and "version=" not in output
    for good in ("1.2.3", "0.88.1-nightly.20261229.52449238104", "0.7.2-beta.1"):
        result, output = execute(found, tmp_path, values, **{variable: prefix + good})
        assert result.returncode == 0, result.stderr
        assert f"version={good}\n" in output


@pytest.mark.parametrize("workflow,job,variable,prefix", RESOLVERS)
def test_release_version_input_is_not_run(tmp_path, workflow, job, variable, prefix) -> None:
    values = {"github.event_name": "workflow_dispatch", "inputs.version": HOSTILE,
              "github.event.inputs.version": HOSTILE}
    execute(step(workflow, job, "version"), tmp_path, values, **{variable: "refs/heads/main"})
    assert not (tmp_path / "owned").exists()


def test_publish_version_cannot_set_other_variables(tmp_path) -> None:
    found = step("py-reusable-publish.yml", "build-and-publish", "Set version")
    env_file = tmp_path / "env"
    result, _ = execute(found, tmp_path, {"inputs.version": "1.2.3"})
    assert result.returncode == 0 and env_file.read_text() == "VERSION=1.2.3\n"
    env_file.unlink()
    result, _ = execute(found, tmp_path, {"inputs.version": "1.2.3\nBASH_ENV=/tmp/x"})
    assert result.returncode != 0 and not env_file.exists()


@pytest.mark.parametrize("values", [
    {"github.event_name": "workflow_call", "inputs.version": "1.2.3"},
    {"github.event_name": "workflow_dispatch", "inputs.version": "1.2.3",
     "github.event.inputs.version": "1.2.3"},
], ids=["workflow_call", "workflow_dispatch"])
def test_bench_version_resolves_for_workflow_call_and_dispatch(tmp_path, values) -> None:
    """workflow_call populates inputs.*, not github.event.inputs.*."""
    found = step("cd-py-bench.yml", "prepare", "Determine version")
    result, output = execute(found, tmp_path, values)
    assert result.returncode == 0, result.stdout + result.stderr
    assert "version=1.2.3\n" in output


# --- failures stay visible ---

def without_heredocs(script: str) -> str:
    return re.sub(r"<<-?\s*'?(\w+)'?.*?\n.*?^\s*\1$", "", script, flags=re.S | re.M)


def hides_failure(shell: str | None, script: str) -> bool:
    if shell or re.search(r"\bset -\w*o pipefail|PIPESTATUS", script):
        return False  # `shell: bash` is `bash -eo pipefail`
    lines = without_heredocs(script).replace("\\\n", " ").splitlines()
    return any(re.search(r"\|\s*tee\b", line) and not re.match(r"\s*(echo|printf|cat)\b", line) for line in lines)


def test_no_step_hides_a_failed_command_behind_tee() -> None:
    assert hides_failure(None, "check \\\n  --all | tee log") and not hides_failure("bash", "check | tee log")
    assert [label for label, shell, script in run_steps() if hides_failure(shell, script)] == []


@pytest.mark.parametrize("workflow,job,name,tool", [
    ("nightly-fork-batch.yml", "bench", "Compare with the baseline", "python3"),
    ("clawhub-cua-driver.yml", "publish", "Publish @${{ inputs.owner }}/driver", "npx"),
    ("e2e-cua-sdk.yml", "changes", "scope", "python3"),
    ("nightly-component-plan.yml", "plan", "Fetch published release inventory", "gh"),
])
def test_a_failed_command_fails_its_step(tmp_path, workflow, job, name, tool) -> None:
    found = step(workflow, job, name)
    for status in (0, 1):
        result, _ = execute(found, tmp_path, tools={tool: f"echo '[]'; exit {status}"})
        assert result.returncode == status, result.stderr


def test_a_failed_runtime_push_fails_its_step(tmp_path) -> None:
    push = tmp_path / "libs/images/runtime-gvisor/push.sh"
    push.parent.mkdir(parents=True)
    found = step("cd-image-runtime-gvisor.yml", "publish", "Push")
    login = {"crane": "cat >/dev/null", "oras": "cat >/dev/null"}
    for status in (0, 1):
        push.write_text(f"#!/bin/sh\necho pushed\nexit {status}\n")
        push.chmod(0o755)
        result, _ = execute(found, tmp_path, tools=login, TAG="runtime-gvisor-v1", GITHUB_ACTOR="a")
        assert result.returncode == status, result.stderr


@pytest.mark.parametrize("resolve,smoke,ok", [
    ("success", "success", True), ("skipped", "skipped", True),
    ("success", "failure", False), ("success", "cancelled", False),
    ("cancelled", "skipped", False), ("failure", "skipped", False),
])
def test_distro_summary_reports_what_the_distros_did(tmp_path, resolve, smoke, ok) -> None:
    values = {"needs.resolve-version.result": resolve, "needs.distro-smoke.result": smoke}
    found = step("ci-distro-compat-cua-driver.yml", "distro-compat-summary", "Check results")
    assert (execute(found, tmp_path, values)[0].returncode == 0) is ok


def test_a_failing_distro_is_a_failing_job() -> None:
    # `continue-on-error` on a job makes needs.<job>.result "success" when it failed.
    jobs = load(WORKFLOWS / "ci-distro-compat-cua-driver.yml")["jobs"]
    assert "continue-on-error" not in jobs["distro-smoke"]


def test_distro_check_finds_a_driver_release_beyond_the_first_page(tmp_path) -> None:
    found = step("ci-distro-compat-cua-driver.yml", "resolve-version", "pick")
    page_1 = json.dumps([{"tag_name": "cua-spaces-v1.0.0", "draft": False}] * 30)
    page_2 = json.dumps([{"tag_name": f"cua-driver-rs-v{v}", "draft": False} for v in ("0.88.0", "0.87.0")])
    gh = f"""
filter=
while [ $# -gt 0 ]; do [ "$1" = --jq ] && filter="$2"; [ "$1" = --paginate ] && all=1; shift; done
echo '{page_1}' | jq -r "$filter"
[ -z "$all" ] || echo '{page_2}' | jq -r "$filter"
"""
    result, output = execute(found, tmp_path, tools={"gh": gh}, GITHUB_EVENT_NAME="push")
    assert result.returncode == 0, result.stderr
    assert "version=0.88.0\n" in output

    result, output = execute(found, tmp_path, tools={"gh": "exit 1"}, GITHUB_EVENT_NAME="push")
    assert result.returncode != 0 and "version=none" not in output, "an API error is not 'no release'"


@pytest.mark.parametrize("quick,test,sandbox,ok", [
    ("success", "success", "success", True), ("skipped", "success", "success", True),
    ("success", "skipped", "skipped", True), ("success", "failure", "success", False),
    ("success", "cancelled", "success", False), ("failure", "skipped", "skipped", False),
])
def test_python_summary_is_green_only_when_the_tests_are(tmp_path, quick, test, sandbox, ok) -> None:
    results = {"quick": quick, "test": test, "cua-sandbox": sandbox}
    values = {f"needs.{k}.result": v for k, v in results.items()}
    values["toJSON(needs)"] = json.dumps({k: {"result": v, "outputs": {}} for k, v in results.items()})
    found = step("ci-test-python.yml", "summary", "Check test results")
    assert (execute(found, tmp_path, values)[0].returncode == 0) is ok


def test_docker_publish_never_tags_an_image_that_lost_a_platform() -> None:
    jobs = load(WORKFLOWS / "docker-reusable-publish.yml")["jobs"]
    assert [s["name"] for s in jobs["build-and-push"]["steps"] if s.get("continue-on-error")] == []
    manifest = jobs["publish-manifest-list"]
    assert manifest["needs"] == ["build-and-push"]
    assert not re.search(r"failure\(\)|always\(\)|cancelled\(\)", manifest["if"])


def test_bump_stops_when_it_cannot_tell_the_new_version(tmp_path) -> None:
    """With no version the tag checked was "lumier-v", which never exists."""
    package = tmp_path / "libs/lumier"
    package.mkdir(parents=True)
    (package / ".bumpversion.cfg").write_text("tag_name = lumier-v{new_version}\n")
    found = step("release-bump-version.yml", "bump-version", "Reject an existing release tag")
    values = {"inputs.bump_type": "patch", "steps.package.outputs.directory": "libs/lumier"}
    for bump, status in (("echo new_version=1.2.4", 0), ("exit 1", 1)):
        result, _ = execute(found, tmp_path, values, tools={"bump2version": bump, "git": "exit 1"})
        assert result.returncode == status, result.stdout + result.stderr


# --- path filters ---

def path_regex(pattern: str) -> re.Pattern:
    out, i = "", 0
    while i < len(pattern):
        for glob, regex in (("**/", "(?:.*/)?"), ("**", ".*"), ("*", "[^/]*")):
            if pattern.startswith(glob, i):
                out, i = out + regex, i + len(glob)
                break
        else:
            out += pattern[i] if pattern[i] in "[]?+" else re.escape(pattern[i])
            i += 1
    return re.compile(out)


def test_every_path_filter_matches_a_file() -> None:
    """A filter for code that moved matches nothing, and the check stops running
    without a word. When this fails, point the filter at the new place."""
    tracked = subprocess.run(
        ["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout.split("\0")
    dead = []
    for path in sorted(WORKFLOWS.glob("*.y*ml")):
        on = load(path).get(True)
        for event, options in (on.items() if isinstance(on, dict) else ()):
            for key in ("paths", "paths-ignore"):
                for pattern in (options or {}).get(key, []) if isinstance(options, dict) else []:
                    regex = path_regex(pattern.removeprefix("!"))
                    if not any(regex.fullmatch(name) for name in tracked):
                        dead.append(f"{path.name}:{event}:{pattern}")
    assert dead == []
