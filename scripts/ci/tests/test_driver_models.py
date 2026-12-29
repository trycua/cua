"""Exercise the Driver model runner offline with controlled EveryState processes."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SKILL = Path(".cursor/skills/formally-verify-cua-driver")
SOURCE = Path(__file__).resolve().parents[3] / SKILL
SUCCESS = '{"status":"ok","queue":0,"distinct":5}'
INVARIANT = '{"status":"invariant","name":"R1","distinct":3,"trace":[{"state":{}}]}'
TEMPORAL = '{"status":"liveness","distinct":2,"trace":[{"state":{}}]}'


class ModelRunner(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="model test ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.skill = self.root / SKILL
        shutil.copytree(SOURCE / "scripts", self.skill / "scripts")
        self.rows = []
        self.binary = self.executable(
            "everystate",
            """
            test "$1" = -json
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

    def row(self, output, code, expected, config="", *, crate="", cfg="one.cfg"):
        directory = self.root / "libs/cua-driver/rust/crates" / crate if crate else self.skill
        models = directory / "models"
        models.mkdir(parents=True, exist_ok=True)
        (models / "machine.tla").touch()
        (models / cfg).write_text(config)
        (models / f"{cfg}.output").write_text(output + "\n")
        (models / f"{cfg}.status").write_text(str(code))
        self.rows.append(f"{crate + '/' if crate else ''}machine.tla\t{cfg}\t{expected}")
        return models

    def check(self, code, *args, seconds="3", **env):
        # No trailing LF, so a line-oriented reader must process the last row.
        (self.skill / "models.tsv").write_text("\n".join(self.rows))
        result = subprocess.run(
            ["bash", self.skill / "scripts/check-models.sh", *args],
            cwd=self.root,
            env=dict(
                os.environ,
                TMPDIR=str(self.root),
                EVERYSTATE=str(self.binary),
                HOME=str(self.root),
                PATH=f"{self.root}:{os.environ['PATH']}",
                EVERYSTATE_SECONDS=seconds,
            )
            | env,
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
        output = Path(report.split("EveryState output: ")[1].strip())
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
        for output, code, expected in (
            (SUCCESS, 2, "pass"),
            (SUCCESS[:-1], 0, "pass"),
            (SUCCESS.replace('"queue":0', '"queue":1'), 0, "pass"),
            (INVARIANT[:-1], 12, "R1"),
            (INVARIANT.replace('[{"state":{}}]', "true"), 12, "R1"),
            (INVARIANT.replace('[{"state":{}}]', "[{}]"), 12, "R1"),
            (INVARIANT, 0, "R1"),
            (INVARIANT, 255, "R1"),
            (INVARIANT, 12, "R2"),
            (INVARIANT.replace("R1", "R3"), 12, "R3"),
            (INVARIANT.replace("R1", "pass"), 12, "pass"),
            (TEMPORAL, 12, "P"),
            (TEMPORAL + "\n" + INVARIANT, 13, "P"),
            (SUCCESS + "\n" + INVARIANT, 0, "pass"),
            (SUCCESS + "\nError: evaluation failed", 0, "pass"),
            ("", 0, "pass"),
            ('{"status":"setup-error"}', 1, "error"),
        ):
            with self.subTest(output=output, code=code, expected=expected):
                self.rows.clear()
                self.row(output, code, expected, "INVARIANTS R1 R2 pass\nPROPERTY P")
                self.assertIn("FAIL ", self.check(1))

    def test_binary_lookup(self):
        self.row(SUCCESS, 0, "pass")
        self.check(0, EVERYSTATE="")
        cache = self.root / ".cache/zstack/everystate-test/bin"
        cache.mkdir(parents=True)
        self.binary.rename(cache / "everystate")
        self.check(0, EVERYSTATE="", PATH="/usr/bin:/bin")
        self.assertIn("EVERYSTATE", self.check(2))

    def test_named_temporal_result_must_match(self):
        self.row(TEMPORAL.replace("{", '{"name":"P",', 1), 13, "P", "PROPERTIES Q P")
        self.check(0)
        self.rows.clear()
        self.row(TEMPORAL.replace("{", '{"name":"Q",', 1), 13, "P", "PROPERTY P")
        self.check(1)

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
        self.assertIn("EVERYSTATE_SECONDS", self.check(2, seconds="0"))
        for bad in ("\tone.cfg\tpass", "machine.tla\t../models/one.cfg\tpass"):
            self.rows = [bad]
            self.assertIn("invalid models.tsv", self.check(2))
