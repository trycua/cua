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
APPIMAGE = f"cua-spaces-{VERSION}-linux-x64.AppImage"
CHECK_ISSUER = "https://token.actions.githubusercontent.com"
CHECKSUM_ONLY = "(checksums verified, signatures not checked)"

LOG = 'printf "%s %s\\n" "${0##*/}" "$*" >>"$STUB_LOG"\n'
# The fake disk image is a tar archive.
HDIUTIL = LOG + """
[ "$1" = attach ] || exit 0
while [ $# -gt 1 ]; do [ "$1" != -mountpoint ] || mnt="$2"; shift; done
tar -xf "$1" -C "$mnt"
"""
DITTO = LOG + 'cp -R "$1" "$2"\n'
# STUB_SIGNED_FILE limits the bad signature to one file; the rest are Cua's.
CODESIGN = LOG + """
case "$*" in *"/${STUB_SIGNED_FILE:-}") ;; *) [ -z "${STUB_SIGNED_FILE:-}" ] || STUB_SIGNATURE=ok ;; esac
case "$*" in
*--strict*)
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
*anchor*) [ "$STUB_SIGNATURE" != forged-team ] && [ "$STUB_SIGNATURE" != wrong-bundle-id ] || exit 3 ;;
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
        for name in ("cua-netgw", "cua-vz", "cua-spacesd-linux-x86_64"):
            fake_tool(stage, name)
        with tarfile.open(stage / MAC_CLI, "w:gz") as archive:
            for name in ("cua", "cua-netgw", "cua-vz", "cua-spacesd-linux-x86_64"):
                archive.add(stage / name, arcname=name)
        with tarfile.open(stage / DMG, "w") as archive:
            archive.add(stage / "Cua Spaces.app", arcname="Cua Spaces.app")
        (stage / APPIMAGE).write_text("#!/bin/sh\necho cua-spaces\n")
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
        for name in (CLI, MAC_CLI, DMG, APPIMAGE):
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
        self.assertIn('identifier "com.trycua.spaces.macos"', staged[2])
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
            ("wrong-bundle-id", "was not made with the Apple Developer ID"),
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

    def test_existing_app_is_restored_when_replacement_mv_fails(self):
        real_mv = self.tools / "mv"
        fake_tool(
            self.bin,
            "mv",
            LOG
            + 'src=""\n'
            + 'for a in "$@"; do\n'
            + '    case "$a" in -*) continue ;; esac\n'
            + '    src="$a"; break\n'
            + 'done\n'
            + 'case "$src" in */.cua-spaces.*/"Cua Spaces.app") echo "simulated mv failure" >&2; exit 1 ;; esac\n'
            + f'exec "{real_mv}" "$@"\n',
        )
        self.refused_app("could not install Cua Spaces.app")
        self.assertEqual(len(self.calls("mv")), 3, self.log.read_text())

    def test_existing_app_is_restored_by_cleanup_on_mid_swap_exit(self):
        script = self.home / "install-interrupt.sh"
        original = SCRIPT.read_text()
        target_line = '    if ! mv -- "$staged" "$app_path"; then'
        self.assertIn(target_line, original)
        script.write_text(original.replace(target_line, "    exit 130\n" + target_line, 1))
        release = self.publish()
        result = subprocess.run(
            ["sh", str(script), "--yes", "--no-onboarding", "--prefix", str(self.prefix), "--app-only"],
            env={
                "PATH": f"{self.bin}{os.pathsep}{self.tools}", "HOME": str(self.home), "TMPDIR": str(self.tmpdir),
                "CUA_HOME": str(self.home / ".cua"), "CUA_TELEMETRY": "0",
                "CUA_INSTALL_OS": "Darwin", "CUA_INSTALL_ARCH": "x86_64",
                "CUA_INSTALL_MANIFEST_URL": f"{self.base}/{release.name}/release-artifacts.json",
                "STUB_LOG": str(self.log), "STUB_SIGNATURE": "ok", "STUB_GATEKEEPER": "ok",
            },
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=60,
        )
        self.assertEqual(result.returncode, 130, result.stdout)
        self.assertEqual([p.name for p in self.apps.iterdir()], ["Cua Spaces.app"])
        self.assertTrue(self.old.exists(), "cleanup must restore the previous app")
        self.assertFalse((self.app / "Contents" / "new").exists())
        self.assertEqual(list(self.tmpdir.iterdir()), [], "temporary files left behind")

    def test_the_summary_says_the_apple_signatures_were_checked(self):
        result = self.install(self.publish(), "--select", "spaces", os_name="Darwin")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("the Cua Spaces app (checksums and Apple signatures verified).", result.stdout)


class MacosCli(InstallerCase):
    PROGRAMS = {"cua": "cua", "cua-vz": "ai.cua.vz", "cua-netgw": "ai.cua.netgw"}
    BAD = (
        ("unsigned", "missing or not valid"),
        ("tampered", "missing or not valid"),
        ("adhoc", "is not from Cua AI, Inc."),
        ("other-team", "is not from Cua AI, Inc."),
        ("longer-team", "is not from Cua AI, Inc."),
        ("forged-team", "was not made with the Apple Developer ID"),
    )

    def setUp(self):
        super().setUp()
        fake_tool(self.bin, "codesign", CODESIGN)
        self.target = self.prefix / "bin" / "cua-spaces"
        fake_tool(self.target.parent, "cua-spaces", 'echo "cua 1.0.0"\n')
        self.old = self.target.read_text()

    def install_cli(self, os_name="Darwin", **env):
        return self.install(self.publish(), "--cli-only", os_name=os_name, **env)

    def refused_cli(self, message: str, **env):
        self.refused(self.install_cli(**env), message)
        self.assertEqual([p.name for p in self.target.parent.iterdir()], ["cua-spaces"])
        self.assertEqual(self.target.read_text(), self.old, "the CLI already there must stay")

    def test_tools_signed_by_cua_are_installed(self):
        result = self.install_cli()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("Installed the command-line tools (checksums and Apple signatures verified).", result.stdout)
        self.assertNotEqual(self.target.read_text(), self.old)
        calls = self.calls("codesign")
        self.assertEqual(len(calls), 3 * len(self.PROGRAMS), calls)
        for name, identifier in self.PROGRAMS.items():
            integrity, _, requirement = [call for call in calls if call.endswith(f"/cli/{name}")]
            self.assertIn("--verify --strict", integrity)
            self.assertIn(f'identifier "{identifier}"', requirement)
            self.assertIn('certificate leaf[subject.OU] = "YCK386LBJ7"', requirement)

    def test_untrusted_tools_are_refused_and_nothing_is_replaced(self):
        for name in self.PROGRAMS:
            for signature, message in self.BAD:
                with self.subTest(name=name, signature=signature):
                    self.refused_cli(message, STUB_SIGNATURE=signature, STUB_SIGNED_FILE=name)

    def test_a_mac_without_codesign_is_refused(self):
        (self.bin / "codesign").unlink()
        tools = self.home / "tools"
        tools.mkdir()
        for tool in self.tools.iterdir():
            if tool.name != "codesign":
                (tools / tool.name).symlink_to(tool)
        self.refused_cli("codesign not found", PATH=f"{self.bin}{os.pathsep}{tools}")

    def test_linux_tools_need_no_apple_signature(self):
        result = self.install_cli(os_name="linux", STUB_SIGNATURE="unsigned")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.calls("codesign"), [])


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
        calls = self.calls("cosign")
        self.assertEqual(len(calls), 1)
        expected_id = f"https://github.com/trycua/cua/.github/workflows/cd-cua-sdk.yml@refs/tags/cua-sdk-v{VERSION}"
        self.assertIn(f"--certificate-identity {expected_id}", calls[0])
        self.assertIn(f"--certificate-oidc-issuer {CHECK_ISSUER}", calls[0])

    def test_cosign_and_minisign_failures_fail_closed(self):
        expected_id = f"https://github.com/trycua/cua/.github/workflows/cd-cua-sdk.yml@refs/tags/cua-sdk-v{VERSION}"
        fake_tool(self.bin, "cosign", LOG + "exit 1\n")
        self.refused_cli(self.cli(self.publish(".sigstore.json")), "cosign signature check failed")
        calls = self.calls("cosign")
        self.assertEqual(len(calls), 1)
        self.assertIn(f"--certificate-identity {expected_id}", calls[0])
        self.assertIn(f"--certificate-oidc-issuer {CHECK_ISSUER}", calls[0])
        (self.bin / "cosign").unlink()

        fake_tool(self.bin, "minisign", LOG + "exit 1\n")
        self.refused_cli(
            self.cli(self.publish(".minisig"), CUA_INSTALL_MINISIGN_PUBKEY="RWTEST"),
            "minisign signature check failed",
        )
        self.assertEqual(len(self.calls("minisign")), 1)

    def test_pinned_version_rejects_mismatched_cli_manifest_entry(self):
        fake_tool(self.bin, "cosign", LOG)
        release = self.publish(".sigstore.json")
        result = self.cli(release, "--version", "9.9.9")
        self.refused_cli(result, "no release identity")
        self.assertIn(f"manifest CLI version {VERSION} does not match requested --version 9.9.9", result.stdout)
        self.assertEqual(self.calls("cosign"), [])

        ok = self.cli(release, "--version", f"v{VERSION}")
        self.assertEqual(ok.returncode, 0, ok.stdout)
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

    def test_a_link_at_cua_is_replaced_not_followed(self):
        bindir = self.prefix / "bin"
        bindir.mkdir(parents=True)
        victim_file = self.home / "victim-file"
        victim_file.write_text("keep\n")
        (bindir / "cua").symlink_to(victim_file)
        result = self.cli(self.publish())
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(victim_file.read_text(), "keep\n")
        self.assertTrue((bindir / "cua").is_symlink())
        self.assertEqual(os.readlink(bindir / "cua"), "cua-spaces")
        self.assertEqual(sorted(p.name for p in bindir.iterdir()), ["cua", "cua-spaces"])

        victim_dir = self.home / "victim-dir"
        victim_dir.mkdir()
        (bindir / "cua").unlink()
        (bindir / "cua").symlink_to(victim_dir)
        result = self.cli(self.publish())
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(list(victim_dir.iterdir()), [])
        self.assertTrue((bindir / "cua").is_symlink())
        self.assertEqual(os.readlink(bindir / "cua"), "cua-spaces")
        self.assertEqual(sorted(p.name for p in bindir.iterdir()), ["cua", "cua-spaces"])

        (bindir / "cua").unlink()
        (bindir / "cua").mkdir()
        result = self.cli(self.publish())
        self.refused(result, "is a directory")
        self.assertTrue((bindir / "cua").is_dir() and not (bindir / "cua").is_symlink())

    def test_a_link_at_desktop_entry_is_replaced_not_followed(self):
        for name in ("qemu-img", f"qemu-system-{os.uname().machine}"):
            fake_tool(self.bin, name)
        desktop_dir = self.prefix / "share" / "applications"
        desktop_dir.mkdir(parents=True)
        desktop = desktop_dir / "cua-spaces.desktop"
        victim_file = self.home / "desktop-victim"
        victim_file.write_text("keep\n")
        desktop.symlink_to(victim_file)
        result = self.install(self.publish(), "--app-only", os_name="linux")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(victim_file.read_text(), "keep\n")
        self.assertFalse(desktop.is_symlink())
        self.assertIn("[Desktop Entry]", desktop.read_text())
        self.assertEqual(desktop.stat().st_mode & 0o777, 0o644)
        self.assertEqual([p.name for p in desktop_dir.iterdir()], ["cua-spaces.desktop"])

        victim_dir = self.home / "desktop-victim-dir"
        victim_dir.mkdir()
        desktop.unlink()
        desktop.symlink_to(victim_dir)
        result = self.install(self.publish(), "--app-only", os_name="linux")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(list(victim_dir.iterdir()), [])
        self.assertFalse(desktop.is_symlink())
        self.assertIn("[Desktop Entry]", desktop.read_text())
        self.assertEqual([p.name for p in desktop_dir.iterdir()], ["cua-spaces.desktop"])

        desktop.unlink()
        desktop.mkdir()
        result = self.install(self.publish(), "--app-only", os_name="linux")
        self.refused(result, "is a directory")
        self.assertTrue(desktop.is_dir() and not desktop.is_symlink())

    def test_remote_manifest_cannot_direct_fetch_to_loopback_http(self):
        fake_manifest = self.home / "remote-manifest.json"
        remote_url = "https://example.invalid/release-artifacts.json"
        fake_tool(
            self.bin,
            "curl",
            LOG
            + 'out=""\n'
            + 'url=""\n'
            + 'while [ $# -gt 0 ]; do\n'
            + '    if [ "$1" = -o ]; then out="$2"; shift 2; continue; fi\n'
            + '    url="$1"; shift\n'
            + 'done\n'
            + f'if [ "$url" = "{remote_url}" ]; then cp "{fake_manifest}" "$out"; exit 0; fi\n'
            + 'echo "unexpected curl to $url" >&2; exit 99\n',
        )
        base_release = self.publish()
        template = (base_release / "release-artifacts.json").read_text()
        for host in ("http://127.0.0.1:9999", "http://localhost:9999", "http://[::1]:9999"):
            with self.subTest(host=host):
                self.log.write_text("")
                fake_manifest.write_text(template.replace(f'"url":"{CLI}"', f'"url":"{host}/{CLI}"'))
                result = self.cli(base_release, CUA_INSTALL_MANIFEST_URL=remote_url)
                self.refused_cli(result, "loopback http://")
                self.assertEqual(len(self.calls("curl")), 1, self.log.read_text())

        self.log.write_text("")
        fake_manifest.write_text(template.replace(f'"url":"{CLI}"', f'"url":"http://127.0.0.1:9999/{CLI}"'))
        result = self.cli(base_release, CUA_INSTALL_MANIFEST_URL=f"file://{fake_manifest}")
        self.refused_cli(result, "loopback http://")
        self.assertEqual(self.calls("curl"), [])

    def test_artifact_name_starting_with_dash_is_refused(self):
        release = self.publish()
        path = release / "release-artifacts.json"
        path.write_text(path.read_text().replace(f'"name":"{CLI}"', '"name":"-evil"'))
        self.refused_cli(self.cli(release), "bad artifact name")


if __name__ == "__main__":
    unittest.main()
