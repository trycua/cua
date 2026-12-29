"""runtime-gvisor/push.sh publishes both arches or nothing, and cua-ipopts-guard
says "loaded" only when packets are dropped. Fake tools on PATH; no network."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
PUSH = ROOT / "libs/images/runtime-gvisor/push.sh"
GUARD = ROOT / "libs/images/common/vm/files/cua-ipopts/cua-ipopts-guard"
VERSION = re.search(r"^RUNTIME_VERSION=(\S+)", (PUSH.parent / "versions.env").read_text(), re.M)[1]

# The registry is a directory with one file per tag: its manifest.
CRANE = r"""
tag="${2##*:}"
[ "$tag" != "${LOOKUP_FAILS-}" ] || { echo "dial tcp: i/o timeout" >&2; exit 1; }
[ -f "$REGISTRY/$tag" ] || { echo "MANIFEST_UNKNOWN: manifest unknown" >&2; exit 1; }
echo "sha256:$(printf '%064d' 1)"
"""
ORAS = r"""
case "$1 $2" in
  "manifest fetch") cat "$REGISTRY/${3##*:}" ;;
  "manifest index") echo "index ${4##*:} ${5##*:} ${6##*:}" >> "$LOG"; echo '{}' > "$REGISTRY/${4##*:}" ;;
  "push "*)
    tag="${2##*:}"
    [ "$tag" != "${PUSH_FAILS-}" ] || exit 1
    for last; do :; done
    echo "push $tag" >> "$LOG"
    echo "{\"layers\":[{\"digest\":\"sha256:$(shasum -a 256 "${last%%:*}" | cut -d' ' -f1)\"}]}" > "$REGISTRY/$tag" ;;
  *) echo "unexpected: $*" >&2; exit 99 ;;
esac
"""
ALL = [f"push {VERSION}-arm64", f"push {VERSION}-amd64", f"index {VERSION} {VERSION}-arm64 {VERSION}-amd64"]


class Case(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for name in ("bin", "out", "registry"):
            (self.root / name).mkdir()
        self.log = self.root / "log"
        self.log.write_text("")

    def tool(self, name: str, body: str) -> None:
        path = self.root / "bin" / name
        path.write_text(f"#!/bin/bash\n{body}\n")
        path.chmod(0o755)

    def run_script(self, *argv: object, path: str = os.environ["PATH"], **env: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(a) for a in argv], capture_output=True, text=True, timeout=60,
            env={"PATH": f"{self.root / 'bin'}{os.pathsep}{path}", "HOME": str(self.root), "LOG": str(self.log),
                 "REGISTRY": str(self.root / "registry"), **env},
        )


class PushTests(Case):
    def setUp(self) -> None:
        super().setUp()
        self.tool("crane", CRANE)
        self.tool("oras", ORAS)

    def disk(self, arch: str) -> str:
        name = f"runtime-gvisor-{VERSION}-{arch}.raw.gz"
        data = f"disk {arch}".encode()
        digest = hashlib.sha256(data).hexdigest()
        (self.root / "out" / name).write_bytes(data)
        (self.root / "out" / f"{name}.sha256").write_text(f"{digest}  {name}\n")
        return f"sha256:{digest}"

    def push(self, **env: str) -> subprocess.CompletedProcess:
        return self.run_script("bash", PUSH, VERSION, self.root / "out", **env)

    def calls(self) -> list[str]:
        return self.log.read_text().splitlines()

    def test_both_arches_then_the_index(self) -> None:
        arm64, amd64 = self.disk("arm64"), self.disk("amd64")
        result = self.push()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), ALL)
        self.assertIn(f"arm64 layer {arm64} size 10", result.stdout)
        self.assertIn(f"amd64 layer {amd64} size 10", result.stdout)

    def test_without_arm64_nothing_is_published(self) -> None:
        self.disk("amd64")
        self.assert_nothing_published(self.push())

    def test_without_amd64_nothing_is_published(self) -> None:
        self.disk("arm64")
        self.assert_nothing_published(self.push())

    def assert_nothing_published(self, result: subprocess.CompletedProcess) -> None:
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nothing was pushed", result.stderr)
        self.assertEqual(self.calls(), [])

    def test_a_damaged_disk_publishes_nothing(self) -> None:
        self.disk("arm64")
        self.disk("amd64")
        (self.root / "out" / f"runtime-gvisor-{VERSION}-amd64.raw.gz").write_text("cut")
        self.assertNotEqual(self.push().returncode, 0)
        self.assertEqual(self.calls(), [])

    def test_an_interrupted_push_can_be_repeated(self) -> None:
        self.disk("arm64")
        self.disk("amd64")
        self.assertNotEqual(self.push(PUSH_FAILS=f"{VERSION}-amd64").returncode, 0)
        self.assertEqual(self.calls(), ALL[:1])
        result = self.push()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), ALL)

    def test_a_published_tag_never_moves(self) -> None:
        self.disk("arm64")
        self.disk("amd64")
        other = json.dumps({"layers": [{"digest": "sha256:" + "0" * 64}]})
        for tag in (VERSION, f"{VERSION}-arm64", f"{VERSION}-amd64"):
            with self.subTest(tag=tag):
                published = self.root / "registry" / tag
                published.write_text(other)
                result = self.push()
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("REFUSED", result.stderr)
                self.assertEqual(self.calls(), [])
                published.unlink()

    def test_a_failed_lookup_publishes_nothing(self) -> None:
        self.disk("arm64")
        self.disk("amd64")
        self.assertEqual(self.push(LOOKUP_FAILS=f"{VERSION}-amd64").returncode, 2)
        self.assertEqual(self.calls(), [])


IPTABLES = r"""
[ "$1 $2 $3" = "-w -t raw" ] || exit 99
case "$4 $5" in
  "-S CUA_IPOPTS")
    [ -n "$CHAIN" ] || exit 1
    echo "-N CUA_IPOPTS"
    [ "$CHAIN" = empty ] || echo '-A CUA_IPOPTS -p igmp -j RETURN'
    [ "$CHAIN" != full ] || echo '-A CUA_IPOPTS -m u32 --u32 "0x0>>0x18&0xf=0x6:0xf" -j DROP' ;;
  "-C PREROUTING") [ "$JUMP" = yes ] ;;
  *) exit 99 ;;
esac
"""


class IpoptsStatusTests(Case):
    """The iptables fallback, on an image without nft."""

    def test_loaded_means_drop_rule_and_jump(self) -> None:
        self.tool("iptables", IPTABLES)
        (self.root / "bin/grep").symlink_to(shutil.which("grep"))
        for chain, jump, loaded in (("full", "yes", True), ("full", "no", False), ("partial", "yes", False),
                                    ("empty", "yes", False), ("", "no", False)):
            with self.subTest(chain=chain, jump=jump):
                result = self.run_script("/bin/sh", GUARD, "status", path="/nonexistent", CHAIN=chain, JUMP=jump)
                self.assertEqual(result.returncode == 0, loaded, result.stderr)
                self.assertEqual("not loaded" in result.stderr, not loaded)


if __name__ == "__main__":
    unittest.main()
