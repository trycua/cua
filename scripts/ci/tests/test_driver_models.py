"""Exercise the Driver model runner offline with controlled TLC processes."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SKILL = Path(".cursor/skills/formally-verify-cua-driver")
SOURCE = Path(__file__).resolve().parents[3] / SKILL
SUCCESS = "Model checking completed. No error has been found."
INVARIANT = "Error: Invariant R1 is violated."
TEMPORAL = "Error: Temporal properties were violated."
DONE = "Finished in 00s at (2026-01-01 00:00:00)"


class ModelRunner(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="model test ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.skill = self.root / SKILL
        shutil.copytree(SOURCE / "scripts", self.skill / "scripts")
        self.rows = []
        # Test the public wrapper without a network, a JRE or the pinned jar.
        (self.root / "stub.jar").touch()
        self.executable("sha256sum", "echo 936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88")
        self.java = self.executable(
            "java",
            """
            if [ "$1" = -version ]; then exit 0; fi
            while [ "$1" != -config ]; do shift; done
            cat "$2.output"
            if [ -f "$2.hang" ]; then
                trap '' TERM
                exec sleep 30
            fi
            exit "$(cat "$2.status")"
        """,
        )

    def executable(self, name, script):
        path = self.root / name
        path.write_text("#!/bin/sh\nset -eu\n" + script + "\n")
        path.chmod(0o755)
        return path

    def row(self, output, code, expected, config="", *, crate="", cfg="one.cfg", finished=True):
        directory = self.root / "libs/cua-driver/rust/crates" / crate if crate else self.skill
        models = directory / "models"
        models.mkdir(parents=True, exist_ok=True)
        (models / "machine.tla").touch()
        (models / cfg).write_text(config)
        (models / f"{cfg}.output").write_text(output + "\n" + (DONE if finished else "") + "\n")
        (models / f"{cfg}.status").write_text(str(code))
        self.rows.append(f"{crate + '/' if crate else ''}machine.tla\t{cfg}\t{expected}")
        return models

    def check(self, code, *args, seconds="3"):
        # No trailing LF, so a line-oriented reader must process the last row.
        (self.skill / "models.tsv").write_text("\n".join(self.rows))
        result = subprocess.run(
            ["bash", self.skill / "scripts/check-models.sh", *args],
            cwd=self.root,
            env=dict(
                os.environ,
                TMPDIR=str(self.root),
                JAVA=str(self.java),
                PATH=f"{self.root}:{os.environ['PATH']}",
                TLA2TOOLS=str(self.root / "stub.jar"),
                TLC_SECONDS=seconds,
            ),
            capture_output=True,
            text=True,
            timeout=8,
        )
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        return result.stdout + result.stderr

    def test_distinct_logs_and_continue_after_failure(self):
        self.row(SUCCESS, 2, "pass")
        self.row(INVARIANT, 12, "R1", "INVARIANTS R1 R2", crate="platform-linux")
        report = self.check(1)
        self.assertEqual(report.count("FAIL "), 1)
        self.assertIn("ok ", report)
        output = Path(report.split("TLC output: ")[1].strip())
        self.assertCountEqual(
            [p.read_text().splitlines()[0] for p in output.glob("*.out")],
            [SUCCESS, INVARIANT],
        )

    def test_filter_and_no_matches(self):
        self.row("", 0, "pass")
        self.row(SUCCESS, 0, "pass", crate="cua-driver", cfg="selected.cfg")
        self.assertIn("selected.cfg", self.check(0, "lect"))
        self.assertIn("no row", self.check(2, "absent"))

    def test_status_and_config_must_match_one_complete_verdict(self):
        for output, code, expected, finished in (
            (SUCCESS, 2, "pass", True),
            (SUCCESS, 0, "pass", False),
            (SUCCESS + "\nFinished in 00", 0, "pass", False),
            (INVARIANT, 12, "R1", False),
            (INVARIANT, 0, "R1", True),
            (INVARIANT, 255, "R1", True),
            (INVARIANT, 12, "R2", True),
            (INVARIANT.replace("R1", "R3"), 12, "R3", True),
            (INVARIANT.replace("R1", "pass"), 12, "pass", True),
            (TEMPORAL, 12, "P", True),
            (TEMPORAL + "\n" + INVARIANT, 13, "P", True),
            (SUCCESS + "\n" + INVARIANT, 0, "pass", True),
            (SUCCESS + "\nError: evaluation failed", 0, "pass", True),
            ("", 0, "pass", True),
            ("Error: failure", 1, "error", True),
        ):
            with self.subTest(output=output, code=code, expected=expected, finished=finished):
                self.rows.clear()
                self.row(output, code, expected, "INVARIANTS R1 R2 pass\nPROPERTY P", finished=finished)
                self.assertIn("FAIL ", self.check(1))

    def test_temporal_result_requires_one_property(self):
        for config, code in (
            ("  PROPERTY\n  P \\* only", 0),
            ("PROPERTIES P\nINVARIANT R1", 0),
            ("PROPERTIES P Q", 1),
            ("PROPERTIES P\n  Q", 1),
            ("PROPERTIES P\nPROPERTY Q", 1),
            ("\\* PROPERTY P", 1),
            ("PROPERTY Q", 1),
        ):
            with self.subTest(config=config):
                self.rows.clear()
                self.row(TEMPORAL, 13, "P", config)
                self.check(code)

    def test_timeout_overrides_success_even_if_term_ignored(self):
        models = self.row(SUCCESS, 0, "pass")
        (models / "one.cfg.hang").touch()
        self.assertIn("timed out", self.check(1, seconds="1"))

    def test_invalid_setup(self):
        self.row(SUCCESS, 0, "pass")
        self.assertIn("TLC_SECONDS", self.check(2, seconds="0"))
        for bad in ("\tone.cfg\tpass", "machine.tla\t../models/one.cfg\tpass"):
            self.rows = [bad]
            self.assertIn("invalid models.tsv", self.check(2))
