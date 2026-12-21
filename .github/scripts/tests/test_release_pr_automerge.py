"""Unit tests for .github/scripts/release_pr_automerge.py (CUA-3559). Offline: gh is mocked."""

import datetime as dt
import importlib.util
import json
import sys
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / ".github/scripts"))
SPEC = importlib.util.spec_from_file_location("release_pr_automerge", ROOT / ".github/scripts/release_pr_automerge.py")
rp = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rp)

NOW = dt.datetime(2026, 11, 5, 20, 0, tzinfo=dt.timezone.utc)


def pr(number=1, ref="release-please--branches--main--components--cua-sdk", owner="trycua", labels=(), auto=None, draft=False):
    return {
        "number": number,
        "title": "chore(main): release cua-sdk 1.0.0",
        "headRefName": ref,
        "headRepositoryOwner": {"login": owner},
        "isDraft": draft,
        "labels": [{"name": name} for name in labels],
        "autoMergeRequest": auto,
        "headRefOid": "a" * 40,
    }


def gate(conclusion, completed):
    return {"name": "ci-gate", "conclusion": conclusion, "completed_at": completed}


class WhichPrsCount(unittest.TestCase):
    def test_release_branch_from_this_repo(self):
        self.assertTrue(rp.is_release_pr(pr(), "trycua/cua"))

    def test_fork_branch_with_the_same_name_is_ignored(self):
        self.assertFalse(rp.is_release_pr(pr(owner="someone"), "trycua/cua"))

    def test_ordinary_branch_and_draft_are_ignored(self):
        self.assertFalse(rp.is_release_pr(pr(ref="fix/thing"), "trycua/cua"))
        self.assertFalse(rp.is_release_pr(pr(draft=True), "trycua/cua"))


class Reconcile(unittest.TestCase):
    def test_enables_squash_auto_merge(self):
        with mock.patch.object(rp, "gh") as gh:
            rp.reconcile(pr(7), "trycua/cua")
        gh.assert_called_once_with("pr", "merge", "7", "--repo", "trycua/cua", "--auto", "--squash")

    def test_already_on_is_left_alone(self):
        with mock.patch.object(rp, "gh") as gh:
            rp.reconcile(pr(auto={"mergeMethod": "SQUASH"}), "trycua/cua")
        gh.assert_not_called()

    def test_hold_never_enables_and_switches_off(self):
        with mock.patch.object(rp, "gh") as gh:
            rp.reconcile(pr(labels=["hold"]), "trycua/cua")
            gh.assert_not_called()
            rp.reconcile(pr(5, labels=["hold"], auto={"mergeMethod": "SQUASH"}), "trycua/cua")
        gh.assert_called_once_with("pr", "merge", "5", "--repo", "trycua/cua", "--disable-auto")


class StaleGreen(unittest.TestCase):
    def test_green_for_more_than_six_hours_alerts(self):
        with mock.patch.object(rp, "gh", return_value='{"check_runs": [{"name": "ci-gate", "conclusion": "success", "completed_at": "2026-11-05T13:00:00Z"}]}'):
            alerts = rp.stale_alerts([pr(9)], "trycua/cua", 6, NOW)
        self.assertEqual(len(alerts), 1)
        self.assertEqual(alerts[0]["labels"]["alertname"], "ReleasePRStuck")
        self.assertEqual(alerts[0]["labels"]["pr"], "9")
        self.assertEqual(alerts[0]["startsAt"], "2026-11-05T19:00:00Z")

    def test_recent_red_or_held_does_not_alert(self):
        recent = '{"check_runs": [{"name": "ci-gate", "conclusion": "success", "completed_at": "2026-11-05T18:00:00Z"}]}'
        red = '{"check_runs": [{"name": "ci-gate", "conclusion": "failure", "completed_at": "2026-11-05T01:00:00Z"}]}'
        old = '{"check_runs": [{"name": "ci-gate", "conclusion": "success", "completed_at": "2026-11-05T01:00:00Z"}]}'
        for body in (recent, red):
            with mock.patch.object(rp, "gh", return_value=body):
                self.assertEqual(rp.stale_alerts([pr()], "trycua/cua", 6, NOW), [])
        with mock.patch.object(rp, "gh", return_value=old):
            self.assertEqual(rp.stale_alerts([pr(labels=["hold"])], "trycua/cua", 6, NOW), [])

    def test_latest_gate_run_wins(self):
        runs = [gate("success", "2026-11-05T01:00:00Z"), gate("failure", "2026-11-05T05:00:00Z")]
        self.assertIsNone(rp.gate_green_since(runs))


