"""Compile desktop E2E targets together and run them on identical hosted runners."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tarfile

RUST = Path(__file__).resolve().parents[3] / "libs/cua-driver/rust"
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", RUST / "target")).resolve()
HOST = sys.platform
EXE = ".exe" if HOST == "win32" else ""

SHARED = """
permission_prompt_authorization_test runtime_configuration private_worker_test
cross_platform_behavior_test
"""
MAC_NATIVE = """
harness_appkit_test harness_swiftui_test installed_app_launch_macos_test
installed_app_textedit_macos_test installed_app_calculator_macos_test
installed_app_system_settings_macos_test
screen_sharing_macos_test bring_to_front_macos_test frontmost_app_macos_test
tk_pointer_click_macos_test java_awt_click_macos_test
"""
WINDOWS_NATIVE = """
protocol_tools_call_test harness_wpf_test harness_winui3_test harness_web_test
menu_hotkey_windows_test launch_windows_test agent_cursor_windows_test
"""
LINUX_CAPTURE = """
desktop_scope_linux_test x11_unpublished_pid_linux_test x11_foreground_restore_linux_test
x11_set_value_off_window_linux_test
"""


def targets(lanes):
    tests = ["e2e_environment_preflight_test"]
    libs = []
    if lanes in ("shared", "quick", "all"):
        tests.extend(SHARED.split())
        libs.append("cua-driver-sdk")
        if HOST == "linux":
            tests.append("chromium_tree_wake_linux_test")
    if lanes == "verify":
        tests.append("cross_platform_behavior_test")
    if lanes in ("queue", "quick", "native", "all"):
        tests.append("agent_cursor_showcase_test")
        if HOST == "linux":
            tests.extend(["harness_gtk3_test", "harness_gtk4_test"])
        elif HOST == "win32":
            tests.extend(WINDOWS_NATIVE.split())
        else:
            tests.extend(MAC_NATIVE.split())
            libs.append("platform-macos")
    if lanes in ("queue", "capture", "all"):
        tests.extend(["capture_contract_test", "perception_capture_loop_test"])
        if HOST == "linux":
            tests.extend(LINUX_CAPTURE.split())
        elif HOST == "win32":
            tests.append("desktop_scope_windows_test")
            if "cua-driver-sdk" not in libs:
                libs.append("cua-driver-sdk")
        else:
            tests.extend(["desktop_scope_macos_test", "macos_capture_environment_test",
                          "standalone_browser_behavior_test"])
            libs.append("cua-driver-testkit")
    return tests, libs


def test_paths(lanes):
    tests, libs = targets(lanes)
    paths = {name: TARGET / "debug/desktop-tests" / (name + EXE)
             for name in tests + [lib.replace("-", "_") for lib in libs]}
    # Only integration tests in the driver crate embed CARGO_BIN_EXE_cua-driver.
    if lanes not in ("verify", "native", "capture"):
        paths["cua-driver"] = TARGET / "debug" / ("cua-driver" + EXE)
    paths["cua-e2e-report"] = TARGET / "debug" / ("cua-e2e-report" + EXE)
    return paths


def compile_tests(lanes):
    tests, libs = targets(lanes)
    paths = test_paths(lanes)
    packages = {"cua-driver-e2e", *libs}
    if "cua-driver" in paths:
        packages.add("cua-driver")
    args = ["cargo", "test", "--no-run", "--locked", "--message-format=json-render-diagnostics"]
    for package in sorted(packages):
        args.extend(["-p", package])
    if libs:
        args.append("--lib")
    for name in tests:
        args.extend(["--test", name])
    # Keep debug assertions and omit PDBs/dSYM. Profile environment
    # variables would change sccache keys for every dependency.
    debug = ["--config", "profile.test.debug=0", "--config", "profile.dev.debug=0"]
    env = dict(os.environ, CARGO_INCREMENTAL="0")
    output = subprocess.check_output([*args, *debug], cwd=RUST, env=env)
    expected = set(paths) - {"cua-e2e-report"}
    for line in output.splitlines():
        event = json.loads(line)
        if event["reason"] != "compiler-artifact" or not event.get("executable"):
            continue
        name = event["target"]["name"]
        if name not in paths or name == "cua-e2e-report":
            continue
        if name not in expected or event["profile"]["test"] != (name != "cua-driver"):
            raise ValueError(f"ambiguous Cargo executable {name}")
        expected.remove(name)
        path = Path(event["executable"])
        if path.resolve() != paths[name]:
            if name == "cua-driver":
                raise ValueError("unexpected debug driver path")
            paths[name].parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, paths[name])
            paths[name].chmod(0o755)
    if expected:
        raise ValueError(f"missing Cargo executables: {sorted(expected)}")
    subprocess.run(["cargo", "build", "--locked", "-p", "cua-driver-testkit",
                    "--bin", "cua-e2e-report", *debug], cwd=RUST, env=env, check=True)


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def gate_proof(mode, part, lanes, sha):
    """Bind the approved release profile and the producing job's attempt.

    Re-running just a shard keeps its successful dependencies. A producer
    rerun instead supplies a new attempt and digest through needs, so a
    previous upload with the same name cannot be substituted.
    """
    if (HOST != "win32" or platform.machine().lower() not in ("amd64", "x86_64")
            or lanes != "all" or sha != os.environ["GITHUB_SHA"]
            or os.environ["GITHUB_EVENT_NAME"] not in ("push", "schedule", "workflow_dispatch")
            or os.environ.get("CUA_E2E_PR_DRIVER")):
        raise ValueError("unexpected Windows release gate build")
    attempt = os.environ["GITHUB_RUN_ATTEMPT"]
    if mode == "build":
        compiler = subprocess.check_output(["rustc", "-vV"], cwd=RUST, text=True).splitlines()
        if "host: x86_64-pc-windows-msvc" not in compiler:
            raise ValueError("expected the x86_64 Windows MSVC toolchain")
        return attempt, None
    proof = os.environ.get(f"CUA_E2E_GATE_{part.upper()}_PROOF", "")
    match = re.fullmatch(r"([1-9][0-9]*):([0-9a-f]{64})", proof)
    if not match or int(match[1]) > int(attempt):
        raise ValueError(f"invalid Windows gate {part} proof")
    return match.groups()


def publish_proof(path, attempt):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print(f"proof={attempt}:{digest(path)}", file=output)


def browser_bundle(mode, identity, attempt, expected):
    """Verify the entire test-only tree, including the Electron resources."""
    root = Path(os.environ["RUNNER_TEMP"]) / "standalone-browser-prebuilt"
    manifest = root / "gate-manifest.json"
    files = {path.relative_to(root).as_posix(): digest(path)
             for path in root.rglob("*") if path.is_file() and path != manifest}
    required = {"tests/standalone_browser_behavior_test.exe", "report/cua-e2e-report.exe",
                "test-apps/harness-electron/CuaTestHarness.Electron.exe"}
    if not required.issubset(files) or any(name.lower().startswith("driver/") for name in files):
        raise ValueError("expected a Windows test-only browser bundle")
    content = json.dumps({"identity": identity, "files": files}, sort_keys=True).encode()
    if mode == "build":
        manifest.write_bytes(content)
        publish_proof(manifest, attempt)
        return
    if digest(manifest) != expected or manifest.read_bytes() != content:
        raise ValueError("browser bundle provenance or digest mismatch")
    # Use exactly the same archive reader, workspace and per-file checks as
    # the native shards. Only the final path in the browser bundle differs.
    transfer("restore", "driver", "all")
    (root / "driver").mkdir(exist_ok=True)
    shutil.move(TARGET / "release/cua-driver.exe", root / "driver/cua-driver.exe")


def transfer(mode, part, lanes):
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=RUST, text=True).strip()
    if sha != os.environ["CUA_E2E_SOURCE_SHA"].lower():
        raise ValueError("desktop checkout does not match requested SHA")
    os.environ["CUA_DRIVER_SOURCE_SHA"] = sha
    if mode == "local":
        compile_tests(lanes)
        return
    # The manifest binds binaries with compile-time paths to the same workspace
    # layout. Never extract arbitrary archive paths or follow archive links.
    identity = [sha, os.environ["GITHUB_RUN_ID"], sys.platform, platform.machine(),
                str(RUST), str(TARGET), lanes, part]
    shared = os.environ.get("CUA_E2E_GATE_WINDOWS") == "1" and part in ("driver", "browser")
    if shared:
        attempt, expected = gate_proof(mode, part, lanes, sha)
        identity.extend(["x86_64-pc-windows-msvc/release/default", attempt])
    if part == "browser":
        if not shared:
            raise ValueError("browser bundle requires a full Windows gate")
        return browser_bundle(mode, identity, attempt, expected)
    if part == "driver":
        names = ["cua-driver"]
        if HOST == "darwin" and lanes != "queue":
            names.append("cua-launch-helper")
        paths = {name: TARGET / "release" / (name + EXE) for name in names}
    else:
        paths = test_paths(lanes)
    archive = Path(os.environ["RUNNER_TEMP"]) / f"desktop-{part}.tar"
    compressed = archive.with_suffix(".tar.zst")
    if mode == "build":
        if part == "driver" and os.environ.get("CUA_E2E_PR_DRIVER"):
            # The PR action already built or verified this executable. Wrap it
            # in the same run-specific bundle as every other desktop driver.
            if (HOST != "win32" or os.environ["GITHUB_EVENT_NAME"] != "pull_request"
                    or sha != os.environ["GITHUB_SHA"]
                    or Path(os.environ["CUA_E2E_PR_DRIVER"]).resolve() != paths["cua-driver"]):
                raise ValueError("unexpected prebuilt PR driver")
        elif part == "driver":
            args = ["cargo", "build", "--release", "--locked", "-p", "cua-driver"]
            subprocess.run(args, cwd=RUST, check=True)
        else:
            compile_tests(lanes)
        with tarfile.open(archive, "w", pax_headers={"identity": json.dumps(identity)}) as tar:
            for name, path in paths.items():
                member = tar.gettarinfo(str(path), arcname=name)
                member.pax_headers["digest"] = digest(path)
                with path.open("rb") as source:
                    tar.addfile(member, source)
        subprocess.run(["zstd", "-3", "-T2", "--long=28", "--rm", archive], check=True)
        if shared:
            publish_proof(compressed, attempt)
    else:
        if shared and digest(compressed) != expected:
            raise ValueError("Windows gate driver archive digest mismatch")
        subprocess.run(["zstd", "-d", "--long=28", compressed, "-o", archive], check=True)
        with tarfile.open(archive) as tar:
            if tar.pax_headers.get("identity") != json.dumps(identity):
                raise ValueError("desktop bundle provenance mismatch")
            for member in tar:
                if member.name not in paths or not member.isfile():
                    raise ValueError(f"unexpected bundle member {member.name}")
                path = paths.pop(member.name)
                path.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(member) as source, path.open("xb") as dest:
                    shutil.copyfileobj(source, dest)
                if digest(path) != member.pax_headers["digest"]:
                    raise ValueError(f"corrupt desktop executable {member.name}")
                path.chmod(0o755)
            if paths:
                raise ValueError(f"missing desktop executables: {sorted(paths)}")
        archive.unlink()


def command(args):
    """Translate only the Cargo forms in the desktop runners, retaining libtest filters."""
    split = args.index("--")
    verb, flag, package, selector, *rest = args[:split]
    if flag != "-p" or package not in {
        "cua-driver", "cua-driver-sdk", "cua-driver-e2e", "platform-macos", "cua-driver-testkit"
    }:
        raise ValueError(args)
    if (verb, selector) == ("test", "--lib"):
        name = package.replace("-", "_")
    elif (verb, selector) == ("test", "--test"):
        name = rest.pop(0)
    elif args[:split] == ["run", "-p", "cua-driver-testkit", "--bin", "cua-e2e-report"]:
        name = rest.pop(0)
    else:
        raise ValueError(args)
    if verb == "test" and name in ("cua-driver", "cua-e2e-report"):
        raise ValueError(args)
    path = test_paths(os.environ["CUA_E2E_DESKTOP"])[name]
    cwd = RUST / "crates" / package
    return [str(path), *rest, *args[split + 1:]], cwd


def run(args):
    cmd, cwd = command(args)
    env = dict(os.environ, CARGO_MANIFEST_DIR=str(cwd))
    # libtest exits successfully on a stale filter matching zero tests.
    if args[0] == "test":
        listing = subprocess.check_output([*cmd, "--list"], cwd=cwd, env=env)
        if not any(line.endswith(b": test") for line in listing.splitlines()):
            raise ValueError(f"no tests selected by {args}")
    return subprocess.call(cmd, cwd=cwd, env=env)


if __name__ == "__main__":
    if sys.argv[1] == "run":
        sys.exit(run(sys.argv[2:]))
    mode, part = sys.argv[1:]
    lanes = os.environ["CUA_E2E_DESKTOP"]
    selections = {
        "linux": ("all", "shared", "verify", "native", "capture", "installer"),
        "win32": ("all", "shared", "queue"),
        "darwin": ("all", "quick"),
    }
    if (mode not in ("local", "build", "restore") or part not in ("driver", "tests", "browser")
            or (part == "browser" and mode == "local")
            or lanes not in selections.get(HOST, ()) or (lanes == "installer" and part != "driver")):
        sys.exit("invalid desktop E2E request")
    transfer(mode, part, lanes)
