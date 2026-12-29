"""QEMU's control socket (QMP) in libs/qemu-docker is never reachable over the network."""

from __future__ import annotations

import os
import re
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

QEMU_DOCKER = Path(__file__).resolve().parents[3] / "libs" / "qemu-docker"
FLAVORS = ("linux", "windows")
QMP_DIR = "/run/cua-qmp"


class QemuDockerQmpTest(unittest.TestCase):
    def test_qmp_listens_on_the_unix_socket(self) -> None:
        for flavor in FLAVORS:
            with self.subTest(flavor):
                dockerfile = (QEMU_DOCKER / flavor / "Dockerfile").read_text(encoding="utf-8")
                self.assertEqual(
                    re.findall(r"^ENV ARGUMENTS=(.*)$", dockerfile, re.MULTILINE),
                    [f'"-qmp unix:{QMP_DIR}/qmp.sock,server=on,wait=off"'],
                )

    def test_nothing_puts_a_qemu_control_channel_on_the_network(self) -> None:
        channel = re.compile(
            r"-(?:qmp|qmp-pretty|monitor)[ =]+(?:tcp|telnet|websocket|udp):"
            r"|-chardev[ =]+(?:socket|udp),\S*\b(?:host|port)="
        )
        for path in QEMU_DOCKER.rglob("*"):
            if path.is_file():
                text = path.read_text(encoding="utf-8", errors="replace")
                self.assertIsNone(channel.search(text), path)

    def test_entrypoint_makes_the_directory_private_before_qemu_starts(self) -> None:
        for flavor in FLAVORS:
            with self.subTest(flavor), tempfile.TemporaryDirectory() as tmp:
                script = (QEMU_DOCKER / flavor / "src" / "entry.sh").read_text(encoding="utf-8")
                lines = script.splitlines()
                setup = f"install -d -m 0700 {QMP_DIR} || exit 1"
                self.assertIn(setup, lines)
                self.assertLess(lines.index(setup), lines.index("/usr/bin/tini -s /run/entry.sh &"))

                directory = os.path.join(tmp, "qmp")
                os.mkdir(directory)
                os.chmod(directory, 0o755)  # as a restarted container could find it
                subprocess.run(["bash", "-c", setup.replace(QMP_DIR, directory)], check=True)
                self.assertEqual(stat.S_IMODE(os.stat(directory).st_mode), 0o700)

    def test_entrypoints_parse(self) -> None:
        for flavor in FLAVORS:
            with self.subTest(flavor):
                entry = QEMU_DOCKER / flavor / "src" / "entry.sh"
                subprocess.run(["bash", "-n", str(entry)], check=True)


if __name__ == "__main__":
    unittest.main()