class BodyGuard(unittest.TestCase):
    def run_guard(self, check_rc, repair_rc, pr_obj=None):
        calls = []

        def fake_run(cmd, **kw):
            calls.append(cmd[2])
            rc = check_rc if cmd[2] == "check" else repair_rc
            return mock.Mock(returncode=rc, stdout="fixed body")

        with mock.patch.object(rp, "gh", return_value="{}") as gh, mock.patch.object(rp.subprocess, "run", fake_run):
            try:
                out = rp.reconcile(pr_obj or pr(3), "trycua/cua", "guard.cjs")
            except rp.BadReleaseBody as bad:
                out = bad
        return out, calls, gh

    def test_good_body_goes_on_to_auto_merge(self):
        out, calls, gh = self.run_guard(0, 1)
        self.assertEqual(calls, ["check"])
        gh.assert_called_with("pr", "merge", "3", "--repo", "trycua/cua", "--auto", "--squash")

    def test_misplaced_heading_is_repaired_then_merged(self):
        out, calls, gh = self.run_guard(1, 0)
        self.assertEqual(calls, ["check", "repair"])
        edits = [c.args for c in gh.call_args_list if c.args[:2] == ("pr", "edit")]
        self.assertEqual(len(edits), 1)
        gh.assert_called_with("pr", "merge", "3", "--repo", "trycua/cua", "--auto", "--squash")

    def test_unrepairable_body_never_auto_merges_and_switches_it_off(self):
        out, calls, gh = self.run_guard(1, 1, pr(3, auto={"mergeMethod": "SQUASH"}))
        self.assertIsInstance(out, rp.BadReleaseBody)
        gh.assert_called_with("pr", "merge", "3", "--repo", "trycua/cua", "--disable-auto")
        self.assertNotIn("--auto", gh.call_args.args)

    def test_unrepairable_body_fails_the_run(self):
        with mock.patch.object(rp, "open_release_prs", return_value=[pr(3)]), mock.patch.object(
            rp, "reconcile", side_effect=rp.BadReleaseBody("bad")
        ):
            self.assertEqual(rp.main(["--repo", "trycua/cua", "--guard", "g.cjs"]), 1)

    def test_hold_skips_the_guard(self):
        with mock.patch.object(rp, "gh"), mock.patch.object(rp, "body_guard") as bg:
            rp.reconcile(pr(labels=["hold"]), "trycua/cua", "guard.cjs")
        bg.assert_not_called()


class Wiring(unittest.TestCase):
    def test_workflow_checks_bodies_on_every_edit(self):
        text = (ROOT / ".github/workflows/release-pr-auto-merge.yml").read_text()
        self.assertIn("synchronize, edited,", text)
        self.assertIn("--guard .github/scripts/release_please_tag_guard.cjs", text)


CONFIG = {
    "packages": {
        "libs/cua-driver": {
            "component": "cua-driver-rs",
            "exclude-paths": ["libs/cua-driver/docs", "libs/cua-driver/python"],
        },
        "libs/lume": {"component": "lume"},
    }
}
DRIVER = "release-please--branches--main--components--cua-driver-rs"
WINDOW = NOW.replace(hour=16)


def compare(*files):
    return json.dumps({"ahead_by": len(files), "files": [{"filename": f} for f in files]})


class StaleReleaseBranch(unittest.TestCase):
    """cua-driver-rs 0.41.5: #6834 merged 13 s after #6766, so its changelog missed #6766."""

    def test_new_component_commit_on_main_holds_auto_merge_off(self):
        with mock.patch.object(rp, "gh", return_value=compare("libs/cua-driver/rust/crates/x.rs")) as gh:
            out = rp.reconcile(pr(9, ref=DRIVER, auto={"mergeMethod": "SQUASH"}), "trycua/cua", config=CONFIG, now=WINDOW)
        self.assertIn("stale", out)
        gh.assert_called_with("pr", "merge", "9", "--repo", "trycua/cua", "--disable-auto")

    def test_stale_pr_never_gets_auto_merge_enabled(self):
        with mock.patch.object(rp, "gh", return_value=compare("libs/cua-driver/rust/a.rs")) as gh:
            rp.reconcile(pr(9, ref=DRIVER), "trycua/cua", config=CONFIG, now=WINDOW)
        for call in gh.call_args_list:
            self.assertNotIn("--auto", call.args)

    def test_other_component_and_excluded_paths_do_not_count(self):
        with mock.patch.object(rp, "gh", side_effect=[compare("libs/lume/a.swift", "libs/cua-driver/docs/a.md", "libs/cua-driver/python/b.py"), ""]) as gh:
            out = rp.reconcile(pr(9, ref=DRIVER), "trycua/cua", config=CONFIG, now=WINDOW)
        self.assertIn("auto-merge", out)
        gh.assert_called_with("pr", "merge", "9", "--repo", "trycua/cua", "--auto", "--squash",
                              "--match-head-commit", "a" * 40)

    def test_release_tooling_change_counts(self):
        self.assertEqual(rp.stale_files([".github/scripts/release_attribution.py"], ["libs/cua-driver"], []), [".github/scripts/release_attribution.py"])

    def test_up_to_date_branch_is_enabled(self):
        with mock.patch.object(rp, "gh", side_effect=[compare(), ""]) as gh:
            rp.reconcile(pr(9, ref=DRIVER), "trycua/cua", config=CONFIG, now=WINDOW)
        gh.assert_called_with("pr", "merge", "9", "--repo", "trycua/cua", "--auto", "--squash",
                              "--match-head-commit", "a" * 40)

    def test_workflow_sweeps_on_every_main_push(self):
        flow = (ROOT / ".github/workflows/release-pr-auto-merge.yml").read_text()
        self.assertIn("push:\n    branches: [main]", flow)


