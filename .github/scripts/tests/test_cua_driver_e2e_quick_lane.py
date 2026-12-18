"""The Cua Driver desktop E2E has a quick PR lane and a full lane after merge and at release.

Run: python3 .github/scripts/tests/test_cua_driver_e2e_quick_lane.py
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
WF = ROOT / ".github/workflows"
GATE = (WF / "e2e-cua-driver-release-gate.yml").read_text()
CD = (WF / "cd-rust-cua-driver.yml").read_text()


def job(text: str, name: str) -> str:
    m = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z0-9-]+:\n|\Z)", text, re.S | re.M)
    assert m, name
    return m.group(1)


class QuickLane(unittest.TestCase):
    def test_changed_files_read_in_part_count_as_unreadable(self):
        import os
        import subprocess
        import tempfile
        decide = job(GATE, "decide")
        helper = decide[decide.index("compare_files() {"):]
        helper = helper[:helper.index("\n          }\n") + len("\n          }\n")]
        def files(stub):
            with tempfile.TemporaryDirectory() as d:
                gh = Path(d) / "gh"
                gh.write_text("#!/bin/bash\n" + stub + "\n")
                gh.chmod(0o755)
                return subprocess.run(["bash", "-c", helper + 'compare_files a b'], capture_output=True, text=True,
                                      env={**os.environ, "PATH": f"{d}:{os.environ['PATH']}", "REPO": "o/r"},
                                      check=True).stdout.split()
        self.assertEqual(files("printf 'a.rs\\nb.rs\\n'"), ["a.rs", "b.rs"])
        # A page that fails after others printed, and a list the API cut off at 300, are not a file list.
        self.assertEqual(files("printf 'a.rs\\n'; exit 1"), [])
        self.assertEqual(files("seq 300"), [])
        self.assertEqual(len(files("seq 299")), 299)

    def test_release_please_skips_redundant_merge_queue_and_push_e2e(self):
        import os
        import subprocess
        import tempfile
        import yaml

        wf = yaml.safe_load(GATE)
        decide_step = next(s for s in wf["jobs"]["decide"]["steps"] if s.get("id") == "decide")
        script = decide_step["run"]

        def run_decide(event: str, *, commits: int, pr_head_repo: str = "o/r",
                       pr_head_ref: str = "release-please--branches--main--components--cua-driver-rs",
                       pr_labels: str = "", queue_ref: str = "refs/heads/gh-readonly-queue/main/pr-9748-abc"):
            with tempfile.TemporaryDirectory() as d:
                out_file = Path(d) / "github_output"
                out_file.touch()
                gh = Path(d) / "gh"
                gh.write_text(
                    "#!/bin/bash\n"
                    "case \"$*\" in\n"
                    "  *'/compare/'*'.total_commits'*) echo \"$STUB_COMMITS\" ;;\n"
                    "  *'/compare/'*) printf 'libs/cua-driver/rust/Cargo.toml\\n' ;;\n"
                    "  *'/commits/'*'/pulls'*) echo 9748 ;;\n"
                    "  *'/pulls/'*) printf '%s\\t%s\\t%s\\n' \"$STUB_HEAD_REPO\" \"$STUB_HEAD_REF\" \"$STUB_LABELS\" ;;\n"
                    "esac\n",
                    encoding="utf-8",
                )
                gh.chmod(0o755)
                env = {
                    **os.environ,
                    "PATH": f"{d}:{os.environ['PATH']}",
                    "GITHUB_OUTPUT": str(out_file),
                    "GITHUB_REF_NAME": "main",
                    "REPO": "o/r",
                    "EVENT": event,
                    "PUSH_BEFORE": "1111111",
                    "PUSH_AFTER": "2222222",
                    "QUEUE_BASE": "1111111",
                    "QUEUE_HEAD": "2222222",
                    "QUEUE_REF": queue_ref,
                    "STUB_COMMITS": str(commits),
                    "STUB_HEAD_REPO": pr_head_repo,
                    "STUB_HEAD_REF": pr_head_ref,
                    "STUB_LABELS": pr_labels,
                }
                res = subprocess.run(
                    ["bash", "-c", script], cwd=ROOT, env=env, capture_output=True, text=True, check=True
                )
                return dict(line.split("=", 1) for line in out_file.read_text().splitlines()), res.stdout

        # Solo Release Please PR in merge_group skips E2E (the tag gate runs all lanes).
        out, _ = run_decide("merge_group", commits=1)
        self.assertEqual(out["run"], "false")

        # Batched merge_group (2 commits), e2e-gate label, or non-RP branch still runs E2E.
        self.assertEqual(run_decide("merge_group", commits=2)[0]["run"], "true")
        self.assertEqual(run_decide("merge_group", commits=1, pr_labels="e2e-gate")[0]["run"], "true")
        self.assertEqual(run_decide("merge_group", commits=1, pr_head_ref="feat/driver")[0]["run"], "true")
        self.assertEqual(run_decide("merge_group", commits=1, pr_head_repo="fork/r")[0]["run"], "true")

        # Solo Release Please merge commit on push skips duplicate post-merge E2E; normal pushes still run.
        self.assertEqual(run_decide("push", commits=1)[0]["run"], "false")
        self.assertEqual(run_decide("push", commits=2)[0]["run"], "true")
        self.assertEqual(run_decide("push", commits=1, pr_head_ref="feat/driver")[0]["run"], "true")

    def test_release_gate_still_runs_every_lane_on_the_tag_sha(self):
        for wf in ("e2e-rust-linux.yml", "e2e-rust-windows.yml", "e2e-rust-macos.yml", "e2e-rust-standalone-browsers.yml"):
            self.assertIn(f"uses: ./.github/workflows/{wf}", CD)
        for name in ("e2e-linux", "e2e-windows", "e2e-macos", "e2e-standalone-browsers"):
            if re.search(rf"^  {name}:", CD, re.M):
                body = job(CD, name)
                self.assertNotIn("harness_filter", body)
                self.assertNotIn("quick", body)
                self.assertNotRegex(body, r"lane:\s")


if __name__ == "__main__":
    unittest.main()
