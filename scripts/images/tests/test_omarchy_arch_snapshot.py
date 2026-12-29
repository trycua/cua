"""Tests for libs/images/omarchy/files/arch-snapshot.sh, which picks the Arch
Linux Archive day the Omarchy image builds against. They run the real script on
synthetic repo databases: a `curl` stand-in serves them from a directory, and
`date`/`bsdtar` get one where the host lacks the GNU/libarchive tool."""

from __future__ import annotations

import calendar
import io
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "../../.."))
SCRIPT = os.path.join(ROOT, "libs/images/omarchy/files/arch-snapshot.sh")
DOCKERFILE = os.path.join(ROOT, "libs/images/omarchy/Dockerfile")
DAY = 86400
BUILT = calendar.timegm((2026, 12, 28, 16, 56, 5))  # the plugin's build

CURL = """#!/bin/sh
while [ "$#" -gt 1 ]; do [ "$1" != -o ] || out=$2; shift; done
src=$FAKE_WEB/${1#https://}
[ -f "$src" ] || { echo "curl: (22) The requested URL returned error: 404" >&2; exit 22; }
cp "$src" "$out"
"""
DATE = f"""#!{sys.executable}
import sys, time
print(time.strftime(sys.argv[4][1:], time.gmtime(int(sys.argv[3][1:]))))
"""
BSDTAR = f"""#!{sys.executable}
import sys, tarfile
with tarfile.open(sys.argv[2]) as tar:
    for m in tar:
        if m.name.endswith("/desc"):
            sys.stdout.buffer.write(tar.extractfile(m).read())
"""


def pkg(name, version="1-1", built=BUILT, depends=(), provides=()):
    fields = {"NAME": [name], "VERSION": [version], "BUILDDATE": [str(built)]}
    fields.update({"PROVIDES": provides, "DEPENDS": depends})
    desc = "".join(f"%{k}%\n" + "\n".join(v) + "\n\n" for k, v in fields.items() if v)
    return f"{name}-{version}", desc


class ArchSnapshotTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.tmp)
        self.web = os.path.join(self.tmp, "web")
        self.bin = os.path.join(self.tmp, "bin")
        os.mkdir(self.bin)
        self.shim("curl", CURL)
        if subprocess.run(["date", "-u", "-d", "@0"], capture_output=True).returncode:
            self.shim("date", DATE)
        if not shutil.which("bsdtar"):
            self.shim("bsdtar", BSDTAR)

    def shim(self, name: str, body: str) -> None:
        path = os.path.join(self.bin, name)
        with open(path, "w") as fh:
            fh.write(body)
        os.chmod(path, 0o755)

    def db(self, url: str, packages) -> None:
        path = os.path.join(self.web, url)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with tarfile.open(path, "w:gz") as tar:
            for directory, desc in packages:
                info = tarfile.TarInfo(f"{directory}/desc")
                info.size = len(desc)
                tar.addfile(info, io.BytesIO(desc.encode()))

    def omarchy(self, *packages) -> None:
        self.db("pkgs.omarchy.org/edge/x86_64/omarchy.db", packages)

    def day(self, date: str, *extra, core=(pkg("glibc", "2.44-1"),)) -> None:
        self.db(f"archive.archlinux.org/repos/{date}/core/os/x86_64/core.db", core)
        self.db(f"archive.archlinux.org/repos/{date}/extra/os/x86_64/extra.db", [pkg("filler"), *extra])

    def run_script(self, *packages):
        env = {**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}", "FAKE_WEB": self.web}
        return subprocess.run(
            ["sh", SCRIPT, *(packages or ("cua-hyprland-plugin",))],
            env=env, capture_output=True, text=True, timeout=60,
        )

    def assert_day(self, want: str, *packages) -> None:
        res = self.run_script(*packages)
        self.assertEqual((res.returncode, res.stdout.strip()), (0, want), res.stderr)

    def hyprgraphics(self, soname: int):
        return pkg("hyprgraphics", f"0.{soname + 1}.0-1", provides=[f"libhyprgraphics.so={soname}-64"])

    def hyprland(self, **kw):
        return pkg("hyprland", "0.57.2-32", depends=["glibc", "libhyprgraphics.so=8-64"], **kw)

    def test_soname_needed_by_hyprland_skips_the_newer_day(self) -> None:
        self.omarchy(pkg("cua-hyprland-plugin", depends=["hyprland", "glibc"]), self.hyprland())
        self.day("2026/12/28", self.hyprgraphics(9))
        self.day("2026/12/27", self.hyprgraphics(8))
        self.assert_day("2026/12/27")

    def test_day_after_the_build_is_tried_first(self) -> None:
        # 2026-12-28: libhyprgraphics.so=8 entered Arch after that day's snapshot.
        self.omarchy(pkg("cua-hyprland-plugin", depends=["hyprland"]), self.hyprland())
        self.day("2026/12/28", self.hyprgraphics(7))
        self.day("2026/12/29", self.hyprgraphics(8))
        self.assert_day("2026/12/29")

    def test_no_day_fits_fails_and_names_the_dependency(self) -> None:
        self.omarchy(pkg("cua-hyprland-plugin", depends=["hyprland"]), self.hyprland())
        self.day("2026/12/28", self.hyprgraphics(7))
        res = self.run_script()
        self.assertEqual((res.returncode, res.stdout), (1, ""))
        self.assertIn("2026/12/28: unsatisfied: libhyprgraphics.so=8-64 (required by hyprland 0.57.2-32)", res.stderr)

    def test_hyprland_rebuilt_long_after_the_plugin(self) -> None:
        plugin = pkg("cua-hyprland-plugin", built=BUILT - 20 * DAY, depends=["hyprland"])
        self.omarchy(plugin, self.hyprland())
        self.day("2026/12/08", self.hyprgraphics(7))
        self.day("2026/12/28", self.hyprgraphics(8))
        self.assert_day("2026/12/28")

    def test_exact_pin_survives_a_later_unrelated_rebuild(self) -> None:
        plugin = pkg("cua-hyprland-plugin", built=BUILT - 20 * DAY, depends=["glibc=2.43"])
        self.omarchy(plugin, pkg("omarchy-dev"))
        self.day("2026/12/28")
        self.day("2026/12/07", core=[pkg("glibc", "2.43-3")])
        self.assert_day("2026/12/07", "omarchy-dev", "cua-hyprland-plugin")

    def test_dependencies_of_dependencies_count(self) -> None:
        self.omarchy(
            pkg("cua-hyprland-plugin", depends=["hyprland"]),
            pkg("hyprland", depends=["aquamarine>=0.16.0-1.2"]),
            pkg("aquamarine", "0.16.0-2.4", depends=["libdisplay-info.so=4-64"]),
        )
        self.day("2026/12/28", pkg("libdisplay-info", provides=["libdisplay-info.so=5-64"]))
        self.day("2026/12/27", pkg("libdisplay-info", provides=["libdisplay-info.so=4-64"]))
        self.assert_day("2026/12/27")

    def test_only_the_requested_packages_count(self) -> None:
        self.omarchy(pkg("cua-hyprland-plugin"), pkg("other", depends=["nowhere.so=1-64"]))
        self.day("2026/12/28")
        self.assert_day("2026/12/28")
        self.assertEqual(self.run_script("cua-hyprland-plugin", "not-a-package").returncode, 1)

    def test_versions_compare_like_pacman(self) -> None:
        cases = [  # dependency, version in Arch, satisfied (vercmp(8) semantics)
            ("x=1.2", "1.2-7", True), ("x=1.2-3", "1.2-4", False), ("x=1.2", "1.20-1", False),
            ("x>=1.9", "1.10-1", True), ("x>=1.10", "1.9-1", False), ("x>=2", "1:1-1", True),
            ("x>=1.0", "1.0rc1-1", False), ("x<1.0", "1.0rc1-1", True), ("x>1.0", "1.0.1-1", True),
            ("x>=0.16.0-1.2", "0.16.0-1", False), ("x>=0.16.0-1.2", "0.16.0-2", True),
            ("x>6.1", "6.1-3", False), ("x<=6.1", "6.1-3", True), ("x=2.44+r50", "2.44+r24-1", False),
            ("x=1.01", "1.1-1", True), ("x", "9-1", True),
        ]
        for dep, have, ok in cases:
            with self.subTest(dep=dep, have=have):
                self.omarchy(pkg("cua-hyprland-plugin", depends=[dep]))
                self.day("2026/12/28", pkg("x", have))
                self.assertEqual(self.run_script().returncode == 0, ok)

    def test_unversioned_provide_does_not_meet_a_versioned_dependency(self) -> None:
        self.omarchy(pkg("cua-hyprland-plugin", depends=["libfoo.so=1-64"]))
        self.day("2026/12/28", pkg("foo", provides=["libfoo.so"]))
        self.assertEqual(self.run_script().returncode, 1)

    def test_dockerfile_resolves_for_what_it_installs(self) -> None:
        with open(DOCKERFILE) as fh:
            text = fh.read()
        names = r"\$OMARCHY_EDGE_PACKAGES \$\(grep -v '\^#' /tmp/packages\.desktop"
        self.assertRegex(text, r"sh /tmp/arch-snapshot\.sh " + names)
        self.assertRegex(text, r'pkgs="' + names)
        listed = re.search(r'^ARG OMARCHY_EDGE_PACKAGES="([^"]+)"', text, re.M)
        self.assertIn("cua-hyprland-plugin", listed.group(1).split())


if __name__ == "__main__":
    unittest.main()
