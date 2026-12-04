"""verify-macos.sh names the host macOS guest limit instead of a boot failure (#7627)."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / ".cursor/skills/verify-cua-driver/scripts/verify-macos.sh"
LIMIT = "blocked: host limit of 2 running macOS guests reached"


def vm(name: str, os_name: str = "macOS", status: str = "running") -> dict:
    return {"name": name, "os": os_name, "status": status}


class VerifyMacosGuestLimitTest(unittest.TestCase):
    def run_helper(
        self, vms: list[dict], *args: str, wrapper_run: str = "exit 0", vms_after_start: list[dict] | None = None
    ) -> tuple[subprocess.CompletedProcess, Path]:
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(subprocess.run, ["rm", "-rf", str(tmp)])
        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        calls = tmp / "calls"

        def tool(name: str, body: str) -> Path:
            path = bin_dir / name
            path.write_text(f"#!/bin/bash\n{body}\n", encoding="utf-8")
            path.chmod(0o755)
            return path

        tool("uname", "echo Darwin")
        (tmp / "vms.json").write_text(json.dumps(vms), encoding="utf-8")
        if vms_after_start is not None:
            # The guests `lume ls` reports once the wrapper has started its run.
            (tmp / "vms-after.json").write_text(json.dumps(vms_after_start), encoding="utf-8")
            wrapper_run = f'cp {tmp / "vms-after.json"} {tmp / "vms.json"}\n{wrapper_run}'
        tool("lume", f'[[ "$*" == "ls -f json" ]] && cat {tmp / "vms.json"}')
        wrapper = tool(
            "lume-e2e",
            f'echo "$*" >> {calls}\n[[ "$1" == --doctor ]] && exit 0\n{wrapper_run}',
        )
        source = tmp / "src"
        subprocess.run(["git", "init", "-q", str(source)], check=True)
        subprocess.run(
            ["git", "-C", str(source), "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"],
            check=True,
        )
        env = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}", "LUME_E2E": str(wrapper)}
        proc = subprocess.run(
            ["bash", str(SCRIPT), "--source", str(source), *args],
            capture_output=True, text=True, env=env, timeout=60,
        )
        return proc, calls

    def test_two_running_macos_guests_block_before_cloning(self) -> None:
        proc, calls = self.run_helper([vm("other-a"), vm("other-b"), vm("seed", status="stopped")], "full")
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn(f"{LIMIT} (other-a, other-b) before cloning", proc.stderr)
        self.assertEqual(calls.read_text().splitlines(), ["--doctor"])

    def test_doctor_reports_the_limit(self) -> None:
        proc, _ = self.run_helper([vm("other-a"), vm("other-b")], "doctor")
        self.assertEqual(proc.returncode, 2)
        self.assertIn(LIMIT, proc.stderr)

    def test_linux_guests_and_one_macos_guest_leave_a_slot(self) -> None:
        proc, calls = self.run_helper([vm("other-a"), vm("lin", "linux"), vm("lin2", "linux")], "full")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("blocked", proc.stderr)
        self.assertEqual(len(calls.read_text().splitlines()), 2)

    def test_virtualization_refusal_during_boot_names_the_limit(self) -> None:
        proc, _ = self.run_helper(
            [vm("other-a")],
            "full",
            wrapper_run="echo 'Failed in VM.run: The number of virtual machines exceeds the limit.'\n"
            "echo 'worker stopped during boot'; exit 1",
        )
        self.assertEqual(proc.returncode, 2)
        self.assertIn(f"{LIMIT} while the worker booted", proc.stderr)

    def test_stopped_during_boot_at_the_limit_names_the_limit(self) -> None:
        # A guest started outside run.lock took the last slot mid-run.
        proc, _ = self.run_helper(
            [vm("other-a")],
            "full",
            vms_after_start=[vm("other-a"), vm("other-b")],
            wrapper_run="echo 'worker stopped during boot'; exit 1",
        )
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn(f"{LIMIT} (other-a, other-b) when the worker stopped during boot", proc.stderr)

    def test_real_boot_failure_keeps_its_exit(self) -> None:
        proc, _ = self.run_helper([vm("other-a")], "full", wrapper_run="echo 'worker stopped during boot'; exit 1")
        self.assertEqual(proc.returncode, 1)
        self.assertNotIn("blocked", proc.stderr)


if __name__ == "__main__":
    unittest.main()
