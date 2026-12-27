"""Signature checks in install.sh (python3 -m unittest discover scripts/install/tests).

The macOS app: fake hdiutil, ditto, xattr, codesign and spctl stand in for
Apple's tools, so the decisions run on every platform. run.sh also installs a
real disk image with the real codesign on macOS. The downloads: fake cosign and
minisign, against manifests with and without signatures.
"""

import http.server
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

from host_tools import fake_tool, host_tools

HERE = Path(__file__).resolve().parent
SCRIPT = HERE.parent / "install.sh"
MANIFEST_TOOL = HERE.parent / "release_manifest.py"
VERSION = "1.2.3"
CLI = f"cua-cli-{VERSION}-linux-x64.tar.gz"
MAC_CLI = f"cua-cli-{VERSION}-darwin-x64.tar.gz"
DMG = f"cua-spaces-{VERSION}-darwin-universal.dmg"
CHECKSUM_ONLY = "(checksums verified, signatures not checked)"

LOG = 'printf "%s %s\\n" "${0##*/}" "$*" >>"$STUB_LOG"\n'
# The fake disk image is a tar archive.
HDIUTIL = LOG + """
[ "$1" = attach ] || exit 0
while [ $# -gt 1 ]; do [ "$1" != -mountpoint ] || mnt="$2"; shift; done
tar -xf "$1" -C "$mnt"
"""
DITTO = LOG + 'cp -R "$1" "$2"\n'
CODESIGN = LOG + """
case "$*" in
*--deep*)
    case "$STUB_SIGNATURE" in
    unsigned) echo "code object is not signed at all" >&2; exit 1 ;;
    tampered) echo "a sealed resource is missing or invalid" >&2; exit 1 ;;
    esac ;;
-dv*)
    case "$STUB_SIGNATURE" in
    adhoc) team="not set" ;;
    other-team) team=ZZZZZZZZZZ ;;
    longer-team) team=YCK386LBJ7X ;;
    *) team=YCK386LBJ7 ;;
    esac
    printf 'Identifier=com.trycua.spaces.macos\\nTeamIdentifier=%s\\n' "$team" >&2 ;;
*anchor*) [ "$STUB_SIGNATURE" != forged-team ] || exit 3 ;;
esac
exit 0
"""
SPCTL = LOG + """
n="$(grep -c '^spctl' "$STUB_LOG")"
case "$STUB_GATEKEEPER" in
denied) echo "rejected" >&2; exit 3 ;;
denied-once) [ "$n" -gt 1 ] || exit 3 ;;
broken) exit 1 ;;
esac
exit 0
"""


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


class InstallerCase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)
        cls.root = Path(cls.tmp.name)
        cls.release = cls.root / "release"
        cls.release.mkdir()
        cls.tools = host_tools(cls.root / "tools")
        stage = cls.root / "stage"
        fake_tool(stage, "cua", f'[ "$1" = --version ] && echo "cua {VERSION}"\nexit 0\n')
        app = stage / "Cua Spaces.app" / "Contents"
        app.mkdir(parents=True)
        (app / "new").write_text("new\n")
        with tarfile.open(stage / CLI, "w:gz") as archive:
            archive.add(stage / "cua", arcname="cua")
        shutil.copy(stage / CLI, stage / MAC_CLI)
        with tarfile.open(stage / DMG, "w") as archive:
            archive.add(stage / "Cua Spaces.app", arcname="Cua Spaces.app")
        cls.stage = stage
        handler = lambda *a, **k: Quiet(*a, directory=str(cls.release), **k)  # noqa: E731
        cls.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        cls.addClassCleanup(cls.server.server_close)
        cls.addClassCleanup(cls.server.shutdown)
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.base = f"http://127.0.0.1:{cls.server.server_address[1]}"

    def setUp(self):
        self.home = Path(tempfile.mkdtemp(dir=self.root))
        self.bin = self.home / "fakes"
        self.bin.mkdir()
        self.log = self.home / "calls"
        self.log.touch()
        self.prefix = self.home / "p"
        self.tmpdir = self.home / "tmp"
        self.tmpdir.mkdir()

    def publish(self, *signatures: str) -> Path:
        """A release directory whose files carry these signature suffixes."""
        out = Path(tempfile.mkdtemp(dir=self.release))
        out.chmod(0o755)
        for name in (CLI, MAC_CLI, DMG):
            shutil.copy(self.stage / name, out / name)
            for suffix in signatures:
                (out / (name + suffix)).write_text("{}\n")
        for component in ("cli", "app"):
            subprocess.run(
                ["python3", str(MANIFEST_TOOL), "--component", component, "--version", VERSION,
                 "--dir", str(out), "--merge", str(out / "release-artifacts.json"),
                 "--out", str(out / "release-artifacts.json")],
                check=True, capture_output=True)
        return out

    def install(self, release: Path, *args: str, os_name="linux", **env):
        return subprocess.run(
            ["sh", str(SCRIPT), "--yes", "--no-onboarding", "--prefix", str(self.prefix), *args],
            env={
                "PATH": f"{self.bin}{os.pathsep}{self.tools}", "HOME": str(self.home), "TMPDIR": str(self.tmpdir),
                "CUA_HOME": str(self.home / ".cua"), "CUA_TELEMETRY": "0",
                "CUA_INSTALL_OS": os_name, "CUA_INSTALL_ARCH": "x86_64",
                "CUA_INSTALL_MANIFEST_URL": f"{self.base}/{release.name}/release-artifacts.json",
                "STUB_LOG": str(self.log), "STUB_SIGNATURE": "ok", "STUB_GATEKEEPER": "ok", **env,
            },
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=60)

    def calls(self, tool: str) -> list[str]:
        return [line for line in self.log.read_text().splitlines() if line.startswith(tool + " ")]

    def refused(self, result, message: str) -> None:
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(message, result.stdout)
        self.assertNotIn("Installed ", result.stdout)
        self.assertEqual(list(self.tmpdir.iterdir()), [], "temporary files left behind")


