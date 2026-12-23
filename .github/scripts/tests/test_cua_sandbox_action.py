"""Regression tests for the cua-sandbox composite action.

Covers:
- `cua-sandbox.sh` resolving the exact standalone `cua-cli-<version>-<platform>.tar.gz`
  names published by `cd-cua-sdk.yml` (plain `linux-x64` / `linux-arm64`, not `-gnu`),
  verifying the SHA-256 against `checksums.txt` before extracting `cua`, and rejecting
  checksum mismatches and unsupported host platforms.
- `action.yml` parsing cleanly and pinning `actions/upload-artifact` to a full
  40-character lowercase commit SHA on v7.x (Node 24) with valid v7 inputs.
"""

from __future__ import annotations

import hashlib
import io
import os
import re
import subprocess
import tarfile
from pathlib import Path

import pytest
import yaml

REPO_ROOT = Path(__file__).resolve().parents[3]
ACTION_DIR = REPO_ROOT / ".github/actions/cua-sandbox"
ACTION_YML = ACTION_DIR / "action.yml"
SCRIPT = ACTION_DIR / "cua-sandbox.sh"
RELEASE_WORKFLOW = REPO_ROOT / ".github/workflows/cd-cua-sdk.yml"

VERSION = "0.33.5"
BASE_URL = f"https://github.com/trycua/cua/releases/download/cua-sdk-v{VERSION}"
FULL_SHA = re.compile(r"[0-9a-f]{40}")
UPLOAD_ARTIFACT_V7_SHA_COMMENT = re.compile(
    r"^\s*-?\s*uses:\s*actions/upload-artifact@(?P<sha>[0-9a-f]{40})\s+#\s*v7(?:\.\d+)*\s*$"
)
UPLOAD_ARTIFACT_V7_INPUTS = {
    "name",
    "path",
    "if-no-files-found",
    "retention-days",
    "compression-level",
    "overwrite",
    "include-hidden-files",
    "archive",
}
UPLOAD_ARTIFACT_V4_SHA = "ea165f8d65b6e75b540449e92b4886f43607fa02"


def _make_cli_archive(dest: Path, version: str) -> str:
    """Build a standalone cua-cli tarball matching cd-cua-sdk.yml's layout."""
    with tarfile.open(dest, "w:gz") as tar:
        cli_bytes = f'#!/bin/sh\necho "cua {version}"\n'.encode()
        info = tarfile.TarInfo("cua")
        info.size = len(cli_bytes)
        info.mode = 0o755
        tar.addfile(info, io.BytesIO(cli_bytes))

        for companion in ("cua-microvm-init", "cua-spacesd-linux-x86_64"):
            payload = b"stub"
            extra = tarfile.TarInfo(companion)
            extra.size = len(payload)
            extra.mode = 0o755
            tar.addfile(extra, io.BytesIO(payload))
    return hashlib.sha256(dest.read_bytes()).hexdigest()


def _install_stubs(tmp_path: Path, os_name: str, arch: str, server_dir: Path) -> tuple[Path, Path]:
    """Create PATH stubs for uname, curl, and sudo; return (bin_dir, curl_log)."""
    stubs = tmp_path / "stubs"
    stubs.mkdir()
    curl_log = tmp_path / "curl.log"

    uname = stubs / "uname"
    uname.write_text(
        "#!/bin/sh\n"
        'case "$1" in\n'
        f"  -s) printf '%s\\n' '{os_name}' ;;\n"
        f"  -m) printf '%s\\n' '{arch}' ;;\n"
        '  *) PATH=/usr/bin:/bin uname "$@" ;;\n'
        "esac\n"
    )
    uname.chmod(0o755)

    curl = stubs / "curl"
    curl.write_text(
        "#!/bin/sh\n"
        "set -eu\n"
        'out=""\n'
        'url=""\n'
        "while [ $# -gt 0 ]; do\n"
        '  case "$1" in\n'
        '    -o) out="$2"; shift ;;\n'
        "    --retry | --retry-delay | --connect-timeout) shift ;;\n"
        "    -*) ;;\n"
        '    *) url="$1" ;;\n'
        "  esac\n"
        "  shift\n"
        "done\n"
        f'printf "%s\\n" "$url" >> "{curl_log}"\n'
        'name="${url##*/}"\n'
        f'prefix="{BASE_URL}/"\n'
        'case "$url" in\n'
        '  "$prefix"*) ;;\n'
        '  *) echo "unexpected url: $url" >&2; exit 22 ;;\n'
        "esac\n"
        f'if [ -f "{server_dir}/$name" ]; then\n'
        f'  cp "{server_dir}/$name" "$out"\n'
        "else\n"
        "  exit 22\n"
        "fi\n"
    )
    curl.chmod(0o755)

    # Never invoke real sudo (e.g. if /dev/kvm exists and is not writable).
    sudo = stubs / "sudo"
    sudo.write_text("#!/bin/sh\nexit 1\n")
    sudo.chmod(0o755)

    return stubs, curl_log


