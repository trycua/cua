"""Policy: hosted Linux runners get /dev/kvm through scripts/images/enable-kvm.sh.

Without KVM, QEMU falls back to TCG software emulation, which boots a desktop
image in 900-1300+ s on a hosted runner (the osworld containerdisk verify
timed out that way). Workflows must enable KVM with the udev-rule script, not
a one-off `chmod 666 /dev/kvm` that a later QEMU install can undo, and the
bench verify must require KVM on amd64 so a regression is an error, not a slow
timeout.
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
CHMOD = re.compile(r"chmod\s+(?:-\w+\s+)?(?:666|a\+rw|o\+rw)\s+/dev/kvm")
# The sandbox action is consumed by other repos, so it cannot call the script.
ALLOWED_CHMOD = {".github/actions/cua-sandbox/cua-sandbox.sh", "scripts/images/enable-kvm.sh"}


class EnableKvmPolicy(unittest.TestCase):
    def test_no_raw_chmod_of_dev_kvm(self):
        offenders = []
        files = list((ROOT / ".github/workflows").glob("*.yml")) + list((ROOT / "scripts").rglob("*.sh"))
        files += list((ROOT / ".github/actions").rglob("*"))
        for f in files:
            if not f.is_file():
                continue
            rel = f.relative_to(ROOT).as_posix()
            if rel in ALLOWED_CHMOD:
                continue
            for n, line in enumerate(f.read_text(errors="ignore").splitlines(), 1):
                if CHMOD.search(line):
                    offenders.append(f"{rel}:{n}: {line.strip()}")
        self.assertEqual(offenders, [], "use scripts/images/enable-kvm.sh instead of chmod /dev/kvm")


if __name__ == "__main__":
    unittest.main()
