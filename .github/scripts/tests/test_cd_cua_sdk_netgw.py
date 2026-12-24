"""Contract tests ensuring `cua-netgw` is built, signed, and packaged in `CD: cua SDK`.

Regression guard for trycua/cua#7904: release archives and wheels previously
omitted `cua-netgw` / `cua-netgw.exe`, causing networked VZ microVMs, Lume VMs,
and macOS/Windows QEMU VMs to fail at start with a missing-gateway error.
"""

from __future__ import annotations

import importlib.util
import os
import re
import subprocess
import sys
import tarfile
import types
import zipfile
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
CD_WORKFLOW = ROOT / ".github/workflows/cd-cua-sdk.yml"
CI_WORKFLOW = ROOT / ".github/workflows/ci-cua-sdk.yml"
BUILD_WHEEL = ROOT / "libs/cua/python/build_wheel.py"
CLI_MODULE = ROOT / "libs/cua/python/src/cua/_cli.py"
BUILD_NPM = ROOT / "libs/cua/scripts/build-npm-packages.mjs"
INSTALL_SH = ROOT / "scripts/install/install.sh"
INSTALL_PS1 = ROOT / "scripts/install/install.ps1"

SETUP_GO_PIN = "actions/setup-go@d35c59abb061a4a6fb18e82ac0862c26744d6ab5"
PLATFORMS = [
    ("linux-x64-gnu", "linux-x64", "x86_64-unknown-linux-gnu", "cua", "cua-netgw", "libcua_sdk.so", "x86_64"),
    ("linux-arm64-gnu", "linux-arm64", "aarch64-unknown-linux-gnu", "cua", "cua-netgw", "libcua_sdk.so", "aarch64"),
    ("darwin-arm64", "darwin-arm64", "aarch64-apple-darwin", "cua", "cua-netgw", "libcua_sdk.dylib", "aarch64"),
    ("darwin-x64", "darwin-x64", "x86_64-apple-darwin", "cua", "cua-netgw", "libcua_sdk.dylib", "x86_64"),
    ("win32-x64-msvc", "windows-x64", "x86_64-pc-windows-msvc", "cua.exe", "cua-netgw.exe", "cua_sdk.dll", "x86_64"),
    ("win32-arm64-msvc", "windows-arm64", "aarch64-pc-windows-msvc", "cua.exe", "cua-netgw.exe", "cua_sdk.dll", "aarch64"),
]


def _load_yaml(path: Path) -> dict:
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def _step_index(steps: list[dict], name: str) -> int:
    matches = [i for i, s in enumerate(steps) if s.get("name") == name]
    assert len(matches) == 1, f"expected 1 step named {name!r}, found {len(matches)}"
    return matches[0]


def _extract_loop(script: str, start_marker: str) -> str:
    lines = script[script.index(start_marker) :].splitlines()
    end = lines.index("done") + 1
    return "\n".join(lines[:end])


def _load_module(name: str, path: Path) -> types.ModuleType:
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_native_job_sets_up_go_and_builds_netgw_for_all_six_targets() -> None:
    wf = _load_yaml(CD_WORKFLOW)
    native = wf["jobs"]["native"]
    steps = native["steps"]

    matrix_targets = {entry["target"] for entry in native["strategy"]["matrix"]["include"]}
    expected_targets = {row[2] for row in PLATFORMS}
    assert matrix_targets == expected_targets

    checkout_i = next(i for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("actions/checkout@"))
    go_i = next(i for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("actions/setup-go@"))
    build_i = _step_index(steps, "Build the network gateway (cua-netgw)")
    mac_sign_i = _step_index(steps, "Developer ID sign and notarize (macOS)")
    win_sign_i = _step_index(steps, "Authenticode-sign the Windows binaries")
    assert checkout_i < go_i < build_i < mac_sign_i < win_sign_i

    go_step = steps[go_i]
    assert go_step["uses"] == SETUP_GO_PIN
    assert go_step["with"]["go-version-file"] == "libs/cua/netgw/go.mod"

    build_step = steps[build_i]
    assert "if" not in build_step, "cua-netgw must be built for all six matrix targets"
    assert build_step["env"]["CUA_NETGW_VERSION"] == "${{ needs.version.outputs.version }}"
    run = build_step["run"]
    for _, _, target, _, gw_name, _, _ in PLATFORMS:
        assert target in run
        assert gw_name in run
    assert 'netgw/build.sh "native/${{ matrix.label }}"' in run
    assert "go mod download" in run

    # Containerized Linux builds run as a different UID than the checkout;
    # disabling Go's VCS stamping avoids exit 128 ("dubious ownership").
    build_sh = (ROOT / "libs/cua/netgw/build.sh").read_text(encoding="utf-8")
    assert "-buildvcs=false" in build_sh


