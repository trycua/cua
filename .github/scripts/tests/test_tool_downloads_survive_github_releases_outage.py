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
import re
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
    tmp_path: pathlib.Path, curl_ok: bool, cached: bool, gh_ok: bool = True, digest_ok: bool = True
) -> tuple[subprocess.CompletedProcess, str]:
    """Run the install step with stub curl, gh, sha256sum, tar and go; returns the result and what was called."""
    stubs = tmp_path / "bin"
    stubs.mkdir()
    calls = tmp_path / "calls"
    fake = 'printf "#!/bin/sh\\necho 1.7.12\\n" > "$1/actionlint"; chmod +x "$1/actionlint"'
    for name, body in {
        "curl": f'echo curl >> "{calls}"; exit {0 if curl_ok else 22}',
        "gh": f'echo gh >> "{calls}"; exit {0 if gh_ok else 1}',
        "sha256sum": f'echo "sha256sum $(cat)" >> "{calls}"; exit {0 if digest_ok else 1}',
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
           "VERSION": "1.7.12", "SHA256": "d1ge57", "GH_TOKEN": "t", "RUNNER_TOOL_CACHE": str(tmp_path / "toolcache")}
    done = subprocess.run(["bash", "-e", "-c", actionlint_steps()[1]["run"]], env=env, capture_output=True, text=True, timeout=20)
    return done, calls.read_text() if calls.exists() else ""


def test_actionlint_install_falls_back_to_gh_when_the_release_download_fails(tmp_path):
    done, calls = run_actionlint_install(tmp_path, curl_ok=False, cached=False)
    assert done.returncode == 0, done.stderr
    archive = tmp_path / "temp/actionlint_1.7.12_linux_amd64.tar.gz"
    assert calls.splitlines() == ["curl", "gh", f"sha256sum d1ge57  {archive}", "tar"]
    assert "falling back to gh release download" in done.stdout


def test_actionlint_install_rejects_an_archive_with_another_digest(tmp_path):
    done, calls = run_actionlint_install(tmp_path, curl_ok=True, cached=False, digest_ok=False)
    assert done.returncode != 0
    assert "tar" not in calls.split()
    assert not (tmp_path / "path").exists()


def test_tool_caches_are_keyed_by_the_pinned_digest():
    # A binary cached before its archive was checked must not be restored.
    assert actionlint_steps()[0]["with"]["key"].endswith("-${{ inputs.sha256 }}")
    asset = yaml.safe_load((ACTIONS / "setup-protoc/action.yml").read_text())["runs"]["steps"][0]["run"]
    assert "echo \"key=protoc-${VERSION}-${asset}-${RUNNER_ARCH_NAME}-${sha256}\"" in asset


def run_protoc_step(tmp_path: pathlib.Path, index: int, **env: str) -> subprocess.CompletedProcess:
    step = yaml.safe_load((ACTIONS / "setup-protoc/action.yml").read_text())["runs"]["steps"][index]
    curl = tmp_path / "curl"
    curl.write_text('#!/bin/sh\nwhile [ "$1" != --output ]; do shift; done\necho corrupted > "$2"\n')
    curl.chmod(0o755)
    full = {"PATH": f"{tmp_path}:/usr/bin:/bin", "HOME": str(tmp_path), "VERSION": "29.6",
            "GITHUB_OUTPUT": str(tmp_path / "output"), **env}
    return subprocess.run(["bash", "-e", "-c", step["run"]], env=full, capture_output=True, text=True, timeout=20)


def test_protoc_has_a_digest_for_every_runner_and_only_for_the_pinned_version(tmp_path):
    for name in ("Linux-X64", "Linux-ARM64", "macOS-ARM64", "macOS-X64", "Windows-X64", "Windows-ARM64", "Windows-X86"):
        os_name, arch = name.split("-")
        done = run_protoc_step(tmp_path, 0, RUNNER_OS_NAME=os_name, RUNNER_ARCH_NAME=arch)
        assert done.returncode == 0, name + done.stdout
    done = run_protoc_step(tmp_path, 0, RUNNER_OS_NAME="Linux", RUNNER_ARCH_NAME="X64", VERSION="29.7")
    assert done.returncode == 1 and "No pinned SHA-256" in done.stdout


def test_protoc_rejects_an_archive_with_another_digest(tmp_path):
    target = tmp_path / "protoc"
    done = run_protoc_step(tmp_path, 2, ASSET="protoc-29.6-linux-x86_64.zip", DIR=str(target), SHA256="0" * 64,
                           CACHE_HIT="false")
    assert done.returncode == 1 and "expected " + "0" * 64 in done.stdout
    assert not target.exists()


def test_pypi_upload_tools_are_installed_by_hash():
    for name in ("pypi-promote.yml", "cd-py-sandbox.yml", "py-reusable-publish.yml"):
        text = (WORKFLOWS / name).read_text()
        assert "secrets.PYPI_TOKEN" in text and "--require-hashes" in text, name
        installs = [line for line in text.splitlines() if "pip install" in line and "twine" in line]
        assert not installs, installs


def test_release_workflows_pin_the_python_packages_they_install_from_pypi():
    tool = re.compile(r"(?<![\w./-])(?:pip|build|hatchling|twine|toml)(?![\w./=-])")
    unpinned = []
    for path in [*sorted(WORKFLOWS.glob("cd-*.yml")), WORKFLOWS / "py-reusable-publish.yml"]:
        for number, line in enumerate(path.read_text().splitlines(), 1):
            _, found, packages = line.partition("pip install ")
            if found and not line.lstrip().startswith("#") and tool.search(packages.split("&&")[0]):
                unpinned.append(f"{path.name}:{number}: {line.strip()}")
    assert not unpinned, unpinned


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
