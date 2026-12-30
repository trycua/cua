"""Run: python3 .github/scripts/tests/test_feed_monotonic.py"""

import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import feed_monotonic as fm  # noqa: E402
import sparkle_feed as sf  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[3]
SP = fm.SPARKLE_NS


def yml(v):
    return "version: %s\nfiles:\n  - url: a.exe\n" % v


def manifest_obj(app=None, cli=None, *, app_platforms=None, cli_platforms=("linux-x64",), repo="trycua/cua", schema=1):
    versions = {}
    artifacts = []
    if cli is not None:
        versions["cli"] = cli
        for plat in cli_platforms:
            artifacts.append({
                "component": "cli",
                "platform": plat,
                "kind": "tar.gz",
                "version": cli,
                "name": "cua-cli-%s-%s.tar.gz" % (cli, plat),
                "url": "https://github.com/%s/releases/download/cua-sdk-v%s/cua-cli-%s-%s.tar.gz" % (repo, cli, cli, plat),
                "sha256": "0" * 64,
                "size": 100,
            })
    if app is not None:
        versions["app"] = app
        if app_platforms is None:
            app_platforms = {"darwin-arm64": app, "linux-x64": app}
        for plat, ver in sorted(app_platforms.items()):
            artifacts.append({
                "component": "app",
                "platform": plat,
                "kind": "dmg" if plat.startswith("darwin") else "appimage",
                "version": ver,
                "name": "cua-spaces-%s-%s.bin" % (ver, plat),
                "url": "https://github.com/%s/releases/download/cua-spaces-v%s/cua-spaces-%s-%s.bin" % (repo, ver, ver, plat),
                "sha256": "1" * 64,
                "size": 200,
            })
    artifacts.sort(key=lambda a: (a["component"], a["platform"], a["kind"]))
    return {"schema": schema, "repo": repo, "versions": versions, "artifacts": artifacts}


def manifest_text(**kwargs):
    return fm._render_manifest(manifest_obj(**kwargs))


def appcast_item(short, build, *, channel=None, notes="Notes.", sig="SIG==", phased=None, include_short_tag=True):
    ch_tag = "<sparkle:channel>%s</sparkle:channel>" % channel if channel else ""
    ph_tag = "<sparkle:phasedRolloutInterval>%s</sparkle:phasedRolloutInterval>" % phased if phased else ""
    short_tag = "<sparkle:shortVersionString>%s</sparkle:shortVersionString>" % short if include_short_tag else ""
    return (
        "<item>"
        "<title>%s</title>"
        "<pubDate>Sun, 27 Dec 2026 23:00:00 +0000</pubDate>"
        "%s%s"
        "<sparkle:version>%s</sparkle:version>"
        "%s"
        '<description sparkle:format="markdown">%s</description>'
        '<enclosure url="https://example.invalid/%s.dmg" length="123" type="application/octet-stream" sparkle:edSignature="%s" />'
        "</item>"
        % (short, ch_tag, ph_tag, build, short_tag, notes, short, sig)
    )


def appcast_xml(*items, title="Cua Spaces", extra_head=""):
    return (
        "<?xml version='1.0' encoding='utf-8'?>\n"
        '<rss xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle" version="2.0">'
        "<channel><title>%s</title>%s%s</channel></rss>"
        % (title, extra_head, "".join(items))
    )


def item_versions(xml_text):
    root = ET.fromstring(xml_text)
    return [
        (
            (i.findtext("{%s}shortVersionString" % SP) or i.findtext("title") or "").strip(),
            (i.findtext("{%s}version" % SP) or "").strip(),
        )
        for i in root.find("channel").findall("item")
    ]


