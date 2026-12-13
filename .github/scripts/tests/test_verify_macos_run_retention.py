"""Retention for the macOS Lume verify lane's run store (#7792)."""

import json
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SKILL = ROOT / ".cursor/skills/verify-cua-driver"
PRUNE = SKILL / "scripts/prune-macos-runs.sh"

OLD = time.time() - 30 * 86400
CITED_SHA = "c" * 40
HEAD_SHA = "d" * 40
SHORT_CITED_SHA = "e" * 40

FAKE_GH = """#!/usr/bin/env bash
[[ -n "${FAKE_GH_FAIL:-}" ]] && exit 1
case "$1" in
  pr) printf '%s\\n' "$FAKE_GH_PRS" ;;
  issue) printf '%s\\n' "$FAKE_GH_ISSUES" ;;
esac
"""


class PruneMacosRunsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        base = Path(self.tmp.name)
        self.runs = base / "runs"
        self.runs.mkdir()
        bin_dir = base / "bin"
        bin_dir.mkdir()
        gh = bin_dir / "gh"
        gh.write_text(FAKE_GH, encoding="utf-8")
        gh.chmod(0o755)
        self.env = {
            **os.environ,
            "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
            "FAKE_GH_PRS": f"{HEAD_SHA}\nSee runs/cited-by-dir for the evidence.",
            "FAKE_GH_ISSUES": f"Verified at {CITED_SHA}.\nShort {SHORT_CITED_SHA[:7]} passed.",
        }
        self.env.pop("CUA_LUME_E2E_RETENTION_DAYS", None)

    def run_dir(self, name, *, sha="a" * 40, result=True, lock=False, old=False, evidence=True):
        run = self.runs / name
        (run / "evidence/source").mkdir(parents=True)
        (run / "evidence/runner.log").write_text("log", encoding="utf-8")
        (run / "evidence.tar").write_text("tar", encoding="utf-8")
        (run / "source.tar").write_text("tar", encoding="utf-8")
        if not evidence:
            (run / "evidence/runner.log").unlink()
            (run / "evidence/source").rmdir()
        if lock:
            (run / "run.lock").write_text("123", encoding="utf-8")
        if result:
            path = run / "result.json"
            path.write_text(json.dumps({"sha": sha, "status": "passed"}), encoding="utf-8")
            if old:
                os.utime(path, (OLD, OLD))
        return run

    def prune(self, *args):
        return subprocess.run(
            ["bash", str(PRUNE), *args, str(self.runs)],
            env=self.env,
            capture_output=True,
            text=True,
            check=True,
        )

    @staticmethod
    def contents(run):
        return sorted(p.relative_to(run).as_posix() for p in run.rglob("*"))

    def test_running_and_uncollected_runs_are_never_touched(self) -> None:
        locked = self.run_dir("locked", lock=True, old=True)
        uncollected = self.run_dir("uncollected", result=False)
        before = (self.contents(locked), self.contents(uncollected))
        self.prune()
        self.assertEqual((self.contents(locked), self.contents(uncollected)), before)

    def test_recent_collected_run_keeps_one_evidence_copy_and_no_source(self) -> None:
        run = self.run_dir("recent")
        self.prune()
        self.assertEqual(
            self.contents(run),
            ["evidence", "evidence/runner.log", "evidence/source", "result.json"],
        )

    def test_evidence_tar_stays_when_it_is_the_only_copy(self) -> None:
        run = self.run_dir("tar-only", evidence=False)
        (run / "evidence").rmdir()
        self.prune()
        self.assertEqual(self.contents(run), ["evidence.tar", "result.json"])

    def test_empty_extracted_evidence_does_not_replace_the_tar(self) -> None:
        run = self.run_dir("empty-evidence", evidence=False)
        self.prune()
        self.assertEqual(self.contents(run), ["evidence", "evidence.tar", "result.json"])

    def test_symlinked_run_dir_is_not_followed(self) -> None:
        outside = Path(self.tmp.name) / "outside"
        (outside / "evidence").mkdir(parents=True)
        (outside / "evidence/runner.log").write_text("log", encoding="utf-8")
        (outside / "source.tar").write_text("tar", encoding="utf-8")
        (outside / "result.json").write_text("{}", encoding="utf-8")
        os.utime(outside / "result.json", (OLD, OLD))
        (self.runs / "linked").symlink_to(outside)
        before = self.contents(outside)
        self.prune()
        self.assertEqual(self.contents(outside), before)

    def test_old_runs_keep_only_result_json_unless_cited(self) -> None:
        old = self.run_dir("old", old=True)
        (old / ".hidden").write_text("x", encoding="utf-8")
        cited = [
            self.run_dir("cited-by-dir", old=True),
            self.run_dir("cited-by-sha", sha=CITED_SHA, old=True),
            self.run_dir("cited-by-short-sha", sha=SHORT_CITED_SHA, old=True),
            self.run_dir("open-pr-head", sha=HEAD_SHA, old=True),
        ]
        self.prune()
        self.assertEqual(self.contents(old), ["result.json"])
        for run in cited:
            self.assertEqual(
                self.contents(run),
                ["evidence", "evidence/runner.log", "evidence/source", "result.json"],
                run.name,
            )

    def test_retention_age_is_configurable(self) -> None:
        run = self.run_dir("old", old=True)
        self.prune("--days", "60")
        self.assertIn("evidence/runner.log", self.contents(run))
        self.prune("--days", "7")
        self.assertEqual(self.contents(run), ["result.json"])

    def test_no_age_pruning_when_github_cannot_be_read(self) -> None:
        self.env["FAKE_GH_FAIL"] = "1"
        run = self.run_dir("old", old=True)
        result = self.prune()
        self.assertIn("no run is pruned for age", result.stderr)
        self.assertEqual(
            self.contents(run),
            ["evidence", "evidence/runner.log", "evidence/source", "result.json"],
        )

    def test_dry_run_removes_nothing(self) -> None:
        run = self.run_dir("old", old=True)
        before = self.contents(run)
        result = self.prune("--dry-run")
        self.assertIn(f"would remove {run}/source.tar", result.stdout)
        self.assertEqual(self.contents(run), before)

    def test_missing_store_is_not_an_error(self) -> None:
        self.runs.rmdir()
        self.assertIn("no run store", self.prune().stdout)


class VerifyMacosWiringTests(unittest.TestCase):
    def test_runs_prune_before_doctor_and_doc_states_policy(self) -> None:
        helper = (SKILL / "scripts/verify-macos.sh").read_text(encoding="utf-8")
        self.assertIn('[[ "$MODE" == doctor ]] || "$PRUNE" "$RUNS" || echo', helper)
        self.assertLess(helper.index('"$PRUNE" "$RUNS" ||'), helper.index('"$LUME_E2E" --doctor'))
        doc = (SKILL / "macos-lume.md").read_text(encoding="utf-8")
        self.assertIn("**Run store retention.**", doc)
        self.assertIn("$H prune --dry-run", doc)


if __name__ == "__main__":
    unittest.main()
