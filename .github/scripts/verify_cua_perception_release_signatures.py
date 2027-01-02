#!/usr/bin/env python3
"""Verify the macOS binaries inside a Cua Perception release archive.

Run on macOS, on the exact archive that the release publishes. Every Mach-O file
in it, which must include the worker and ONNX Runtime, needs a hardened-runtime
Developer ID signature from the pinned team and a notarization ticket. Releases
up to 0.2.4 shipped a worker with only the linker's ad hoc signature.

The command exits non-zero with every failure listed when any check fails.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import sys
import tempfile
from typing import Sequence

from verify_cua_driver_release_signatures import (
    RELEASE_TEAM_ID,
    Report,
    Runner,
    bare_macho_files,
    check_bare_notarized,
    check_developer_id_signature,
    extract_tar,
    run_command,
)

REQUIRED_FILES = frozenset({"bin/cua-perception", "runtime/libonnxruntime.dylib"})


def verify_archive(
    archive: Path, team_id: str = RELEASE_TEAM_ID, *, run: Runner = run_command
) -> Report:
    report = Report()
    with tempfile.TemporaryDirectory(prefix="cua-perception-signatures-") as scratch:
        root = Path(scratch)
        if not extract_tar(archive, root, run):
            report.fail(f"{archive.name}: could not be extracted")
            return report
        for name in sorted(bare_macho_files(root) | REQUIRED_FILES):
            label = f"{archive.name}:{name}"
            path = root / name
            if not path.is_file():
                report.fail(f"{label} is missing")
            elif check_developer_id_signature(path, label, team_id, run, report, deep=False):
                check_bare_notarized(path, label, run, report)
    return report


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("archive", type=Path)
    args = parser.parse_args(argv)
    report = verify_archive(args.archive)
    for failure in report.failures:
        print(
            f"::error title=Cua Perception release signature::{failure.splitlines()[0]}",
            file=sys.stderr,
        )
    return 1 if report.failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