class FeedMonotonic(unittest.TestCase):

    def test_ordering(self):
        self.assertTrue(fm.is_older("0.38.12", "0.38.13"))
        self.assertTrue(fm.is_older("0.9.0", "0.10.0"))
        self.assertFalse(fm.is_older("0.38.13", "0.38.12"))
        self.assertFalse(fm.is_older("0.38.13", "0.38.13"))
        self.assertTrue(fm.is_older("0.38.13-beta.2", "0.38.13"))
        self.assertTrue(fm.is_older("0.38.13-beta.2", "0.38.13-beta.10"))
        self.assertFalse(fm.is_older("0.38.14-beta.1", "0.38.13"))

    def test_semver_edge_cases(self):
        self.assertTrue(fm.is_older("0.46.9", "0.46.10"))
        self.assertTrue(fm.is_older("0.46.10", "0.46.11"))
        self.assertEqual(fm.semver_key("v0.46.10+build.1"), fm.semver_key("0.46.10+build.9"))
        self.assertTrue(fm.is_older("1.0.0-1", "1.0.0-alpha"))
        self.assertTrue(fm.is_older("1.0.0-alpha", "1.0.0-alpha.1"))
        for bad in ("", None, 123, "0.46", "0.46.10.1", "0.46.10\n", "0.46.10-alpha..1", "not-a-version"):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    fm.semver_key(bad)

    def test_version_parsing(self):
        self.assertEqual(fm.feed_version("version: '0.38.13'\npath: x\n"), "0.38.13")
        self.assertEqual(fm.feed_version(yml("0.38.13")), "0.38.13")

    def run_select(self, mine, published):
        with tempfile.TemporaryDirectory() as d:
            feeds, out = Path(d, "in"), Path(d, "out")
            feeds.mkdir()
            for name, v in mine.items():
                (feeds / name).write_text(yml(v))
            with contextlib.redirect_stdout(io.StringIO()):
                return fm.select(feeds, out, lambda n: yml(published[n]) if n in published else None)

    def test_late_older_run_is_skipped(self):
        kept = self.run_select({"latest.yml": "0.38.12", "latest-linux.yml": "0.38.12"},
                               {"latest.yml": "0.38.13", "latest-linux.yml": "0.38.13"})
        self.assertEqual(kept, [])

    def test_newer_equal_and_absent_are_published(self):
        kept = self.run_select({"latest.yml": "0.38.14", "latest-linux.yml": "0.38.13", "beta.yml": "0.38.14-beta.1"},
                               {"latest.yml": "0.38.13", "latest-linux.yml": "0.38.13"})
        self.assertEqual(kept, ["beta.yml", "latest-linux.yml", "latest.yml"])