def test_native_job_signs_netgw_on_macos_and_windows() -> None:
    wf = _load_yaml(CD_WORKFLOW)
    steps = wf["jobs"]["native"]["steps"]

    mac_run = steps[_step_index(steps, "Developer ID sign and notarize (macOS)")]["run"]
    sign_re = re.compile(
        r'codesign\s+--force\s+--timestamp\s+--options\s+runtime\s+--sign\s+"\$identity"\s+--keychain\s+"\$kc"\s+\\\n\s+--identifier\s+ai\.cua\.netgw\s+cua-netgw'
    )
    sign_match = sign_re.search(mac_run)
    assert sign_match, "cua-netgw must be Developer ID signed with hardened runtime and identifier ai.cua.netgw"
    assert "if [ -f cua-netgw ]" not in mac_run, "cua-netgw signing on macOS must fail closed if missing"
    verify_pos = mac_run.index("codesign --verify --strict --verbose=2 cua-netgw")
    notarize_pos = mac_run.index('/usr/bin/ditto -c -k . "$RUNNER_TEMP/notarize.zip"')
    assert sign_match.start() < verify_pos < notarize_pos

    win_sign = steps[_step_index(steps, "Authenticode-sign the Windows binaries")]
    win_files = {line.strip() for line in win_sign["with"]["files"].splitlines() if line.strip()}
    assert r"${{ github.workspace }}\libs\cua\native\${{ matrix.label }}\cua-netgw.exe" in win_files

    win_verify = steps[_step_index(steps, "Verify Authenticode signatures (Windows)")]["run"]
    assert "'cua-netgw.exe'" in win_verify


def _populate_native_dirs(root: Path, *, omit_netgw_for: set[str] | None = None) -> None:
    omit = omit_netgw_for or set()
    for label, _, _, exe, gw, lib, arch in PLATFORMS:
        d = root / "dist" / f"native-{label}"
        d.mkdir(parents=True)
        files = [exe, lib, "cua_node_runtime.node", f"cua-spacesd-linux-{arch}"]
        if label not in omit:
            files.append(gw)
        if label == "darwin-arm64":
            files.extend(["cua-vz", "cua-microvm-init"])
        elif label.startswith("linux-"):
            files.append("cua-microvm-init")
        for name in files:
            p = d / name
            p.write_bytes(b"fake")
            p.chmod(0o644)  # actions/download-artifact drops execute bits
    (root / "release").mkdir(exist_ok=True)


def _archive_loops() -> tuple[str, str]:
    wf = _load_yaml(CD_WORKFLOW)
    steps = wf["jobs"]["publish"]["steps"]
    attach = steps[_step_index(steps, "Attach artifacts to the release")]["run"]
    native_loop = _extract_loop(attach, "for d in dist/native-*; do")
    cli_loop = _extract_loop(attach, "for pair in linux-x64-gnu:linux-x64")
    return (
        native_loop.replace("${{ needs.version.outputs.version }}", "9.9.9"),
        cli_loop,
    )