class MacosApp(InstallerCase):
    def setUp(self):
        super().setUp()
        for name, body in (("hdiutil", HDIUTIL), ("ditto", DITTO), ("xattr", LOG),
                           ("codesign", CODESIGN), ("spctl", SPCTL)):
            fake_tool(self.bin, name, body)
        fake_tool(self.bin, "sleep")
        self.apps = self.prefix / "Applications"
        self.app = self.apps / "Cua Spaces.app"
        self.old = self.app / "Contents" / "old"
        self.old.parent.mkdir(parents=True)
        self.old.write_text("old\n")

    def install_app(self, **env):
        return self.install(self.publish(), "--app-only", os_name="Darwin", **env)

    def refused_app(self, message: str, **env):
        self.refused(self.install_app(**env), message)
        self.assertEqual([p.name for p in self.apps.iterdir()], ["Cua Spaces.app"])
        self.assertTrue(self.old.exists(), "the app already there must stay")
        self.assertFalse((self.app / "Contents" / "new").exists())

    def test_an_app_signed_by_cua_replaces_the_old_one(self):
        result = self.install_app()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("Installed the Cua Spaces app (signatures verified).", result.stdout)
        self.assertEqual([p.name for p in self.apps.iterdir()], ["Cua Spaces.app"])
        self.assertTrue((self.app / "Contents" / "new").exists())
        self.assertFalse(self.old.exists())
        # The staged copy is what is checked, without the disk image's attribute.
        staged = [call for call in self.calls("codesign") if "/.cua-spaces." in call]
        self.assertEqual(len(staged), 3, self.log.read_text())
        self.assertIn("--verify --deep --strict --verbose=2", staged[0])
        self.assertIn('certificate leaf[subject.OU] = "YCK386LBJ7"', staged[2])
        log = self.log.read_text()
        self.assertLess(log.index("xattr -d com.apple.FinderInfo"), log.index("codesign --verify"))

    def test_untrusted_apps_are_refused(self):
        for signature, message in (
            ("unsigned", "missing or not valid"),
            ("tampered", "missing or not valid"),
            ("adhoc", "is not from Cua AI, Inc."),
            ("other-team", "is not from Cua AI, Inc."),
            ("longer-team", "is not from Cua AI, Inc."),
            ("forged-team", "was not made with the Apple Developer ID"),
        ):
            with self.subTest(signature):
                self.refused_app(message, STUB_SIGNATURE=signature)

    def test_a_gatekeeper_denial_is_retried_then_refused(self):
        self.refused_app("Gatekeeper did not accept", STUB_GATEKEEPER="denied")
        self.assertEqual(len(self.calls("spctl")), 3)

    def test_a_transient_gatekeeper_denial_installs(self):
        result = self.install_app(STUB_GATEKEEPER="denied-once")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(len(self.calls("spctl")), 2)

    def test_a_failing_gatekeeper_check_is_refused_without_retries(self):
        self.refused_app("Gatekeeper did not accept", STUB_GATEKEEPER="broken")
        self.assertEqual(len(self.calls("spctl")), 1)

    def test_a_linked_app_is_replaced_not_followed(self):
        elsewhere = self.home / "elsewhere"
        self.app.rename(elsewhere)
        self.app.symlink_to(elsewhere)
        result = self.install_app()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertFalse(self.app.is_symlink())
        self.assertTrue((elsewhere / "Contents" / "old").exists())

    def test_the_summary_says_only_the_app_was_signature_checked(self):
        result = self.install(self.publish(), "--select", "spaces", os_name="Darwin")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("(checksums verified, signature verified only for the app)", result.stdout)


