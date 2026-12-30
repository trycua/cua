"""scripts/cli-cast: no secret reaches a cast, and no file outside the scratch project is touched."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

CAST = Path(__file__).resolve().parents[2] / "cli-cast"
# Assembled here so no key-shaped text sits in the repository.
KEYS = ["sk-ant-" + "a1" * 12, "sk-" + "proj-" + "Ab_9-" * 6, "github" + "_pat_" + "A1b2_" * 6, "ghp" + "_" + "a1" * 12]
# (the prefix the placeholder keeps, a key)
MORE_KEYS = [("AKIA", "AKIA" + "A1B2" * 4), ("ASIA", "ASIA" + "A1B2" * 4), ("xoxb-", "xoxb" + "-123456789012-" + "a1B2" * 6),
             ("xapp-", "xapp" + "-1-A012345-" + "a1" * 12), ("glpat-", "glpat" + "-" + "a1B2_" * 4),
             ("hf_", "hf" + "_" + "aB" * 17), ("AIza", "AIza" + "a1B2_" * 7)]


@unittest.skipIf(os.name == "nt", "the recorder needs a pty")
class Cast(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()

    def record(self, child: str, *args: str, home: str = "/nonexistent-home") -> str:
        """The cast of a python child, recorded by the real record.py."""
        program = self.root / "child.py"
        program.write_text("import sys, time\ndef out(b):\n    sys.stdout.buffer.write(b); sys.stdout.flush(); time.sleep(0.1)\n" + child + "out(b'END')\n")
        script = self.root / "script.json"
        script.write_text(json.dumps({"name": "t", "steps": [{"expect": "END", "timeout": 30}], "cmd": [sys.executable, str(program), *args]}))
        cast = self.root / "t.cast"
        subprocess.run([sys.executable, str(CAST / "record.py"), "--script", str(script), "--out", str(cast), "--idle-cap", "0.1",
                        "--cwd", str(self.root)], check=True, capture_output=True, timeout=60, env={**os.environ, "HOME": home})
        return cast.read_text(encoding="utf-8")

    def drawn(self, cast: str) -> str:
        events = [json.loads(line) for line in cast.splitlines()[1:]]
        return "".join(data for _, kind, data in events if kind == "o")

    def test_a_secret_split_across_reads_is_scrubbed(self) -> None:
        body = "".join(f"out(b'<{key[:9]}'); out(b'{key[9:]}>')\n" for key in KEYS)
        drawn = self.drawn(self.record(body))
        for key in KEYS:
            self.assertNotIn(key[9:], drawn)
        self.assertEqual(drawn.count("REDACTED>"), len(KEYS))

    def test_cloud_and_service_keys_are_scrubbed(self) -> None:
        drawn = self.drawn(self.record("".join(f"out(b'<{key}>')\n" for _, key in MORE_KEYS)))
        for prefix, key in MORE_KEYS:
            with self.subTest(prefix):
                self.assertNotIn(key[len(prefix):], drawn)
                self.assertIn(f"<{prefix}REDACTED", drawn)

    def test_a_character_split_across_reads_survives(self) -> None:
        drawn = self.drawn(self.record("out(b'[\\xe2\\x94'); out(b'\\x80]')\n"))
        self.assertIn("[\u2500]", drawn)

    def test_the_header_is_scrubbed(self) -> None:
        cast = self.record("out(b'x')\n", KEYS[0], home=str(self.root))
        self.assertNotIn(KEYS[0], cast)
        self.assertNotIn(str(self.root), cast)
        self.assertTrue(json.loads(cast.splitlines()[0])["cua_cwd"].endswith("/operator"))

    def test_a_missing_project_records_nothing(self) -> None:
        script = self.root / "script.json"
        script.write_text(json.dumps({"steps": [], "cmd": [sys.executable]}))
        got = subprocess.run([sys.executable, str(CAST / "record.py"), "--script", str(script), "--idle-cap", "0.1",
                              "--out", str(self.root / "t.cast"), "--cwd", str(self.root / "gone")], capture_output=True, timeout=60)
        self.assertNotEqual(got.returncode, 0)
        self.assertFalse((self.root / "t.cast").exists())

    def test_scrub_cleans_a_split_secret_in_an_existing_cast(self) -> None:
        cast = self.root / "old.cast"
        rows = [{"version": 2, "cua_cwd": str(self.root / "p")}, [0.1, "o", KEYS[0][:9]], [0.2, "i", "y"], [0.3, "o", KEYS[0][9:] + "!"]]
        cast.write_text("".join(json.dumps(row) + "\n" for row in rows))
        subprocess.run([sys.executable, str(CAST / "scrub.py"), str(cast)], check=True, capture_output=True, timeout=60,
                       env={**os.environ, "HOME": str(self.root)})
        text = cast.read_text()
        self.assertNotIn(KEYS[0][9:], text)
        self.assertNotIn(str(self.root), text)
        self.assertEqual([json.loads(line)[2] for line in text.splitlines()[1:]], ["sk-ant-REDACTED", "y", "!"])

    def test_scrub_reads_every_character_the_recorder_writes(self) -> None:
        cast = self.root / "old.cast"
        drawn = "a\u2028b\u2029c\x85d"  # line ends to str.splitlines(), not to JSON
        rows = [{"version": 2}, [0.1, "o", drawn], [0.2, "o", KEYS[0]]]
        cast.write_text("".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows), encoding="utf-8")
        subprocess.run([sys.executable, str(CAST / "scrub.py"), str(cast)], check=True, capture_output=True, timeout=60)
        text = cast.read_text(encoding="utf-8")
        self.assertNotIn(KEYS[0], text)
        self.assertEqual(json.loads(text.split("\n")[1])[2], drawn)


@unittest.skipIf(os.name == "nt", "a bash developer tool")
class RecordAll(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.tool = self.root / "tool/scripts/cli-cast"
        (self.tool / "scripts").mkdir(parents=True)
        shutil.copy2(CAST / "record-all.sh", self.tool / "record-all.sh")
        (self.tool / "scripts/claude-a.json").write_text("{}")
        (self.tool / "record.py").write_text("")  # records nothing, successfully
        self.repo = self.root / "repo"
        (self.repo / "sub").mkdir(parents=True)
        self.git("init", "-q")
        (self.repo / "tracked").write_text("committed")
        self.git("add", "tracked")
        self.git("-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false", "-c", "core.hooksPath=/dev/null",
                 "commit", "-qm", "init")
        (self.repo / "tracked").write_text("changed")
        (self.repo / "untracked").write_text("only copy")
        (self.repo / "sub/untracked").write_text("only copy")

    def git(self, *args: str) -> None:
        subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True)

    def run_all(self, project: Path) -> int:
        return subprocess.run(["bash", str(self.tool / "record-all.sh"), str(project)], cwd=self.repo, capture_output=True, timeout=60).returncode

    def test_a_missing_project_deletes_nothing_in_the_callers_directory(self) -> None:
        self.assertNotEqual(self.run_all(self.root / "gone"), 0)
        self.assertTrue((self.repo / "untracked").exists())

    def test_a_folder_inside_another_repository_is_refused(self) -> None:
        self.assertNotEqual(self.run_all(self.repo / "sub"), 0)
        self.assertTrue((self.repo / "sub/untracked").exists())

    def test_a_scratch_checkout_is_reset_after_each_recording(self) -> None:
        self.assertEqual(self.run_all(self.repo), 0)
        self.assertEqual((self.repo / "tracked").read_text(), "committed")
        self.assertFalse((self.repo / "untracked").exists())


if __name__ == "__main__":
    unittest.main()