class SelectManifest(unittest.TestCase):

    def run_manifest(self, cand, live, component="app", *, pre_populate_out=False):
        with tempfile.TemporaryDirectory() as d:
            src = Path(d, "cand.json")
            out = Path(d, "out", "release-artifacts.json")
            src.write_text(cand, encoding="utf-8")
            if pre_populate_out:
                out.parent.mkdir(parents=True, exist_ok=True)
                out.write_text("stale", encoding="utf-8")
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                wrote = fm.select_manifest(src, out, lambda _name: live, component)
            self.assertEqual(out.exists(), wrote)
            return wrote, (out.read_text(encoding="utf-8") if wrote else None), buf.getvalue()

    def test_out_of_order_0_46_10_after_0_46_11_is_skipped_and_clears_stale_out(self):
        wrote, out, log = self.run_manifest(
            manifest_text(app="0.46.10", cli="0.36.3"),
            manifest_text(app="0.46.11", cli="0.36.3"),
            pre_populate_out=True,
        )
        self.assertFalse(wrote)
        self.assertIsNone(out)
        self.assertIn("::warning::skipping release-artifacts.json", log)
        self.assertIn("0.46.10", log)
        self.assertIn("0.46.11", log)

    def test_newer_and_equal_versions_are_published_verbatim(self):
        cand_new = manifest_text(app="0.46.12", cli="0.36.3")
        live = manifest_text(app="0.46.11", cli="0.36.3")
        wrote, out, _ = self.run_manifest(cand_new, live)
        self.assertTrue(wrote)
        self.assertEqual(out, cand_new)

        wrote_eq, out_eq, _ = self.run_manifest(live, live)
        self.assertTrue(wrote_eq)
        self.assertEqual(out_eq, live)

    def test_numeric_semver_comparison(self):
        wrote_old, _, _ = self.run_manifest(manifest_text(app="0.46.9"), manifest_text(app="0.46.10"))
        self.assertFalse(wrote_old)
        wrote_new, _, _ = self.run_manifest(manifest_text(app="0.46.10"), manifest_text(app="0.46.9"))
        self.assertTrue(wrote_new)

    def test_missing_live_manifest_or_missing_component_bootstraps(self):
        cand = manifest_text(app="0.46.11", cli="0.36.3")
        wrote, out, _ = self.run_manifest(cand, None)
        self.assertTrue(wrote)
        self.assertEqual(out, cand)

        live_cli_only = manifest_text(cli="0.36.4")
        cand_app_only = manifest_text(app="0.46.11")
        wrote2, out2, _ = self.run_manifest(cand_app_only, live_cli_only)
        self.assertTrue(wrote2)
        parsed = json.loads(out2)
        self.assertEqual(parsed["versions"], {"app": "0.46.11", "cli": "0.36.4"})
        self.assertTrue(any(a["component"] == "cli" and a["version"] == "0.36.4" for a in parsed["artifacts"]))

    def test_preserves_newer_concurrent_sibling_cli_and_one_line_format(self):
        cand = manifest_text(app="0.46.11", cli="0.36.3")
        live = manifest_text(app="0.46.10", cli="0.36.4")
        wrote, out, log = self.run_manifest(cand, live)
        self.assertTrue(wrote)
        self.assertIn("preserving newer published cli 0.36.4", log)
        parsed = json.loads(out)
        self.assertEqual(parsed["versions"], {"cli": "0.36.4", "app": "0.46.11"})
        cli_rows = [a for a in parsed["artifacts"] if a["component"] == "cli"]
        app_rows = [a for a in parsed["artifacts"] if a["component"] == "app"]
        self.assertTrue(cli_rows and all(a["version"] == "0.36.4" for a in cli_rows))
        self.assertTrue(app_rows and all(a["version"] == "0.46.11" for a in app_rows))
        # install.sh contract: each artifact object sits on a single line.
        artifact_lines = [ln for ln in out.splitlines() if ln.strip().startswith('{"component":')]
        self.assertEqual(len(artifact_lines), len(parsed["artifacts"]))

    def test_preserves_newer_platform_over_stale_carry_forward(self):
        cand = manifest_text(app="0.46.12", app_platforms={"darwin-arm64": "0.46.12", "linux-x64": "0.46.9"})
        live = manifest_text(app="0.46.11", app_platforms={"darwin-arm64": "0.46.11", "linux-x64": "0.46.10"})
        wrote, out, _ = self.run_manifest(cand, live)
        self.assertTrue(wrote)
        by_plat = {a["platform"]: a["version"] for a in json.loads(out)["artifacts"]}
        self.assertEqual(by_plat, {"darwin-arm64": "0.46.12", "linux-x64": "0.46.10"})

    def test_cli_component_guard(self):
        wrote, _, _ = self.run_manifest(
            manifest_text(app="0.46.11", cli="0.36.2"),
            manifest_text(app="0.46.11", cli="0.36.3"),
            component="cli",
        )
        self.assertFalse(wrote)

    def test_malformed_live_or_candidate_fails_closed(self):
        good = manifest_text(app="0.46.11", cli="0.36.3")
        bad_payloads = [
            "",
            "{not json",
            "[]",
            json.dumps({"schema": 2, "versions": {"app": "0.46.11"}, "artifacts": []}),
            json.dumps({"schema": 1, "versions": "bad", "artifacts": []}),
            json.dumps({"schema": 1, "versions": {"app": "nope"}, "artifacts": []}),
            json.dumps({"schema": 1, "versions": {"app": "0.46.11"}, "artifacts": {}}),
            json.dumps({"schema": 1, "versions": {"app": "0.46.11"}, "artifacts": [{"component": "app"}]}),
            json.dumps({"schema": 1, "versions": {"app": "0.46.11"}, "artifacts": [
                {"component": "app", "platform": "linux-x64", "kind": "deb", "version": "bad"}
            ]}),
        ]
        for payload in bad_payloads:
            with self.subTest(live=payload[:40]):
                with tempfile.TemporaryDirectory() as d:
                    src = Path(d, "cand.json")
                    out = Path(d, "release-artifacts.json")
                    src.write_text(good, encoding="utf-8")
                    out.write_text("stale", encoding="utf-8")
                    with self.assertRaises(ValueError):
                        fm.select_manifest(src, out, lambda _n, p=payload: p, "app")
                    self.assertFalse(out.exists())
            with self.subTest(cand=payload[:40]):
                with self.assertRaises(ValueError):
                    fm.select_manifest_text(payload, None, "app")

        with self.assertRaises(ValueError):
            fm.select_manifest_text(manifest_text(cli="0.36.3"), None, "app")