class ReleaseHoldLabel(unittest.TestCase):
    def test_release_hold_label_blocks_enable_and_disables_auto_merge(self):
        with mock.patch.object(rp, "gh") as gh:
            rp.reconcile(pr(labels=["release-hold"]), "trycua/cua")
            gh.assert_not_called()
            rp.reconcile(pr(6, labels=["release-hold"], auto={"mergeMethod": "SQUASH"}), "trycua/cua")
        gh.assert_called_once_with("pr", "merge", "6", "--repo", "trycua/cua", "--disable-auto")

    def test_ci_gate_fails_on_every_hold_label(self):
        gate = (ROOT / ".github/workflows/ci-gate.yml").read_text()
        for label in rp.HOLD_LABELS:
            self.assertIn("contains(github.event.pull_request.labels.*.name, '%s')" % label, gate)
        self.assertIn("labeled, unlabeled", gate)
        self.assertIn("release-hold", (ROOT / ".github/workflows/release-pr-auto-merge.yml").read_text())


class DriverCadence(unittest.TestCase):
    armed = {"mergeMethod": "SQUASH", "enabledAt": "2026-11-05T16:02:00Z"}

    def test_full_utc_hour_and_only_exact_driver_branch_waits(self):
        for minute in (-1, 0, 17, 30, 47, 59, 60, 480):
            with self.subTest(minute=minute), mock.patch.object(rp, "gh") as gh:
                now = (WINDOW + dt.timedelta(minutes=minute)).astimezone(dt.timezone(dt.timedelta(hours=5)))
                rp.reconcile(pr(ref=DRIVER), "trycua/cua", now=now)
                if 0 <= minute < 60:
                    gh.assert_called_once_with("pr", "merge", "1", "--repo", "trycua/cua", "--auto", "--squash",
                                               "--match-head-commit", "a" * 40)
                else:
                    gh.assert_not_called()
        for ref in (DRIVER + "-beta", DRIVER.replace("main", "other"), DRIVER.replace("cua-driver-rs", "cua-sdk")):
            with mock.patch.object(rp, "gh") as gh:
                rp.reconcile(pr(ref=ref), "trycua/cua", now=NOW)
                gh.assert_called_once_with("pr", "merge", "1", "--repo", "trycua/cua", "--auto", "--squash")

    def test_ready_now_and_disable_after_removal(self):
        with mock.patch.object(rp, "gh") as gh:
            rp.reconcile(pr(ref=DRIVER, labels=["release-ready"]), "trycua/cua", now=NOW)
            gh.assert_called_once_with("pr", "merge", "1", "--repo", "trycua/cua", "--auto", "--squash",
                                       "--match-head-commit", "a" * 40)
        for enabled in ("2026-11-05T15:59:59Z", "2026-11-05T17:00:00Z", "2026-11-05T16:00:00", "invalid", None):
            with mock.patch.object(rp, "gh") as gh:
                rp.reconcile(pr(ref=DRIVER, auto={"enabledAt": enabled}), "trycua/cua", now=NOW)
                gh.assert_called_once_with("pr", "merge", "1", "--repo", "trycua/cua", "--disable-auto")

    def test_no_flapping_after_daily_enable(self):
        with mock.patch.object(rp, "gh") as gh:
            for offset in (17, 47, 60, 77, 600):
                rp.reconcile(pr(ref=DRIVER, auto=self.armed), "trycua/cua",
                             now=WINDOW + dt.timedelta(minutes=offset))
            gh.assert_not_called()

    def test_hold_staleness_and_guard_survive_both_kinds_of_enable(self):
        for now, labels in ((WINDOW, []), (NOW, ["release-ready"]), (NOW, [])):
            for hold in rp.HOLD_LABELS:
                with mock.patch.object(rp, "gh") as gh:
                    rp.reconcile(pr(ref=DRIVER, labels=[*labels, hold], auto=self.armed), "trycua/cua", now=now)
                    gh.assert_called_once_with("pr", "merge", "1", "--repo", "trycua/cua", "--disable-auto")
            driver = pr(ref=DRIVER, auto=self.armed, labels=labels)
            with mock.patch.object(rp, "gh") as gh, mock.patch.object(rp, "staleness", return_value="main moved"):
                rp.reconcile(driver, "trycua/cua", config=CONFIG, now=now)
                gh.assert_called_once_with("pr", "merge", "1", "--repo", "trycua/cua", "--disable-auto")
            with mock.patch.object(rp, "gh") as gh, mock.patch.object(rp, "body_guard", return_value="bad body"):
                with self.assertRaises(rp.BadReleaseBody):
                    rp.reconcile(driver, "trycua/cua", "guard.cjs", now=now)
                gh.assert_called_once_with("pr", "merge", "1", "--repo", "trycua/cua", "--disable-auto")

    def test_waiting_release_found_even_under_heavy_pr_traffic(self):
        recent = [pr(i, ref=f"work/{i}") for i in range(100)]
        driver = pr(101, ref=DRIVER)
        with mock.patch.object(rp, "gh", side_effect=[json.dumps(recent), json.dumps([driver])]) as gh:
            self.assertEqual(rp.open_release_prs("trycua/cua", None), [driver])
            self.assertIn(DRIVER, gh.call_args.args)

    def test_label_event_on_a_merged_driver_release_does_not_rearm_it(self):
        for state in ("OPEN", "MERGED", "CLOSED"):
            driver = dict(pr(ref=DRIVER, labels=["release-ready"]), state=state)
            with mock.patch.object(rp, "gh", return_value=json.dumps(driver)) as gh:
                self.assertEqual(rp.open_release_prs("trycua/cua", 1), [driver] if state == "OPEN" else [])
                self.assertIn("state", gh.call_args.args[-1].split(","))

    def test_alert_clock_starts_when_both_eligible_and_green(self):
        def alerts(now, green="2026-11-05T03:00:00Z", **kwargs):
            runs = json.dumps({"check_runs": [gate("success", green)]})
            with mock.patch.object(rp, "gh", return_value=runs):
                return rp.stale_alerts([pr(ref=DRIVER, **kwargs)], "trycua/cua", 6, now)

        self.assertFalse(alerts(WINDOW.replace(hour=15)))
        self.assertFalse(alerts(WINDOW.replace(hour=22)))
        self.assertFalse(alerts(NOW, auto=self.armed))
        self.assertFalse(alerts(WINDOW.replace(hour=15), green="2026-11-04T17:30:00Z"))
        self.assertTrue(alerts(WINDOW.replace(hour=15), labels=["release-ready"]))
        override = {"enabledAt": "2026-11-05T12:33:00Z"}
        self.assertFalse(alerts(WINDOW.replace(hour=15), labels=["release-ready"], auto=override))
        self.assertTrue(alerts(NOW, labels=["release-ready"], auto=override))
        self.assertFalse(alerts(NOW, labels=["release-ready", "hold"]))
        late = NOW.replace(hour=23)
        self.assertEqual(alerts(late)[0]["startsAt"], "2026-11-05T22:00:00Z")
        self.assertEqual(alerts(late, auto=self.armed)[0]["startsAt"], "2026-11-05T22:02:00Z")
        self.assertFalse(alerts(late, green="2026-11-05T17:15:00Z", auto=self.armed))
        self.assertTrue(alerts(late + dt.timedelta(hours=1), green="2026-11-05T17:15:00Z", auto=self.armed))

    def test_workflow_sweeps_twice_in_window_and_honors_label_events(self):
        import yaml

        workflow = yaml.safe_load((ROOT / ".github/workflows/release-pr-auto-merge.yml").read_text())
        triggers = workflow[True]
        self.assertEqual([s["cron"] for s in triggers["schedule"]], ["17,47 0-15,17-23 * * *", "0,30 16 * * *"])
        self.assertTrue({"labeled", "unlabeled", "synchronize"} <= set(triggers["pull_request"]["types"]))
        step = workflow["jobs"]["auto-merge"]["steps"][-1]["run"]
        self.assertIn('args+=(--pr "$PR_NUMBER")', step)
        self.assertIn("args+=(--alert)", step)


if __name__ == "__main__":
    unittest.main()
