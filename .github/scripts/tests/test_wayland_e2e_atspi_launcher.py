"""The Wayland E2E wrapper finds the AT-SPI bus launcher off PATH (#7676)."""

from pathlib import Path
import os
import re
import shutil
import subprocess
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[3]
SCRIPT = REPO_ROOT / "scripts/ci/linux/run-rust-e2e-wayland.sh"
BASH = shutil.which("bash")


class TestWaylandAtSpiLauncher(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        script = SCRIPT.read_text()
        function = re.search(
            r"^resolve_at_spi_bus_launcher\(\) \{\n.*?^\}\n", script, re.M | re.S
        )
        if function is None:
            raise AssertionError("resolve_at_spi_bus_launcher not found")
        cls.function = function[0]
        call = re.search(
            r'^ATSPI_LAUNCHER="\$\(resolve_at_spi_bus_launcher ([^)]*)\)"$',
            script,
            re.M,
        )
        if call is None:
            raise AssertionError("ATSPI_LAUNCHER is not set by the resolver")
        cls.fallback_dirs = call[1].split()

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.path_dir = self.tmp / "bin"
        self.path_dir.mkdir()

    def launcher(self, directory: str) -> Path:
        path = self.tmp / directory / "at-spi-bus-launcher"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/sh\n")
        path.chmod(0o755)
        return path

    def resolve(self, *dirs: Path, override: str | None = None) -> str:
        env = {"PATH": str(self.path_dir)}
        if override is not None:
            env["CUA_AT_SPI_BUS_LAUNCHER"] = override
        args = " ".join(f"'{d}'" for d in dirs)
        result = subprocess.run(
            [BASH, "-euo", "pipefail", "-c",
             f'{self.function}\nprintf "%s" "$(resolve_at_spi_bus_launcher {args})"'],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        return result.stdout

    def test_debian_and_ubuntu_libexec_is_a_fallback(self) -> None:
        self.assertIn("/usr/libexec", self.fallback_dirs)
        self.assertIn("/usr/lib/at-spi2-core", self.fallback_dirs)

    def test_fallback_directory_is_used_when_path_has_none(self) -> None:
        found = self.launcher("libexec")
        self.assertEqual(
            self.resolve(self.tmp / "missing", found.parent), str(found)
        )

    def test_first_fallback_directory_wins(self) -> None:
        first = self.launcher("libexec")
        self.launcher("lib")
        self.assertEqual(self.resolve(first.parent, self.tmp / "lib"), str(first))

    def test_path_wins_over_fallback(self) -> None:
        on_path = self.launcher("bin")
        fallback = self.launcher("libexec")
        self.assertEqual(self.resolve(fallback.parent), str(on_path))

    def test_override_wins_over_path_and_fallback(self) -> None:
        self.launcher("bin")
        fallback = self.launcher("libexec")
        self.assertEqual(
            self.resolve(fallback.parent, override="/custom/launcher"),
            "/custom/launcher",
        )

    def test_non_executable_fallback_is_skipped(self) -> None:
        plain = self.launcher("libexec")
        plain.chmod(0o644)
        self.assertEqual(self.resolve(plain.parent), "")

    def test_nothing_found_resolves_empty(self) -> None:
        self.assertEqual(self.resolve(self.tmp / "missing"), "")


if __name__ == "__main__":
    unittest.main()
