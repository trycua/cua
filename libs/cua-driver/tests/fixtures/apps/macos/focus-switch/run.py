# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Run the opt-in focus regression with two disposable AppKit apps."""
import os
from pathlib import Path
import plistlib
import signal
import subprocess
import sys
import tempfile
import time


def main():
    if sys.platform != "darwin":
        raise SystemExit("This native fixture requires macOS and Accessibility.")
    source = Path(__file__).resolve().parent
    repo = source.parents[6]
    with tempfile.TemporaryDirectory(prefix="cua-focus-switch-") as scratch:
        root = Path(scratch)
        subprocess.run(["clang", "-fobjc-arc", "-framework", "Cocoa", str(source / "main.m"), "-o", str(root / "Fixture")], check=True)
        children = []
        try:
            for role in ("A", "B"):
                app = root / f"CuaFocus{role}.app"
                binary = app / "Contents/MacOS"
                binary.mkdir(parents=True)
                executable = binary / "Fixture"
                executable.write_bytes((root / "Fixture").read_bytes())
                executable.chmod(0o755)
                (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
                    "CFBundleIdentifier": f"com.cua.focus-fixture.{role}",
                    "CFBundleExecutable": "Fixture", "CFBundleName": f"CuaFocus{role}",
                    "CFBundlePackageType": "APPL",
                }))
                children.append(subprocess.Popen([str(executable), str(root), role]))
            deadline = time.monotonic() + 5
            while not all((root / f"{role}.json").exists() for role in ("A", "B")):
                if time.monotonic() >= deadline:
                    raise RuntimeError("AppKit fixture apps did not become ready")
                time.sleep(0.05)
            env = dict(os.environ, CUA_FOCUS_FIXTURE_ROOT=str(root), CUA_DRIVER_RS_HOME=str(root / "state"))
            command = ["cargo", "test", "--locked", "--offline", "--manifest-path", "libs/cua-driver/rust/Cargo.toml", "-p", "platform-macos", "--test", "focus_activity_native_test", "--", "--ignored", "--exact", "native_restoration_preserves_user_selected_app", "--test-threads=1", "--nocapture"]
            process = subprocess.Popen(command, cwd=repo, env=env, start_new_session=True)
            try:
                return process.wait(timeout=900)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                raise
        finally:
            for role in ("A", "B"):
                (root / f"{role}.command").write_text("quit")
            for child in children:
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.terminate()
                    child.wait(timeout=5)


if __name__ == "__main__":
    sys.exit(main())