def test_publish_archives_include_netgw_for_all_six_platforms(tmp_path: Path) -> None:
    _populate_native_dirs(tmp_path)
    native_loop, cli_loop = _archive_loops()
    script = f"VERSION=9.9.9\n{native_loop}\n{cli_loop}\n"
    subprocess.run(["bash", "-euo", "pipefail", "-c", script], cwd=tmp_path, check=True)

    for label, platform, _, exe, gw, _, _ in PLATFORMS:
        sdk_tar = tmp_path / "release" / f"cua-9.9.9-{label}.tar.gz"
        with tarfile.open(sdk_tar, "r:gz") as tar:
            modes = {Path(m.name).name: m.mode & 0o777 for m in tar.getmembers() if m.isfile()}
        assert gw in modes, f"{gw} missing from {sdk_tar.name}"
        if not gw.endswith(".exe"):
            assert modes[gw] == 0o755, (sdk_tar.name, oct(modes[gw]))

        if exe.endswith(".exe"):
            cli_zip = tmp_path / "release" / f"cua-cli-9.9.9-{platform}.zip"
            with zipfile.ZipFile(cli_zip) as z:
                names = set(z.namelist())
            assert {exe, gw} <= names, (cli_zip.name, names)
        else:
            cli_tar = tmp_path / "release" / f"cua-cli-9.9.9-{platform}.tar.gz"
            with tarfile.open(cli_tar, "r:gz") as tar:
                modes = {Path(m.name).name: m.mode & 0o777 for m in tar.getmembers() if m.isfile()}
            assert {exe, gw} <= set(modes), (cli_tar.name, modes)
            assert modes[exe] == 0o755
            assert modes[gw] == 0o755, (cli_tar.name, oct(modes[gw]))
            if label == "darwin-arm64":
                assert {"cua-vz", "cua-microvm-init"} <= set(modes)


@pytest.mark.parametrize("missing_label", ["darwin-arm64", "linux-x64-gnu", "win32-x64-msvc", "win32-arm64-msvc"])
def test_publish_cli_archive_fails_closed_when_netgw_is_missing(tmp_path: Path, missing_label: str) -> None:
    _populate_native_dirs(tmp_path, omit_netgw_for={missing_label})
    native_loop, cli_loop = _archive_loops()
    script = f"VERSION=9.9.9\n{native_loop}\n{cli_loop}\n"
    proc = subprocess.run(["bash", "-euo", "pipefail", "-c", script], cwd=tmp_path, capture_output=True, text=True)
    assert proc.returncode != 0, f"expected packing to fail when cua-netgw is missing for {missing_label}"


def test_publish_thin_wheel_smoke_test_checks_netgw() -> None:
    wf = _load_yaml(CD_WORKFLOW)
    steps = wf["jobs"]["publish"]["steps"]
    attach = steps[_step_index(steps, "Attach artifacts to the release")]["run"]
    assert 'test -x "$RUNNER_TEMP/cli-cache/$VERSION/linux-x64/cua-netgw"' in attach


def test_wheel_workflows_pass_and_verify_netgw() -> None:
    cd = _load_yaml(CD_WORKFLOW)
    w_steps = cd["jobs"]["wheels"]["steps"]
    build_run = w_steps[_step_index(w_steps, "Build the wheel")]["run"]
    assert '--netgw "$DIR/$NETGW"' in build_run
    assert "NETGW=cua-netgw.exe" in build_run
    check_run = w_steps[_step_index(w_steps, "Check the wheel ships cua-netgw in cua/bin/")]["run"]
    assert "cua/bin/{name}" in check_run

    ci_text = CI_WORKFLOW.read_text(encoding="utf-8")
    assert "--no-spacesd --no-netgw" in ci_text


