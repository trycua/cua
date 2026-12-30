"""Pull request lanes do not fail when one download host answers 5xx.

On 8 to 10 Nov 2026 the pull request reruns of `E2E: cua SDK`, the Swift
sample lanes and `CD: Image linux` were almost all one class of failure: a
pinned tool or artifact fetched from a single host with no second source.
GitHub release downloads timed out (actionlint, uv), artifacts were listed
before they were served, and proxy.golang.org 404ed a new Go toolchain. A
rerun passed every time, so each one cost a full workflow of runner time and
a gate round trip.
"""

from __future__ import annotations

import pathlib
import subprocess

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"
ACTIONS = ROOT / ".github/actions"


def test_setup_uv_downloads_from_the_astral_mirror():
    # v8 and later fetch uv from releases.astral.sh and fall back to GitHub
    # Releases; v6 fetched only from GitHub Releases.
    for path in sorted(WORKFLOWS.glob("*.yml")):
        assert "download-from-astral-mirror: false" not in path.read_text(), path.name


def actionlint_steps() -> list[dict]:
    return yaml.safe_load((ACTIONS / "install-actionlint/action.yml").read_text())["runs"]["steps"]


def run_actionlint_install(
    tmp_path: pathlib.Path, curl_ok: bool, cached: bool, gh_ok: bool = True
) -> tuple[subprocess.CompletedProcess, str]:
    """Run the install step with stub curl, gh, tar and go; returns the result and what was called."""
    stubs = tmp_path / "bin"
    stubs.mkdir()
    calls = tmp_path / "calls"
    fake = 'printf "#!/bin/sh\\necho 1.7.12\\n" > "$1/actionlint"; chmod +x "$1/actionlint"'
    for name, body in {
        "curl": f'echo curl >> "{calls}"; exit {0 if curl_ok else 22}',
        "gh": f'echo gh >> "{calls}"; exit {0 if gh_ok else 1}',
        "tar": f'echo tar >> "{calls}"; set -- "$4"; {fake}',
        "go": f'echo "go $*" >> "{calls}"; set -- "$GOBIN"; {fake}',
    }.items():
        (stubs / name).write_text(f"#!/bin/sh\n{body}\n")
        (stubs / name).chmod(0o755)
    temp = tmp_path / "temp"
    (temp / "actionlint-bin").mkdir(parents=True)
    if cached:
        (temp / "actionlint-bin/actionlint").write_text("#!/bin/sh\necho 1.7.12\n")
        (temp / "actionlint-bin/actionlint").chmod(0o755)
    env = {"PATH": f"{stubs}:/usr/bin:/bin", "RUNNER_TEMP": str(temp), "GITHUB_PATH": str(tmp_path / "path"),
           "VERSION": "1.7.12", "GH_TOKEN": "t", "RUNNER_TOOL_CACHE": str(tmp_path / "toolcache")}
    done = subprocess.run(["bash", "-e", "-c", actionlint_steps()[1]["run"]], env=env, capture_output=True, text=True, timeout=20)
    return done, calls.read_text() if calls.exists() else ""


def test_actionlint_install_falls_back_to_gh_when_the_release_download_fails(tmp_path):
    done, calls = run_actionlint_install(tmp_path, curl_ok=False, cached=False)
    assert done.returncode == 0, done.stderr
    assert calls.split() == ["curl", "gh", "tar"]
    assert "falling back to gh release download" in done.stdout


def test_actionlint_install_builds_from_the_go_proxy_when_github_releases_fail(tmp_path):
    # 9 Nov 2026: curl got six 504s from the release CDN; gh reads the same CDN.
    done, calls = run_actionlint_install(tmp_path, curl_ok=False, cached=False, gh_ok=False)
    assert done.returncode == 0, done.stderr
    assert calls.splitlines() == ["curl", "gh", "go install github.com/rhysd/actionlint/cmd/actionlint@v1.7.12"]
    assert (tmp_path / "temp/actionlint-bin/actionlint").exists()
    assert "1.7.12" in done.stdout
    assert (tmp_path / "path").read_text().strip() == str(tmp_path / "temp/actionlint-bin")