class MergeAppcast(unittest.TestCase):

    def test_out_of_order_0_46_10_after_0_46_11_preserves_history_and_top(self):
        live = appcast_xml(
            appcast_item("0.46.11", "0.46.11.411", notes="v11"),
            appcast_item("0.46.9", "0.46.9.409", notes="v9"),
            appcast_item("0.46.8", "0.46.8.408", notes="v8-live", sig="LIVE8=="),
        )
        cand = appcast_xml(
            appcast_item("0.46.10", "0.46.10.410", notes="v10", sig="CAND10=="),
            appcast_item("0.46.8", "0.46.8.408", notes="v8-stale", sig="STALE8=="),
        )
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            merged, changed = fm.merge_appcast(cand, live, target_version="0.46.10")
        self.assertTrue(changed)
        self.assertIn("::warning::", buf.getvalue())
        self.assertEqual(
            item_versions(merged),
            [
                ("0.46.11", "0.46.11.411"),
                ("0.46.10", "0.46.10.410"),
                ("0.46.9", "0.46.9.409"),
                ("0.46.8", "0.46.8.408"),
            ],
        )
        self.assertEqual(sf.stable_version(merged), "0.46.11")
        self.assertEqual(sf.violations(merged), [])
        self.assertIn("LIVE8==", merged)
        self.assertNotIn("STALE8==", merged)
        self.assertIn("CAND10==", merged)

    def test_out_of_order_already_present_is_unchanged_and_skipped(self):
        live = appcast_xml(
            appcast_item("0.46.11", "0.46.11.411"),
            appcast_item("0.46.10", "0.46.10.410"),
            appcast_item("0.46.9", "0.46.9.409"),
        )
        cand = appcast_xml(
            appcast_item("0.46.10", "0.46.10.410"),
            appcast_item("0.46.9", "0.46.9.409"),
        )
        with tempfile.TemporaryDirectory() as d:
            src = Path(d, "cand.xml")
            out = Path(d, "out.xml")
            src.write_text(cand, encoding="utf-8")
            out.write_text("stale", encoding="utf-8")
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                wrote = fm.merge_appcast_file(src, out, lambda _n: live, target_version="0.46.10")
            self.assertFalse(wrote)
            self.assertFalse(out.exists())
            self.assertIn("skipping cua-spaces-appcast.xml", buf.getvalue())

    def test_forward_release_from_stale_snapshot_keeps_live_history(self):
        live = appcast_xml(
            appcast_item("0.46.11", "0.46.11.411", phased="604800"),
            appcast_item("0.46.10", "0.46.10.410"),
            appcast_item("0.46.9", "0.46.9.409"),
            appcast_item("0.46.8", "0.46.8.408"),
        )
        cand = appcast_xml(
            appcast_item("0.46.12", "0.46.12.412"),
            appcast_item("0.46.11", "0.46.11.411"),  # stale copy without phasedRolloutInterval
            appcast_item("0.46.8", "0.46.8.408"),
        )
        with contextlib.redirect_stdout(io.StringIO()):
            merged, changed = fm.merge_appcast(cand, live, target_version="0.46.12")
        self.assertTrue(changed)
        self.assertEqual(
            [v for v, _ in item_versions(merged)],
            ["0.46.12", "0.46.11", "0.46.10", "0.46.9", "0.46.8"],
        )
        # Live phasedRolloutInterval on non-target 0.46.11 is preserved.
        self.assertIn("<sparkle:phasedRolloutInterval>604800</sparkle:phasedRolloutInterval>", merged)

    def test_target_rerun_updates_equal_or_higher_build_never_lower(self):
        live = appcast_xml(appcast_item("0.46.11", "0.46.11.411", notes="old-notes"))
        cand_eq = appcast_xml(appcast_item("0.46.11", "0.46.11.411", notes="new-notes"))
        with contextlib.redirect_stdout(io.StringIO()):
            merged_eq, changed_eq = fm.merge_appcast(cand_eq, live, target_version="0.46.11")
        self.assertTrue(changed_eq)
        self.assertIn("new-notes", merged_eq)

        cand_hi = appcast_xml(appcast_item("0.46.11", "0.46.11.412", notes="rebuild"))
        with contextlib.redirect_stdout(io.StringIO()):
            merged_hi, changed_hi = fm.merge_appcast(cand_hi, live, target_version="0.46.11")
        self.assertTrue(changed_hi)
        self.assertEqual(item_versions(merged_hi), [("0.46.11", "0.46.11.412")])

        cand_lo = appcast_xml(appcast_item("0.46.11", "0.46.11.410", notes="older-build"))
        with contextlib.redirect_stdout(io.StringIO()):
            merged_lo, changed_lo = fm.merge_appcast(cand_lo, live, target_version="0.46.11")
        self.assertFalse(changed_lo)
        self.assertEqual(item_versions(merged_lo), [("0.46.11", "0.46.11.411")])

    def test_per_channel_cap_preserves_beta_and_drops_ancient_stable_without_upload(self):
        stables = [appcast_item("0.46.%d" % p, "0.46.%d.%d" % (p, 400 + p)) for p in range(20, 10, -1)]
        beta = appcast_item("0.21.0-beta.7", "0.21.0.137", channel="beta")
        live = appcast_xml(*stables, beta)

        # Adding 0.46.21 keeps top 10 stable (21..12) plus the beta item.
        cand_new = appcast_xml(appcast_item("0.46.21", "0.46.21.421"))
        with contextlib.redirect_stdout(io.StringIO()):
            merged, changed = fm.merge_appcast(cand_new, live, target_version="0.46.21", max_per_channel=10)
        self.assertTrue(changed)
        want = ["0.46.%d" % p for p in range(21, 11, -1)] + ["0.21.0-beta.7"]
        self.assertEqual([v for v, _ in item_versions(merged)], want)

        # Ancient 0.46.5 falls outside the top 10 -> unchanged no-op.
        cand_old = appcast_xml(appcast_item("0.46.5", "0.46.5.405"))
        with contextlib.redirect_stdout(io.StringIO()):
            _, changed_old = fm.merge_appcast(cand_old, live, target_version="0.46.5", max_per_channel=10)
        self.assertFalse(changed_old)

    def test_beta_channel_ordering_is_independent_of_stable(self):
        live = appcast_xml(
            appcast_item("0.47.0-beta.10", "0.47.0.420", channel="beta"),
            appcast_item("0.46.11", "0.46.11.411"),
        )
        cand = appcast_xml(
            appcast_item("0.47.0-beta.2", "0.47.0.412", channel="beta"),
        )
        with contextlib.redirect_stdout(io.StringIO()):
            merged, changed = fm.merge_appcast(cand, live, target_version="0.47.0-beta.2")
        self.assertTrue(changed)
        self.assertEqual(
            [v for v, _ in item_versions(merged)],
            ["0.47.0-beta.10", "0.47.0-beta.2", "0.46.11"],
        )
        self.assertEqual(sf.stable_version(merged), "0.46.11")

    def test_paused_item_is_not_resurrected_from_stale_candidate(self):
        live = appcast_xml(appcast_item("0.46.10", "0.46.10.410"))
        paused = appcast_xml(appcast_item("0.46.11", "0.46.11.411"))
        cand = appcast_xml(
            appcast_item("0.46.12", "0.46.12.412"),
            appcast_item("0.46.11", "0.46.11.411"),
            appcast_item("0.46.10", "0.46.10.410"),
        )
        with contextlib.redirect_stdout(io.StringIO()):
            merged, changed = fm.merge_appcast(cand, live, target_version="0.46.12", paused_text=paused)
        self.assertTrue(changed)
        self.assertEqual([v for v, _ in item_versions(merged)], ["0.46.12", "0.46.10"])

    def test_missing_or_empty_live_feed_bootstraps_and_sorts(self):
        cand = appcast_xml(
            appcast_item("0.46.9", "0.46.9.409", include_short_tag=False),
            appcast_item("0.46.10", "0.46.10.410"),
            extra_head="<link>https://cua.ai</link>",
        )
        with contextlib.redirect_stdout(io.StringIO()):
            merged, changed = fm.merge_appcast(cand, None, target_version="0.46.10")
        self.assertTrue(changed)
        self.assertEqual([v for v, _ in item_versions(merged)], ["0.46.10", "0.46.9"])
        self.assertIn("<link>https://cua.ai</link>", merged)

        empty_live = appcast_xml()
        with contextlib.redirect_stdout(io.StringIO()):
            merged2, changed2 = fm.merge_appcast(cand, empty_live, target_version="0.46.10")
        self.assertTrue(changed2)
        self.assertEqual([v for v, _ in item_versions(merged2)], ["0.46.10", "0.46.9"])

    def test_postcondition_blocks_build_regression_when_trimming(self):
        live = appcast_xml(
            appcast_item("0.46.11", "0.46.11.411"),
            appcast_item("0.46.1", "99.0.0.1"),
        )
        cand = appcast_xml(appcast_item("0.46.12", "0.46.12.412"))
        with self.assertRaises(ValueError):
            fm.merge_appcast(cand, live, target_version="0.46.12", max_per_channel=2)

    def test_malformed_appcast_fails_closed(self):
        good = appcast_xml(appcast_item("0.46.11", "0.46.11.411"))
        bad_xmls = [
            "",
            "<rss><channel>",
            "<html/>",
            '<rss version="2.0"/>',
            '<rss version="2.0"><channel><item><title>0.46.11</title></item></channel></rss>',
            appcast_xml(appcast_item("0.46.11", "not-a-build")),
            appcast_xml(appcast_item("not-semver", "0.46.11.411")),
            '<rss xmlns:sparkle="%s" version="2.0"><channel><item><sparkle:version>1</sparkle:version></item></channel></rss>' % SP,
        ]
        for payload in bad_xmls:
            with self.subTest(live=payload[:50]):
                with tempfile.TemporaryDirectory() as d:
                    src = Path(d, "cand.xml")
                    out = Path(d, "out.xml")
                    src.write_text(good, encoding="utf-8")
                    out.write_text("stale", encoding="utf-8")
                    with self.assertRaises(ValueError):
                        fm.merge_appcast_file(src, out, lambda _n, p=payload: p, target_version="0.46.11")
                    self.assertFalse(out.exists())
            with self.subTest(cand=payload[:50]):
                with self.assertRaises(ValueError):
                    fm.merge_appcast(payload, None)

        with self.assertRaises(ValueError):
            fm.merge_appcast(appcast_xml(), None)
        with self.assertRaises(ValueError):
            fm.merge_appcast(good, None, target_version="0.46.99")
        with self.assertRaises(ValueError):
            fm.merge_appcast(good, None, max_per_channel=0)
        with self.assertRaises(ValueError):
            fm.merge_appcast(good, None, paused_text="<broken")


