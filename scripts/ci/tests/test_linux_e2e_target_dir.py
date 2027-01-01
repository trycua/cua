"""The Linux desktop runner finds the driver where Cargo builds it."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[3]
RUNNER = Path("scripts/ci/linux/run-rust-e2e.sh")
CARGO = shutil.which("cargo")


@unittest.skipUnless(CARGO and shutil.which("jq"), "requires Cargo and jq")
@unittest.skipIf(os.name == "nt", "POSIX shell runner")
class LinuxTargetDirectory(unittest.TestCase):
    def test_empty_override_fails_before_build(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            runner = root / RUNNER
            runner.parent.mkdir(parents=True)
            shutil.copyfile(ROOT / RUNNER, runner)
            env = {key: value for key, value in os.environ.items() if not key.startswith("CUA_")}
            env["CARGO_TARGET_DIR"] = ""
            result = subprocess.run(
                ["bash", str(runner)], cwd=root, env=env,
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn("CARGO_TARGET_DIR must not be empty", result.stderr)

    def test_build_and_lookup_use_cargos_target_directory(self):
        for mode in ("default", "absolute", "relative"):
            for build in (False, True):
                with self.subTest(mode=mode, build=build), tempfile.TemporaryDirectory(
                    prefix="linux e2e target "
                ) as temporary:
                    self.check_runner(Path(temporary), mode, build)

    def check_runner(self, root, mode, build):
        runner = root / RUNNER
        runner.parent.mkdir(parents=True)
        shutil.copyfile(ROOT / RUNNER, runner)
        rust = root / "libs/cua-driver/rust"
        rust.mkdir(parents=True)
        (rust / "Cargo.toml").write_text(
            '[package]\nname = "target-probe"\nversion = "0.1.0"\n'
            '[lib]\npath = "lib.rs"\n'
        )
        (rust / "lib.rs").touch()
        env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(("CUA_", "CARGO_"))
        }
        env.update(
            CARGO_HOME=str(root / "cargo-home"),
            CUA_E2E_INTERNAL_LANE="capture",
            CUA_E2E_INPUT_BACKENDS="libei-portal",
            DISPLAY=":test",
            WAYLAND_DISPLAY="",
            REAL_CARGO=CARGO,
        )
        if mode == "absolute":
            env["CARGO_TARGET_DIR"] = str(root / "external target")
        elif mode == "relative":
            env["CARGO_TARGET_DIR"] = "relative target"
        metadata = subprocess.run(
            [CARGO, "metadata", "--no-deps", "--format-version", "1", "--locked"],
            cwd=rust, env=env, capture_output=True, text=True, check=True,
        )
        target = Path(json.loads(metadata.stdout)["target_directory"])
        driver = target / "release/cua-driver"
        if not build:
            self.executable(driver, "#!/bin/sh\nexit 0\n")
        fixture_root = rust / "test-apps"
        for host, name in (("electron", "Electron"), ("gtk3", "Gtk3")):
            self.executable(
                fixture_root / f"harness-{host}/CuaTestHarness.{name}",
                "#!/bin/sh\nexit 0\n",
            )
        self.executable(
            rust.parent / "tests/fixtures/build/linux.sh", "#!/bin/sh\nexit 0\n"
        )
        bin_dir = root / "bin"
        for name in ("ffmpeg", "ffprobe"):
            self.executable(bin_dir / name, "#!/bin/sh\nexit 0\n")
        self.executable(bin_dir / "cargo", '''#!/usr/bin/env python3
import json, os
from pathlib import Path
import subprocess, sys

if sys.argv[1] == "metadata":
    os.execv(os.environ["REAL_CARGO"], [os.environ["REAL_CARGO"], *sys.argv[1:]])
metadata = subprocess.check_output(
    [os.environ["REAL_CARGO"], "metadata", "--no-deps", "--format-version", "1"],
)
driver = Path(json.loads(metadata)["target_directory"]) / "release/cua-driver"
if sys.argv[1] == "build":
    driver.parent.mkdir(parents=True, exist_ok=True)
    driver.write_text("#!/bin/sh\\nexit 0\\n")
    driver.chmod(0o755)
elif sys.argv[1] == "test":
    assert Path(os.environ["CUA_TEST_DRIVER_BIN"]).resolve() == driver.resolve()
    print("reached preflight with Cargo's driver", flush=True)
    sys.exit(73)
''')
        env["PATH"] = str(bin_dir) + os.pathsep + env["PATH"]
        # Invoke from outside the Rust workspace, as the documented runner is.
        result = subprocess.run(
            ["bash", str(runner), *([] if build else ["--no-build"])],
            cwd=root, env=env, capture_output=True, text=True, timeout=30,
        )
        output = result.stdout + result.stderr
        self.assertIn("reached preflight with Cargo's driver", output, output)
        self.assertEqual(result.returncode, 1, output)
        self.assertTrue(driver.is_file())

    @staticmethod
    def executable(path, contents):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents)
        path.chmod(0o755)


if __name__ == "__main__":
    unittest.main()