class DownloadSignatures(InstallerCase):
    def cli(self, release: Path, *args: str, **env):
        return self.install(release, "--cli-only", *args, **env)

    def refused_cli(self, result, message: str):
        self.refused(result, message)
        self.assertFalse((self.prefix / "bin").exists())

    def test_without_a_tool_the_summary_does_not_claim_a_signature(self):
        for signatures in ((), (".sigstore.json",), (".minisig",)):
            with self.subTest(signatures):
                result = self.cli(self.publish(*signatures))
                self.assertEqual(result.returncode, 0, result.stdout)
                self.assertIn(CHECKSUM_ONLY, result.stdout)
                self.assertNotIn("signatures verified", result.stdout)

    def test_require_signature_without_a_tool_is_refused(self):
        for signatures in ((), (".sigstore.json",), (".minisig",)):
            with self.subTest(signatures):
                self.refused_cli(self.cli(self.publish(*signatures), "--require-signature"), "no verifiable signature")

    def test_cosign_verifies(self):
        fake_tool(self.bin, "cosign", LOG)
        result = self.cli(self.publish(".sigstore.json"), "--require-signature")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("Installed the command-line tools (signatures verified).", result.stdout)
        self.assertEqual(len(self.calls("cosign")), 1)

    def test_cosign_refuses_a_manifest_that_lists_no_signature(self):
        fake_tool(self.bin, "cosign", LOG)
        for signatures in ((), (".minisig",)):
            with self.subTest(signatures):
                self.refused_cli(self.cli(self.publish(*signatures)), "lists no cosign signature")

    def test_a_listed_signature_that_is_missing_is_refused(self):
        for tool, suffix in (("cosign", ".sigstore.json"), ("minisign", ".minisig")):
            with self.subTest(tool):
                fake_tool(self.bin, tool, LOG)
                release = self.publish(suffix)
                (release / (CLI + suffix)).unlink()
                self.refused_cli(self.cli(release, CUA_INSTALL_MINISIGN_PUBKEY="RWTEST"), "download failed")
                (self.bin / tool).unlink()

    def test_a_minisign_key_makes_the_signature_mandatory(self):
        key = {"CUA_INSTALL_MINISIGN_PUBKEY": "RWTEST"}
        self.refused_cli(self.cli(self.publish(".minisig"), **key), "minisign is not installed")
        fake_tool(self.bin, "minisign", LOG)
        self.refused_cli(self.cli(self.publish(), **key), "lists no minisign signature")
        result = self.cli(self.publish(".minisig"), **key)
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("(signatures verified)", result.stdout)

    def test_minisign_without_a_key_does_not_skip_a_listed_signature(self):
        fake_tool(self.bin, "minisign", LOG)
        self.refused_cli(self.cli(self.publish(".minisig")), "no minisign key")

    def test_a_checksum_mismatch_is_refused_before_the_signature(self):
        fake_tool(self.bin, "cosign", LOG)
        release = self.publish(".sigstore.json")
        manifest = json.loads((release / "release-artifacts.json").read_text())
        good = {a["name"]: a["sha256"] for a in manifest["artifacts"]}[CLI]
        path = release / "release-artifacts.json"
        path.write_text(path.read_text().replace(good, "0" * 64))
        self.refused_cli(self.cli(release), "checksum mismatch")
        self.assertEqual(self.calls("cosign"), [])

    def test_a_link_at_the_target_is_replaced_not_followed(self):
        victim = self.home / "victim"
        victim.write_text("keep\n")
        (self.prefix / "bin").mkdir(parents=True)
        (self.prefix / "bin" / "cua-spaces").symlink_to(victim)
        result = self.cli(self.publish())
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(victim.read_text(), "keep\n")
        self.assertFalse((self.prefix / "bin" / "cua-spaces").is_symlink())
        self.assertEqual(sorted(p.name for p in (self.prefix / "bin").iterdir()), ["cua", "cua-spaces"])


if __name__ == "__main__":
    unittest.main()