class Cli(unittest.TestCase):

    def test_cli_select_manifest_and_fail_closed_on_gh_error(self):
        with tempfile.TemporaryDirectory() as d:
            cand = Path(d, "cand.json")
            out = Path(d, "out.json")
            cand.write_text(manifest_text(app="0.46.10"), encoding="utf-8")
            live = manifest_text(app="0.46.11")

            out.write_text("stale", encoding="utf-8")
            with mock.patch.object(fm, "gh_published", return_value=lambda _n: live):
                with contextlib.redirect_stdout(io.StringIO()):
                    rc = fm.main(["select-manifest", str(cand), str(out), "--component", "app", "--repo", "trycua/cua"])
            self.assertEqual(rc, 0)
            self.assertFalse(out.exists())

            out.write_text("stale", encoding="utf-8")
            err = subprocess.CalledProcessError(1, ["gh"], stderr="HTTP 500")
            stderr = io.StringIO()
            with mock.patch.object(fm, "gh_published", side_effect=err):
                with contextlib.redirect_stderr(stderr):
                    rc = fm.main(["select-manifest", str(cand), str(out), "--component", "app", "--repo", "trycua/cua"])
            self.assertEqual(rc, 1)
            self.assertFalse(out.exists())
            self.assertIn("HTTP 500", stderr.getvalue())

    def test_cli_merge_appcast_and_fail_closed(self):
        with tempfile.TemporaryDirectory() as d:
            cand = Path(d, "cand.xml")
            out = Path(d, "out.xml")
            cand.write_text(appcast_xml(appcast_item("0.46.10", "0.46.10.410")), encoding="utf-8")
            live = appcast_xml(appcast_item("0.46.11", "0.46.11.411"))

            with mock.patch.object(fm, "gh_published", return_value=lambda n: live if n == "cua-spaces-appcast.xml" else None):
                with contextlib.redirect_stdout(io.StringIO()):
                    rc = fm.main([
                        "merge-appcast", str(cand), str(out),
                        "--version", "0.46.10",
                        "--paused-asset", "cua-spaces-appcast-paused.xml",
                        "--repo", "trycua/cua",
                    ])
            self.assertEqual(rc, 0)
            self.assertTrue(out.exists())
            self.assertEqual([v for v, _ in item_versions(out.read_text(encoding="utf-8"))], ["0.46.11", "0.46.10"])

            stderr = io.StringIO()
            with mock.patch.object(fm, "gh_published", return_value=lambda _n: "<bad"):
                with contextlib.redirect_stderr(stderr):
                    rc = fm.main(["merge-appcast", str(cand), str(out), "--version", "0.46.10", "--repo", "trycua/cua"])
            self.assertEqual(rc, 1)
            self.assertFalse(out.exists())
            self.assertIn("malformed XML", stderr.getvalue())