def test_actionlint_install_makes_no_network_call_on_a_cache_hit(tmp_path):
    done, calls = run_actionlint_install(tmp_path, curl_ok=False, cached=True)
    assert done.returncode == 0, done.stderr
    assert calls == ""


def test_lanes_retry_an_artifact_another_job_just_uploaded():
    for name in ("e2e-cua-sdk.yml", "cd-image-linux.yml"):
        text = (WORKFLOWS / name).read_text()
        assert "actions/download-artifact@" not in text, name
        assert "uses: ./.github/actions/download-fresh-artifact" in text, name
    steps = yaml.safe_load((ACTIONS / "download-fresh-artifact/action.yml").read_text())["runs"]["steps"]
    first, wait, second = steps
    assert first["continue-on-error"] is True and first["id"] == "first"
    assert wait["if"] == second["if"] == "steps.first.outcome == 'failure'"
    assert first["uses"] == second["uses"] and first["with"] == second["with"]


def test_release_tools_never_download_a_go_toolchain():
    script = (ROOT / "scripts/images/install-release-tools.sh").read_text()
    pick = script.index("cached_go=")
    first_install = script.index("|| go install ")
    assert "GOTOOLCHAIN=local" in script[pick:first_install]
    # The pick comes before the first go command.
    assert pick < script.index("go env GOPATH") < first_install


def test_crane_fallback_checks_the_archive_before_extraction(tmp_path):
    import os

    curl = tmp_path / "curl"
    curl.write_text("""#!/usr/bin/env bash
echo "${!#}" >> "$CALLS"
[[ "${!#}" == https://api.github.com/* ]] || exit 22
while [[ "$1" != -o ]]; do shift; done
echo corrupted > "$2"
""")
    curl.chmod(0o755)
    tar = tmp_path / "tar"
    tar.write_text('#!/bin/sh\necho "unexpected extraction" >> "$CALLS"\nexit 1\n')
    tar.chmod(0o755)
    env = dict(os.environ, PATH=f"{tmp_path}:/usr/bin:/bin", RUNNER_TEMP=str(tmp_path),
               CALLS=str(tmp_path / "calls"), GITHUB_PATH=str(tmp_path / "path"))
    done = subprocess.run([ROOT / "scripts/images/install-crane.sh"], env=env, capture_output=True, text=True)
    assert done.returncode and "FAILED" in done.stdout
    first, second = (tmp_path / "calls").read_text().splitlines()
    assert "/releases/download/v0.20.6/" in first and "/releases/assets/" in second
    assert not (tmp_path / "path").exists()


def test_ci_uses_prebuilt_crane_and_the_wasm_project_pins():
    version = yaml.safe_load((ACTIONS / "wasm-bindgen/action.yml").read_text())["inputs"]["version"]["default"]
    assert f'wasm-bindgen = "={version}"' in (ROOT / "libs/cua/scripts/build-wasm.mjs").read_text()
    assert f'name = "wasm-bindgen"\nversion = "{version}"' in (ROOT / "apps/cua-spaces/core-wasm/Cargo.lock").read_text()
    for workflow, count in [("ci-openkoalabot-example-samples", 1), ("cd-cua-sdk", 1),
                            ("cd-cua-spaces", 2), ("cd-cua-spaces-build", 1)]:
        text = (WORKFLOWS / f"{workflow}.yml").read_text()
        assert text.count("uses: ./.github/actions/wasm-bindgen") == count
        assert "wasm-bindgen-cli" not in text
    for path in [*WORKFLOWS.glob("*.yml"), ROOT / "scripts/images/install-release-tools.sh"]:
        assert "go install github.com/google/go-containerregistry/cmd/crane@" not in path.read_text()
