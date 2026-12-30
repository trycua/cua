import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from npm_dist_tag import current_latest, dist_tag, main  # noqa: E402


class DistTagTests(unittest.TestCase):
    def test_first_publish_is_latest(self):
        self.assertEqual(dist_tag("0.63.0", None), "latest")

    def test_newer_than_latest(self):
        self.assertEqual(dist_tag("0.63.1", "0.62.1"), "latest")

    def test_same_version_republish(self):
        self.assertEqual(dist_tag("0.63.1", "0.63.1"), "latest")

    def test_out_of_order_release_never_takes_latest(self):
        self.assertEqual(dist_tag("0.63.0", "0.63.1"), "backport-0.63")

    def test_prerelease_is_next(self):
        self.assertEqual(dist_tag("0.64.0-nightly.1", "0.63.1"), "next")

    def test_numeric_not_lexical_compare(self):
        self.assertEqual(dist_tag("0.10.0", "0.9.5"), "latest")

    def test_invalid(self):
        with self.assertRaises(ValueError):
            dist_tag("v1", None)


class CurrentLatestTests(unittest.TestCase):
    NOT_FOUND = (1, '{"error": {"code": "E404", "summary": "Not Found"}}')
    OUTAGE = (1, '{"error": {"code": "E503", "summary": "Service Unavailable"}}')

    def npm(self, *answers):
        results = [subprocess.CompletedProcess([], code, out, "npm error") for code, out in answers]
        self.enterContext(mock.patch("npm_dist_tag.time.sleep"))
        return self.enterContext(mock.patch("npm_dist_tag.subprocess.run", side_effect=results))

    def test_published(self):
        self.npm((0, '"0.63.1"\n'))
        self.assertEqual(current_latest("p"), "0.63.1")

    def test_only_e404_means_unpublished(self):
        self.npm(self.NOT_FOUND)
        self.assertIsNone(current_latest("p"))

    def test_a_passing_outage_is_retried(self):
        self.npm(self.OUTAGE, (1, ""), (0, '"0.63.1"'))
        self.assertEqual(current_latest("p"), "0.63.1")

    def test_an_outage_never_yields_a_tag(self):
        for answer in (self.OUTAGE, (1, ""), (1, "not json"), (0, "")):
            with self.subTest(answer=answer):
                self.npm(*[answer] * 4)
                with mock.patch("builtins.print") as out:
                    self.assertEqual(main(["npm_dist_tag.py", "p", "0.63.0"]), 1)
                self.assertTrue(all(c.kwargs.get("file") is sys.stderr for c in out.call_args_list))

    def test_a_late_release_gets_a_backport_tag(self):
        run = self.npm((0, '"0.63.1"'))
        with mock.patch("builtins.print") as out:
            self.assertEqual(main(["npm_dist_tag.py", "@trycua/p", "0.63.0"]), 0)
        out.assert_called_once_with("backport-0.63")
        self.assertIn("@trycua/p", run.call_args.args[0])


if __name__ == "__main__":
    unittest.main()