class CdCuaSpacesWorkflowWiring(unittest.TestCase):

    def test_publish_job_serializes_and_guards_rolling_feeds(self):
        workflow = (REPO_ROOT / ".github/workflows/cd-cua-spaces.yml").read_text(encoding="utf-8")
        publish = workflow.split("\n  installer-manifest:\n", 1)[1].split("\n  site-follows-release:\n", 1)[0]
        self.assertIn("    concurrency:\n      group: cd-cua-spaces-rolling-feeds\n      cancel-in-progress: false\n", publish)

        # Sparkle appcast is merged into live at publish time and checked before upload.
        self.assertIn("feed_monotonic.py merge-appcast", publish)
        self.assertNotIn("gh release upload cua-spaces-latest sparkle/cua-spaces-appcast.xml", publish)
        self.assertLess(
            publish.index("feed_monotonic.py merge-appcast"),
            publish.index("sparkle_feed.py check sparkle-publish/cua-spaces-appcast.xml"),
        )
        self.assertLess(
            publish.index("sparkle_feed.py check sparkle-publish/cua-spaces-appcast.xml"),
            publish.index("gh release upload cua-spaces-latest sparkle-publish/cua-spaces-appcast.xml --clobber"),
        )

        # release-artifacts.json is checked monotonically before uploading to cua-install-latest.
        self.assertIn("feed_monotonic.py select-manifest", publish)
        self.assertNotIn("gh release upload cua-install-latest assets/release-artifacts.json", publish)
        self.assertLess(
            publish.index("feed_monotonic.py select-manifest"),
            publish.index("gh release upload cua-install-latest install-feed-publish/release-artifacts.json"),
        )


if __name__ == "__main__":
    unittest.main()