@pytest.mark.parametrize(
    ("platform", "arch", "lib", "gw_name"),
    [
        ("darwin", "arm64", "libcua_sdk.dylib", "cua-netgw"),
        ("linux", "x86_64", "libcua_sdk.so", "cua-netgw"),
        ("windows", "x86_64", "cua_sdk.dll", "cua-netgw.exe"),
    ],
)
def test_build_wheel_stages_and_requires_netgw(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    platform: str,
    arch: str,
    lib: str,
    gw_name: str,
) -> None:
    mod = _load_module("cua_build_wheel", BUILD_WHEEL)
    pkg = tmp_path / "pkg" / "cua"
    pkg.mkdir(parents=True)
    cli_bin = tmp_path / "cli" / "cua_cli" / "bin"
    monkeypatch.setattr(mod, "PACKAGE", pkg)
    monkeypatch.setattr(mod, "CLI_BIN", cli_bin)
    monkeypatch.setattr(mod.subprocess, "run", lambda *a, **k: subprocess.CompletedProcess(a[0], 0))
    monkeypatch.setattr(mod.shutil, "which", lambda name: "/usr/bin/uv" if name == "uv" else None)

    inputs = tmp_path / "in"
    inputs.mkdir()
    lib_path = inputs / lib
    lib_path.write_bytes(b"lib")
    sd_arch = "aarch64" if arch == "arm64" else "x86_64"
    sd_path = inputs / f"cua-spacesd-linux-{sd_arch}"
    sd_path.write_bytes(b"sd")
    gw_path = inputs / gw_name
    gw_path.write_bytes(b"gw")
    gw_path.chmod(0o644)
    out_dir = tmp_path / "dist"

    # Missing --netgw without --no-netgw is rejected.
    monkeypatch.setattr(
        sys,
        "argv",
        ["build_wheel.py", "--library", str(lib_path), "--no-cli", "--spacesd", str(sd_path), "--platform", platform, "--arch", arch, "--out-dir", str(out_dir)],
    )
    with pytest.raises(SystemExit, match="--netgw"):
        mod.main()

    # Conflicting --netgw and --no-netgw is rejected.
    monkeypatch.setattr(
        sys,
        "argv",
        ["build_wheel.py", "--library", str(lib_path), "--no-cli", "--no-spacesd", "--netgw", str(gw_path), "--no-netgw", "--platform", platform, "--arch", arch, "--out-dir", str(out_dir)],
    )
    with pytest.raises(SystemExit, match="conflict"):
        mod.main()

    # Staging with --spacesd and --netgw puts both in cua/bin/ (executable on Unix).
    monkeypatch.setattr(
        sys,
        "argv",
        ["build_wheel.py", "--library", str(lib_path), "--no-cli", "--spacesd", str(sd_path), "--netgw", str(gw_path), "--platform", platform, "--arch", arch, "--out-dir", str(out_dir)],
    )
    mod.main()
    staged_gw = pkg / "bin" / gw_name
    assert staged_gw.read_bytes() == b"gw"
    assert (pkg / "bin" / sd_path.name).read_bytes() == b"sd"
    if not gw_name.endswith(".exe"):
        assert staged_gw.stat().st_mode & 0o777 == 0o755

    # Staging with --no-spacesd and --netgw still creates cua/bin/.
    monkeypatch.setattr(
        sys,
        "argv",
        ["build_wheel.py", "--library", str(lib_path), "--no-cli", "--no-spacesd", "--netgw", str(gw_path), "--platform", platform, "--arch", arch, "--out-dir", str(out_dir)],
    )
    mod.main()
    assert staged_gw.read_bytes() == b"gw"


def test_python_cli_wrapper_forwards_wheel_netgw_without_overriding_sibling_or_env(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    mod = _load_module("cua_cli_entry", CLI_MODULE)
    cli_dir = tmp_path / "cli"
    cli_dir.mkdir()
    exe = cli_dir / "cua"
    exe.write_bytes(b"")
    gw = tmp_path / "wheel-bin" / mod.NETGW_EXE
    gw.parent.mkdir()
    gw.write_bytes(b"")
    monkeypatch.setattr(mod, "binary", lambda: exe)
    monkeypatch.setattr(mod, "spacesd", lambda: None)
    monkeypatch.setattr(mod, "netgw", lambda: gw)
    monkeypatch.delenv(mod.NETGW_ENV, raising=False)

    def run_once() -> str | None:
        seen: dict[str, str | None] = {}

        def fake_exec(path: str, argv: list[str]) -> None:
            seen["env"] = os.environ.get(mod.NETGW_ENV)
            raise SystemExit(0)

        monkeypatch.setattr(mod.os, "execv", fake_exec)
        monkeypatch.setattr(mod.subprocess, "call", lambda argv: fake_exec(argv[0], argv))
        with pytest.raises(SystemExit):
            mod.main()
        return seen.get("env")

    assert run_once() == str(gw)
    monkeypatch.setenv(mod.NETGW_ENV, "/override/cua-netgw")
    assert run_once() == "/override/cua-netgw"
    monkeypatch.delenv(mod.NETGW_ENV, raising=False)
    (cli_dir / mod.NETGW_EXE).write_bytes(b"")
    assert run_once() is None


def test_npm_packager_and_installers_include_netgw() -> None:
    npm_text = BUILD_NPM.read_text(encoding="utf-8")
    assert 'cua-netgw.exe' in npm_text and '"cua-netgw"' in npm_text
    assert "missing cua-netgw binary" in npm_text
    assert "cua-netgw" in INSTALL_SH.read_text(encoding="utf-8")
    assert "cua-netgw.exe" in INSTALL_PS1.read_text(encoding="utf-8")