def _run_setup(
    tmp_path: Path, os_name: str, arch: str, server_dir: Path
) -> tuple[subprocess.CompletedProcess, Path, list[str]]:
    stubs, curl_log = _install_stubs(tmp_path, os_name, arch, server_dir)
    state = tmp_path / "state"
    gh_out = tmp_path / "github_output"
    env = {
        **os.environ,
        "PATH": f"{stubs}:{os.environ['PATH']}",
        "CUA_SB_IMAGE": "linux",
        "CUA_SB_ON": "local",
        "CUA_SB_NAME": "test-sb",
        "CUA_SB_STATE": str(state),
        "CUA_SB_CUA_VERSION": VERSION,
        "CUA_BIN": "",
        "GITHUB_OUTPUT": str(gh_out),
    }
    proc = subprocess.run(
        ["bash", str(SCRIPT), "setup"],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    urls = curl_log.read_text().splitlines() if curl_log.exists() else []
    return proc, state, urls


def test_cua_sandbox_script_has_valid_bash_syntax() -> None:
    proc = subprocess.run(["bash", "-n", str(SCRIPT)], capture_output=True, text=True)
    assert proc.returncode == 0, proc.stderr


@pytest.mark.parametrize(
    ("os_name", "arch", "archive_name"),
    [
        ("Linux", "x86_64", f"cua-cli-{VERSION}-linux-x64.tar.gz"),
        ("Linux", "aarch64", f"cua-cli-{VERSION}-linux-arm64.tar.gz"),
        ("Linux", "arm64", f"cua-cli-{VERSION}-linux-arm64.tar.gz"),
        ("Darwin", "arm64", f"cua-cli-{VERSION}-darwin-arm64.tar.gz"),
        ("Darwin", "x86_64", f"cua-cli-{VERSION}-darwin-x64.tar.gz"),
    ],
)
def test_install_cua_resolves_published_archive_names(
    tmp_path: Path, os_name: str, arch: str, archive_name: str
) -> None:
    server = tmp_path / "server"
    server.mkdir()
    digest = _make_cli_archive(server / archive_name, VERSION)
    # Include sibling entries matching real releases to verify exact filename matching.
    (server / "checksums.txt").write_text(
        f"{'0' * 64}  cua-{VERSION}-linux-x64-gnu.tar.gz\n"
        f"{'1' * 64}  {archive_name}.sigstore.json\n"
        f"{digest}  {archive_name}\n"
    )

    proc, state, urls = _run_setup(tmp_path, os_name, arch, server)
    assert proc.returncode == 0, proc.stderr
    assert urls == [f"{BASE_URL}/{archive_name}", f"{BASE_URL}/checksums.txt"]

    installed = state / f"cua-{VERSION}" / "cua"
    assert installed.is_file()
    assert os.access(installed, os.X_OK)
    assert (state / "cua-path").read_text() == str(installed)
    assert (state / "bin" / "cua").is_symlink()
    assert (state / "bin" / "cua").resolve() == installed.resolve()


def test_install_cua_accepts_binary_mode_checksum_entry(tmp_path: Path) -> None:
    server = tmp_path / "server"
    server.mkdir()
    archive_name = f"cua-cli-{VERSION}-linux-x64.tar.gz"
    digest = _make_cli_archive(server / archive_name, VERSION)
    (server / "checksums.txt").write_text(f"{digest} *{archive_name}\n")

    proc, state, _ = _run_setup(tmp_path, "Linux", "x86_64", server)
    assert proc.returncode == 0, proc.stderr
    assert (state / f"cua-{VERSION}" / "cua").is_file()


@pytest.mark.parametrize(
    "checksums_body",
    [
        f"{'f' * 64}  cua-cli-{VERSION}-linux-x64.tar.gz\n",
        f"{'0' * 64}  cua-cli-{VERSION}-linux-x64-gnu.tar.gz\n",
    ],
)
def test_install_cua_rejects_bad_or_missing_checksum_before_extraction(
    tmp_path: Path, checksums_body: str
) -> None:
    server = tmp_path / "server"
    server.mkdir()
    archive_name = f"cua-cli-{VERSION}-linux-x64.tar.gz"
    _make_cli_archive(server / archive_name, VERSION)
    (server / "checksums.txt").write_text(checksums_body)

    proc, state, _ = _run_setup(tmp_path, "Linux", "x86_64", server)
    assert proc.returncode != 0
    assert "checksum mismatch" in proc.stderr
    assert not (state / f"cua-{VERSION}" / "cua").exists()


@pytest.mark.parametrize(
    ("os_name", "arch"),
    [
        ("MINGW64_NT-10.0", "x86_64"),
        ("Linux", "riscv64"),
    ],
)
def test_install_cua_rejects_unsupported_platform(tmp_path: Path, os_name: str, arch: str) -> None:
    server = tmp_path / "server"
    server.mkdir()

    proc, _, urls = _run_setup(tmp_path, os_name, arch, server)
    assert proc.returncode != 0
    assert f"no cua CLI release for {os_name}/{arch}" in proc.stderr
    assert urls == []


def test_release_workflow_publishes_unix_cli_platforms() -> None:
    workflow = yaml.safe_load(RELEASE_WORKFLOW.read_text(encoding="utf-8"))
    steps = workflow["jobs"]["publish"]["steps"]
    attach = next(s["run"] for s in steps if s.get("name") == "Attach artifacts to the release")
    match = re.search(r"for pair in (?P<pairs>(?:[^\n]+\\\n)*[^\n]+);\s*do", attach)
    assert match, "expected standalone CLI pair loop in cd-cua-sdk.yml"
    pairs = match.group("pairs").replace("\\\n", " ").split()
    platforms = {pair.split(":", 1)[1] for pair in pairs}
    assert {"linux-x64", "linux-arm64", "darwin-arm64", "darwin-x64"} <= platforms
    assert "linux-x64-gnu" not in platforms
    assert "linux-arm64-gnu" not in platforms


def test_action_yml_pins_upload_artifact_to_v7_sha() -> None:
    raw = ACTION_YML.read_text(encoding="utf-8")
    action = yaml.safe_load(raw)
    assert action["runs"]["using"] == "composite"

    upload_steps = [
        step
        for step in action["runs"]["steps"]
        if isinstance(step.get("uses"), str) and step["uses"].startswith("actions/upload-artifact@")
    ]
    assert len(upload_steps) == 1
    step = upload_steps[0]
    ref = step["uses"].split("@", 1)[1]
    assert FULL_SHA.fullmatch(ref), f"expected 40-char lowercase SHA, got {ref!r}"
    assert ref != UPLOAD_ARTIFACT_V4_SHA

    matching_lines = [
        line for line in raw.splitlines() if "actions/upload-artifact@" in line
    ]
    assert len(matching_lines) == 1
    assert UPLOAD_ARTIFACT_V7_SHA_COMMENT.match(matching_lines[0]), (
        f"expected full SHA with # v7.x comment, got {matching_lines[0]!r}"
    )

    inputs = step.get("with") or {}
    assert "path" in inputs
    assert set(inputs) <= UPLOAD_ARTIFACT_V7_INPUTS
