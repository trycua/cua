"""The Linux E2E lane pins the GTK backend it runs on.

GTK resolves Wayland before X11 whenever it can find a Wayland display, and it
finds one by default: `$XDG_RUNTIME_DIR/wayland-0` on any host that is logged
into a Wayland session. The canonical X11 lane (`scripts/ci/linux/run-rust-e2e.sh`
under Xvfb) therefore maps its GTK windows — including the WebKitGTK Tauri
fixture — on the host's session instead of `$DISPLAY`, and every `linux-tauri-*`
cell fails with "tauri fixture window did not appear" (#9339).

So the lane's environment contract is:

  * no Wayland display (`WAYLAND_DISPLAY` unset): export `GDK_BACKEND=x11`;
  * a native Wayland lane (only `WAYLAND_DISPLAY`): export `wayland`;
  * a lane that keeps `DISPLAY` next to `WAYLAND_DISPLAY` (GNOME/KDE XWayland):
    leave the backend alone, that lane runs the native route;
  * an explicitly exported `GDK_BACKEND` always wins.

Each test runs the real runner from a staged repository root — the script
refuses to start without a built driver, so the stage holds a stub driver and
stub tools — and reads the environment the first test process receives, which is
where this contract actually has to hold.
"""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
RUNNER = ROOT / "scripts/ci/linux/run-rust-e2e.sh"
TOOLS = ("cargo", "ffmpeg", "ffprobe", "jq", "wf-recorder", "grim", "wtype")
UNSET = "<unset>"


class LaneEnvironment(unittest.TestCase):
    def lane_environment(self, *, display: str | None, wayland_display: str | None, gdk_backend: str | None) -> set[str]:
        """Every `GDK_BACKEND` value the runner hands to a test process."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            bin_dir = root / "bin"
            bin_dir.mkdir()
            record = root / "child-env.txt"
            for tool in TOOLS:
                path = bin_dir / tool
                if tool == "cargo":
                    # The environment preflight is the first test process the
                    # runner starts, so it sees the final lane environment.
                    path.write_text(
                        "#!/bin/sh\n" f'printf "%s\\n" "${{GDK_BACKEND-{UNSET}}}" >> "{record}"\n' "exit 1\n"
                    )
                else:
                    path.write_text("#!/bin/sh\nexit 0\n")
                path.chmod(0o755)

            script = repo / "scripts/ci/linux/run-rust-e2e.sh"
            script.parent.mkdir(parents=True)
            script.symlink_to(RUNNER)
            driver = repo / "libs/cua-driver/rust/target/release/cua-driver"
            driver.parent.mkdir(parents=True)
            driver.write_text("#!/bin/sh\nexit 0\n")
            driver.chmod(0o755)
            for harness, name in (("harness-electron", "CuaTestHarness.Electron"), ("harness-tauri", "CuaTestHarness.Tauri")):
                fixture = repo / "libs/cua-driver/rust/test-apps" / harness / name
                fixture.parent.mkdir(parents=True)
                fixture.write_text("#!/bin/sh\nexit 0\n")
                fixture.chmod(0o755)

            env = {k: v for k, v in os.environ.items() if k not in {"DISPLAY", "WAYLAND_DISPLAY", "GDK_BACKEND"}}
            env.update(
                PATH=f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
                CUA_E2E_INTERNAL_LANE="shared",
                CUA_E2E_ARTIFACT_DIR=str(root / "artifacts"),
            )
            for key, value in (("DISPLAY", display), ("WAYLAND_DISPLAY", wayland_display), ("GDK_BACKEND", gdk_backend)):
                if value is not None:
                    env[key] = value

            result = subprocess.run(
                ["bash", str(script), "--no-build"], env=env, capture_output=True, text=True, timeout=120
            )
            # No real driver and no real desktop: the run stops at the environment
            # preflight, after the lane environment is established.
            output = result.stdout + result.stderr
            self.assertEqual(result.returncode, 1, output)
            self.assertIn("Linux E2E environment preflight failed", output)
            self.assertTrue(record.exists(), output)
            return set(record.read_text().split())

    def test_pure_x11_lane_pins_x11(self):
        self.assertEqual(
            self.lane_environment(display=":99", wayland_display=None, gdk_backend=None),
            {"x11"},
        )

    def test_pure_x11_lane_keeps_an_explicit_backend(self):
        self.assertEqual(
            self.lane_environment(display=":99", wayland_display=None, gdk_backend="wayland"),
            {"wayland"},
        )

    def test_xwayland_lane_leaves_the_backend_alone(self):
        self.assertEqual(
            self.lane_environment(display=":99", wayland_display="wayland-0", gdk_backend=None),
            {UNSET},
        )

    def test_native_wayland_lane_still_pins_wayland(self):
        self.assertEqual(
            self.lane_environment(display=None, wayland_display="wayland-1", gdk_backend=None),
            {"wayland"},
        )


if __name__ == "__main__":
    unittest.main()