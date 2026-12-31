"""#11215: the container entrypoint links the desktop session bus at /run/user/<uid>/bus."""

from __future__ import annotations

import os
import re
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

IMAGES = Path(__file__).resolve().parents[3]
BLOCK = re.compile(
    r'(?ms)^# Programs started without desktop\.env.*?^ln -sfn /run/cua-desktop/bus "/run/user/\$DESKTOP_UID/bus"$'
)


class SessionBusLink(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()

    def stub(self, name: str, body: str) -> None:
        path = self.bin / name
        path.write_text("#!/usr/bin/env bash\n" + body, encoding="utf-8")
        path.chmod(0o755)

    def run_block(self, code: str) -> subprocess.CompletedProcess[str]:
        env = {**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}"}
        return subprocess.run(
            ["bash", "-c", code], env=env, capture_output=True, text=True, timeout=40
        )

    def test_the_desktop_bus_is_linked_at_the_users_runtime_dir(self) -> None:
        text = (IMAGES / "common/desktop/entrypoint.sh").read_text(encoding="utf-8")
        block = BLOCK.search(text)
        assert block
        self.stub("id", 'printf "%s\\n" 1000\n')
        self.stub(
            "install",
            'args=(); while [ $# -gt 0 ]; do case "$1" in -o|-g) shift ;; *) args+=("$1") ;; esac; shift; done\n'
            'exec /usr/bin/install "${args[@]}"\n',
        )
        run = self.tmp / "run"
        run.mkdir()
        code = 'set -euo pipefail\nDESKTOP_USER=cua\n' + block.group(0).replace(
            "/run/", f"{run}/"
        )
        bus_dir = run / "user/1000"
        bus_link = bus_dir / "bus"
        # An earlier start may have left a link behind; the next one replaces it.
        for attempt in ("first start", "container restart"):
            with self.subTest(attempt):
                res = self.run_block(code)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(stat.S_IMODE(bus_dir.stat().st_mode), 0o700)
                self.assertTrue(bus_link.is_symlink())
                self.assertEqual(os.readlink(bus_link), f"{run}/cua-desktop/bus")


if __name__ == "__main__":
    unittest.main()
