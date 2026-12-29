"""Downloads baked into images are pinned and verified, and fail closed.

Runs the real scripts and Dockerfile RUN blocks with fake curl, codesign,
hdiutil and friends, so the decisions are checked on every platform without a
network, a VM or Apple's tools. Scripts that touch /Applications run from a
copy whose absolute paths point into the test's temporary directory.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SPACES_SCRIPTS = ROOT / "apps/cua-spaces/scripts"
GOLDEN = SPACES_SCRIPTS / "golden"
CUA_TEAM = "YCK386LBJ7"
DRIVER_ID = "com.trycua.driver.local"
SPACESD_ID = "com.trycua.cua-env-driver"

LOG = 'printf "%s %s\\n" "${0##*/}" "$*" >>"$STUB_LOG"\n'
STUBS = {
    # Serves $STUB_SERVER/<basename of the URL>.
    "curl": LOG
    + """
out= url=
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift ;;
    -w) echo 204; exit 0 ;;
    -K | -H | -X | -d | -m | --retry | --retry-delay | --proto | --proto-redir | --max-time) shift ;;
    -*) ;;
    *) url="$1" ;;
  esac
  shift
done
case "$url" in http://127.0.0.1:*) echo '{"ipAddress":"192.0.2.1"}'; exit 0 ;; esac
[ -f "$STUB_SERVER/${url##*/}" ] || exit 22
if [ -n "$out" ]; then cp "$STUB_SERVER/${url##*/}" "$out"; else cat "$STUB_SERVER/${url##*/}"; fi
""",
    "codesign": LOG
    + """
for path; do :; done
id="${STUB_ID:-}"
if [ -z "$id" ]; then
  case "$path" in *Driver*) id=com.trycua.driver.local ;; *) id=com.trycua.cua-env-driver ;; esac
fi
case "$*" in
  *--deep*) [ "${STUB_SIGNATURE:-}" != tampered ] || { echo "a sealed resource is missing or invalid" >&2; exit 1; } ;;
  -dv*) printf 'Identifier=%s\\nTeamIdentifier=%s\\n' "$id" "${STUB_TEAM:-YCK386LBJ7}" >&2 ;;
  *anchor*) [ "${STUB_SIGNATURE:-}" != forged ] || exit 3 ;;
esac
""",
    # Mounting "works" when the image exists: the volume holds $STUB_APP.
    "hdiutil": LOG
    + """
[ "$1" = attach ] || exit 0
[ -z "${STUB_NO_MOUNT:-}" ] || exit 1
while [ $# -gt 0 ]; do [ "$1" != -mountpoint ] || mnt="$2"; shift; done
mkdir -p "$mnt/$STUB_APP/Contents/MacOS"
echo fresh >"$mnt/$STUB_APP/Contents/MacOS/app"
""",
    "ditto": LOG + 'mkdir -p "$2" && cp -R "$1/." "$2/"\n',
    "pkgutil": LOG + 'printf "%s\\n" "$STUB_PKG"\nexit "${STUB_PKG_RC:-0}"\n',
    "sha256sum": 'exec shasum -a 256 "$@"\n',
    "sha512sum": 'exec shasum -a 512 "$@"\n',
}
for name in ("xattr", "defaults", "sshpass", "sleep", "sudo", "launchctl", "pkill"):
    STUBS[name] = LOG
STUBS["lume"] = LOG + 'case "$*" in *"echo ok"*) echo ok ;; esac\n'


def pins(path: Path) -> dict[str, str]:
    return dict(re.findall(r"^([A-Za-z0-9_]+)=(\S+)$", path.read_text(encoding="utf-8"), re.M))


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def tarball(mode: str, *members: str) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode=mode) as tar:
        for name in members:
            data = b'#!/bin/sh\necho \'{"version": "0.1.0"}\'\n'
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(data), 0o755
            tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


class StubCase(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.bin, self.server, self.home, self.apps = (
            self.tmp / d for d in ("bin", "server", "home", "apps")
        )
        for d in (self.bin, self.server, self.home, self.apps):
            d.mkdir()
        self.log = self.tmp / "log"
        self.log.touch()
        for name, body in STUBS.items():
            self.stub(name, body)

    def stub(self, name: str, body: str) -> None:
        path = self.bin / name
        path.write_text("#!/bin/bash\n" + body, encoding="utf-8")
        path.chmod(0o755)

    def run_cmd(self, *cmd: str, **env: str) -> subprocess.CompletedProcess[str]:
        base = {
            "PATH": f"{self.bin}:/usr/bin:/bin:/usr/sbin:/sbin",
            "HOME": str(self.home),
            "TMPDIR": str(self.tmp),
            "STUB_LOG": str(self.log),
            "STUB_SERVER": str(self.server),
        }
        return subprocess.run(
            cmd, env={**base, **env}, capture_output=True, text=True, timeout=60, check=False
        )

    def calls(self) -> str:
        return self.log.read_text(encoding="utf-8")

    def assert_refused(self, res: subprocess.CompletedProcess[str], text: str) -> None:
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn(text, res.stderr + res.stdout)


class VerifyHelperTests(StubCase):
    def helper(self, *args: str, **env: str) -> subprocess.CompletedProcess[str]:
        script = 'set -uo pipefail; . "$1/_verify.sh"; shift; "$@"'
        return self.run_cmd("bash", "-c", script, "bash", str(GOLDEN), *args, **env)

    def test_accepts_the_expected_team_and_bundle_id(self) -> None:
        for app, bundle_id in (("CuaDriverLocal.app", DRIVER_ID), ("Cua Spacesd.app", SPACESD_ID)):
            res = self.helper("verify_cua_app", app, bundle_id)
            self.assertEqual(res.returncode, 0, res.stderr)
        calls = self.calls()
        self.assertIn("codesign --verify --deep --strict", calls)
        self.assertIn(f'certificate leaf[subject.OU] = "{CUA_TEAM}"', calls)
        self.assertIn(f'identifier "{DRIVER_ID}"', calls)

    def test_refuses_every_other_signature(self) -> None:
        for env, text in (
            ({"STUB_TEAM": "not set"}, "signed by Apple team 'not set'"),
            ({"STUB_TEAM": "ZZZZZZZZZZ"}, "expected YCK386LBJ7"),
            ({"STUB_TEAM": CUA_TEAM + "X"}, "expected YCK386LBJ7"),
            ({"STUB_ID": "com.example.other"}, f"expected {DRIVER_ID}"),
            ({"STUB_SIGNATURE": "tampered"}, "missing or not valid"),
            ({"STUB_SIGNATURE": "forged"}, "not signed with the Apple Developer ID"),
        ):
            with self.subTest(env):
                self.assert_refused(
                    self.helper("verify_cua_app", "CuaDriverLocal.app", DRIVER_ID, **env), text
                )

    def test_needs_an_expected_team_and_identifier(self) -> None:
        for team, identifier in (("", "a.b"), ("not set", "a.b"), (CUA_TEAM, "")):
            res = self.helper("verify_apple_signature", "x.app", team, identifier)
            self.assert_refused(res, "no expected Apple team or identifier")

    def test_team_matches_the_installer(self) -> None:
        installer = (ROOT / "scripts/install/install.sh").read_text(encoding="utf-8")
        self.assertRegex(installer, rf"(?m)^\s*APPLE_TEAM=[\"']?{CUA_TEAM}\b")

    def test_fetch_verified(self) -> None:
        (self.server / "file").write_bytes(b"payload")
        dest = self.tmp / "dest"
        res = self.helper("fetch_verified", "https://h/file", sha256(b"payload"), str(dest))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(dest.read_bytes(), b"payload")
        self.assertIn("--proto =https --proto-redir =https", self.calls())
        for sha, text in (
            (sha256(b"other"), "expected"),
            ("", "no valid pinned SHA-256"),
            ("abc", "no valid pinned SHA-256"),
        ):
            with self.subTest(sha):
                res = self.helper("fetch_verified", "https://h/file", sha, str(dest))
                self.assert_refused(res, text)
                self.assertFalse(dest.exists())
        res = self.helper("fetch_verified", "https://h/missing", sha256(b""), str(dest))
        self.assert_refused(res, "could not download")

    def test_fetch_verified_refuses_plain_http(self) -> None:
        (self.server / "file").write_bytes(b"payload")
        res = self.helper("fetch_verified", "http://h/file", sha256(b"payload"), str(self.tmp / "d"))
        self.assert_refused(res, "not HTTPS")
        self.assertEqual(self.calls(), "")

    def install(self, **env: str) -> tuple[subprocess.CompletedProcess[str], Path]:
        dest = self.apps / "Vendor.app"
        (dest / "Contents").mkdir(parents=True, exist_ok=True)
        (dest / "Contents/stale").touch()
        env = {"STUB_APP": "Vendor.app", "STUB_ID": "v.app", "STUB_TEAM": "AAAAAAAAAA", **env}
        return (
            self.helper(
                "install_dmg_app", "v.dmg", str(dest), "AAAAAAAAAA", "v.app", tempfile.mkdtemp(dir=self.tmp), **env
            ),
            dest,
        )

    def test_install_dmg_app_verifies_before_quarantine_is_removed(self) -> None:
        res, dest = self.install()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((dest / "Contents/MacOS/app").read_text(), "fresh\n")
        self.assertFalse((dest / "Contents/stale").exists())
        calls = self.calls()
        self.assertNotIn("-noverify", calls)
        self.assertLess(calls.index("codesign --verify -R"), calls.index("com.apple.quarantine"))
        self.assertIn("hdiutil detach", calls)

    def test_install_dmg_app_leaves_nothing_when_a_check_fails(self) -> None:
        for env in (
            {"STUB_TEAM": "not set"},
            {"STUB_TEAM": "BBBBBBBBBB"},
            {"STUB_SIGNATURE": "tampered"},
            {"STUB_APP": "Other.app"},
        ):
            with self.subTest(env):
                self.log.write_text("")
                res, dest = self.install(**env)
                self.assertNotEqual(res.returncode, 0)
                self.assertFalse((dest / "Contents/MacOS").exists())
                self.assertNotIn("com.apple.quarantine", self.calls())
        res, _ = self.install(STUB_NO_MOUNT="1")
        self.assert_refused(res, "could not mount")

    def test_pkg_signature(self) -> None:
        good = (
            "   Status: signed by a developer certificate issued by Apple for distribution\n"
            "   Certificate Chain:\n    1. Developer ID Installer: Vendor (AAAAAAAAAA)"
        )
        ok = self.helper("verify_pkg_signature", "p.pkg", "AAAAAAAAAA", STUB_PKG=good)
        self.assertEqual(ok.returncode, 0, ok.stderr)
        for env in (
            {"STUB_PKG": good.replace("AAAAAAAAAA", "BBBBBBBBBB")},
            {"STUB_PKG": good.replace("issued by Apple for distribution", "(untrusted)")},
            {"STUB_PKG": "   Status: no signature", "STUB_PKG_RC": "1"},
        ):
            with self.subTest(env):
                res = self.helper("verify_pkg_signature", "p.pkg", "AAAAAAAAAA", **env)
                self.assertNotEqual(res.returncode, 0)


class GoldenScriptTests(StubCase):
    def setUp(self) -> None:
        super().setUp()
        self.scripts = self.tmp / "repo/apps/cua-spaces/scripts"
        shutil.copytree(SPACES_SCRIPTS, self.scripts)
        self.golden = self.scripts / "golden"
        # Never the real /Applications, processes or /tmp of this machine.
        for path in [*self.golden.glob("*.sh"), self.golden / "golden-required.txt"]:
            text = path.read_text(encoding="utf-8")
            text = text.replace("/Applications", str(self.apps)).replace("/usr/bin/pkill", "pkill")
            path.write_text(text, encoding="utf-8")

    def set_pins(self, **values: str) -> None:
        path = self.golden / "golden-pins.env"
        text = path.read_text(encoding="utf-8")
        for key, value in values.items():
            text, n = re.subn(rf"(?m)^{key}=.*$", f"{key}={value}", text)
            self.assertEqual(n, 1, key)
        path.write_text(text, encoding="utf-8")

    def run_golden(self, name: str, *args: str, **env: str) -> subprocess.CompletedProcess[str]:
        return self.run_cmd("bash", str(self.golden / name), *args, **env)

    def test_claude_code_install(self) -> None:
        version = pins(GOLDEN / "golden-pins.env")["CLAUDE_CODE_VERSION"]
        payload = f'#!/bin/sh\necho "{version} (Claude Code)"\n'.encode()
        (self.server / "claude").write_bytes(payload)
        signed = {"STUB_TEAM": "Q6L2SF6YDW", "STUB_ID": "com.anthropic.claude-code"}
        link = self.home / ".local/bin/claude"

        self.assert_refused(self.run_golden("install-agent-cli.sh", **signed), "expected 366bea1a")
        self.assertFalse(link.exists())

        self.set_pins(CLAUDE_CODE_SHA256=sha256(payload))
        res = self.run_golden("install-agent-cli.sh", **{**signed, "STUB_TEAM": "not set"})
        self.assert_refused(res, "signed by Apple team 'not set'")
        self.assertFalse(link.exists())

        res = self.run_golden("install-agent-cli.sh", **signed)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(link.resolve(), self.home / ".local/share/claude/versions" / version)

    def test_app_installers_stop_on_a_bad_digest_or_signature(self) -> None:
        self.stub("uname", "echo arm64\n")
        for script, key, app in (
            ("install-chrome.sh", "CHROME", "Google Chrome.app"),
            ("blender-setup.sh", "BLENDER", "Blender.app"),
            ("install-unity.sh", "UNITY_HUB", "Unity Hub.app"),
        ):
            with self.subTest(script):
                url = pins(GOLDEN / "golden-pins.env")[f"{key}_URL"]
                (self.server / url.rsplit("/", 1)[1]).write_bytes(b"image")
                self.log.write_text("")
                res = self.run_golden(script, STUB_APP=app)
                self.assert_refused(res, "has SHA-256")
                self.assertNotIn("hdiutil", self.calls())

                self.set_pins(**{f"{key}_SHA256": sha256(b"image")})
                res = self.run_golden(script, STUB_APP=app, STUB_TEAM="not set", STUB_ID="x")
                self.assert_refused(res, "signed by Apple team 'not set'")
                self.assertFalse((self.apps / app).exists())
                self.assertNotIn("com.apple.quarantine", self.calls())
                self.assertNotIn("--sign", self.calls())

    def bundles(self) -> Path:
        out = self.tmp / "bundles"
        for app in ("CuaDriverLocal.app", "Cua Spacesd.app"):
            (out / app).mkdir(parents=True)
        return out

    def test_agent_stack_refuses_daemons_cua_did_not_sign(self) -> None:
        for env in ({"STUB_TEAM": "not set"}, {"STUB_TEAM": "ZZZZZZZZZZ"}, {"STUB_ID": "x.y"}):
            with self.subTest(env):
                shutil.rmtree(self.tmp / "bundles", ignore_errors=True)
                res = self.run_golden("install-agent-stack.sh", STAGE=str(self.bundles()), **env)
                self.assert_refused(res, "verification failed")
                self.assertEqual(list(self.apps.iterdir()), [])
                self.assertNotIn("com.apple.quarantine", self.calls())

    def test_build_golden_refuses_daemons_cua_did_not_sign(self) -> None:
        out = str(self.bundles())
        for env in ({"STUB_TEAM": "not set"}, {"STUB_TEAM": "ZZZZZZZZZZ"}, {"STUB_ID": "x.y"}):
            with self.subTest(env):
                res = self.run_golden("build-golden.sh", "vm", BUNDLE_DIR=out, **env)
                self.assert_refused(res, "is not a Cua Developer ID build")
                self.assertNotIn(".app", re.sub(r"(?m)^codesign.*$", "", self.calls()))

    def test_build_macos_golden_checks_the_staged_daemons(self) -> None:
        out = self.bundles()
        (self.golden / "build-golden.sh").write_text(
            "# $REMOTE_SRC/sanitize-golden.sh $REMOTE_SRC/verify-golden.sh\necho PROVISIONED\n"
        )
        args = {
            "DRIVER_APP": str(out / "CuaDriverLocal.app"),
            "SPACESD_APP": str(out / "Cua Spacesd.app"),
        }
        script = str(self.scripts / "build-macos-golden.sh")
        for env in ({"STUB_TEAM": "not set"}, {"STUB_TEAM": "ZZZZZZZZZZ"}, {"STUB_ID": "x.y"}):
            with self.subTest(env):
                res = self.run_cmd("bash", script, **args, **env)
                self.assert_refused(res, "is not a Cua Developer ID build")
                self.assertNotIn("PROVISIONED", res.stdout)
        res = self.run_cmd("bash", script, **args)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("PROVISIONED", res.stdout)

    def test_verify_golden_gates_on_the_daemon_signatures(self) -> None:
        for app in ("CuaDriverLocal.app", "Cua Spacesd.app"):
            (self.apps / app / "Contents/MacOS").mkdir(parents=True)
        spacesd = self.apps / "Cua Spacesd.app/Contents/MacOS/cua-spacesd"
        spacesd.touch()
        spacesd.chmod(0o755)
        manifest = self.tmp / "required.txt"
        manifest.write_text(f"{self.apps}/CuaDriverLocal.app\n")
        res = self.run_golden("verify-golden.sh", str(manifest))
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        for team in ("not set", "ZZZZZZZZZZ"):
            res = self.run_golden("verify-golden.sh", str(manifest), STUB_TEAM=team)
            self.assert_refused(res, "MISSING Cua Developer ID signature")

    def test_agent_mcp_runs_the_installed_blender_server(self) -> None:
        res = self.run_golden("write-agent-mcp.sh")
        self.assertEqual(res.returncode, 0, res.stderr)
        spec = json.loads((self.home / ".cua/lazy-apps/blender.json").read_text())
        venv = ".local/share/blender-mcp/venv"
        self.assertEqual(
            spec["upstream"], {"command": f"{self.home}/{venv}/bin/blender-mcp", "args": []}
        )
        self.assertIn(venv, (GOLDEN / "blender-setup.sh").read_text(encoding="utf-8"))
        self.assertIn(f"~/{venv}/bin/blender-mcp", (GOLDEN / "golden-required.txt").read_text())


class GoldenPinTests(unittest.TestCase):
    def setUp(self) -> None:
        self.pins = pins(GOLDEN / "golden-pins.env")

    def test_no_unpinned_or_unchecked_install_remains(self) -> None:
        banned = {
            r"(curl|wget)[^|]*\|\s*(sudo\s+|env\s+)?(\S+=\S+\s+)*(ba|z)?sh\b": "a download piped to a shell",
            r"-noverify": "a disk image mounted without its checksum",
            r"(?i)\bmd5\b|_MD5": "MD5",
            r"\buvx\b[^\n]*blender-mcp": "an unpinned uvx blender-mcp",
            r"\bnpm (install|i)\b|\bnpx\b": "an npm install",
            r"git clone": "a clone of a moving branch",
            r"grep[^\n]*[\"']TeamIdentifier=[\"']": "a signature check that accepts any team",
        }
        scripts = [*GOLDEN.rglob("*.sh"), *GOLDEN.rglob("*.py"), SPACES_SCRIPTS / "build-macos-golden.sh"]
        self.assertGreater(len(scripts), 15)
        for path in scripts:
            text = path.read_text(encoding="utf-8")
            code = "\n".join(x for x in text.splitlines() if not x.lstrip().startswith("#"))
            for pattern, what in banned.items():
                self.assertIsNone(re.search(pattern, code), f"{path.name} has {what}")
            # Every download goes through fetch_verified; the rest is localhost.
            if path.name != "_verify.sh":
                for line in re.findall(r"(?m)^.*\bcurl\b.*https?:.*$", code):
                    allowed = r"http://127\.0\.0\.1|ghcr\.io/token"
                    self.assertRegex(line, allowed, f"{path.name} downloads without a check")
            for line in re.findall(r"(?m)^.*uv\" pip install\b(?:.*\\\n)*.*$", code):
                self.assertIn("--require-hashes", line, path.name)

    def test_pins_are_complete(self) -> None:
        for key, value in self.pins.items():
            if key.endswith("_URL"):
                name = key[: -len("_URL")]
                self.assertTrue(value.startswith("https://"), key)
                self.assertRegex(self.pins[f"{name}_SHA256"], r"^[0-9a-f]{64}$")
                version = self.pins.get(f"{name}_VERSION") or self.pins.get(f"{name}_COMMIT", "")
                self.assertIn(version, value, key)
            elif key.endswith("_TEAM"):
                self.assertRegex(value, r"^[A-Z0-9]{10}$")
            self.assertNotIn("latest", value)
        self.assertIn(self.pins["BLENDER_MCP_COMMIT"], self.pins["BLENDER_MCP_ADDON_URL"])
        self.assertIn(self.pins["UNITY_CHANGESET"], self.pins["UNITY_IL2CPP_URL"])
        self.assertRegex(self.pins["BLENDER_MCP_COMMIT"], r"^[0-9a-f]{40}$")

    def test_pins_match_the_macos_image(self) -> None:
        image = pins(ROOT / "libs/images/macos/versions.env")
        for key in ("VERSION", "URL", "SHA256"):
            for tool in ("CHROME", "UV"):
                self.assertEqual(self.pins[f"{tool}_{key}"], image[f"{tool}_{key}"])

    def test_requirements_are_locked_by_hash(self) -> None:
        for name, first in (
            ("blender-mcp", f"blender-mcp=={self.pins['BLENDER_MCP_VERSION']}"),
            ("helper", "pyobjc-framework-quartz=="),
        ):
            text = (GOLDEN / f"{name}-requirements.txt").read_text(encoding="utf-8")
            text = re.sub(r"(?m)^#.*\n", "", text).replace("\\\n", " ")
            self.assertIn(first, text)
            for line in text.splitlines():
                self.assertRegex(line, r"^[a-z0-9.-]+==\S+(\s+--hash=sha256:[0-9a-f]{64})+$")


def docker_run_block(path: Path, marker: str) -> str:
    """The shell body of the RUN that contains MARKER, as BuildKit runs it."""
    text = path.read_text(encoding="utf-8").replace("\\\n", "")
    line = next(x for x in text.splitlines() if x.startswith("RUN ") and marker in x)
    return re.sub(r"^RUN(\s+--\S+)*\s+", "", line)


class DockerfileSpacesdTests(StubCase):
    IMAGES = {
        "linux": ("amd64", "arm64"),
        "omarchy": ("amd64",),
    }
    ARCH = {"amd64": "x86_64", "arm64": "aarch64"}

    def build(self, image: str, arch: str, **args: str) -> subprocess.CompletedProcess[str]:
        path = ROOT / "libs/images" / image / "Dockerfile"
        self.root = Path(tempfile.mkdtemp(dir=self.tmp))
        for d in ("usr/local/bin", "tmp", "etc"):
            (self.root / d).mkdir(parents=True)
        block = docker_run_block(path, "bin=/usr/local/bin/cua-spacesd;")
        block = re.sub(r"(?<![\w}/.])/(usr/local/bin|tmp|etc)\b", rf"{self.root}/\1", block)
        self.stub("ldd", "exit 0\n")
        # -o/-g need root and GNU-only tar flags are not in every tar.
        self.stub("install", 'for f; do src="$last"; last="$f"; done; cp "$src" "$last"; chmod 755 "$last"\n')
        self.stub("tar", 'a=(); for x; do case "$x" in --no-same-*) ;; *) a+=("$x") ;; esac; done; exec /usr/bin/tar "${a[@]}"\n')
        env = dict(re.findall(r"(?m)^ARG (CUA_SPACESD_\w+)=(.*)$", path.read_text(encoding="utf-8")))
        return self.run_cmd(
            "sh", "-c", block, **{**env, "TARGETARCH": arch, "CUA_SPACESD_SOURCE": "release", **args}
        )

    def serve(self, arch: str) -> str:
        data = tarball("w:gz", "cua-spacesd")
        name = f"cua-spacesd-linux-{self.ARCH[arch]}.tar.gz"
        (self.server / name).write_bytes(data)
        # A matching checksum next to the archive must never be enough.
        (self.server / f"{name}.sha256").write_text(f"{sha256(data)}  {name}\n")
        return sha256(data)

    def each(self):
        for image, arches in self.IMAGES.items():
            for arch in arches:
                with self.subTest(image=image, arch=arch):
                    yield image, arch, self.serve(arch)

    def installed(self) -> bool:
        return (self.root / "usr/local/bin/cua-spacesd").exists()

    def test_default_release_uses_the_embedded_digest(self) -> None:
        for image, arch, sha in self.each():
            key = f"CUA_SPACESD_DEFAULT_SHA256_{arch.upper()}"
            res = self.build(image, arch, **{key: sha})
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertTrue(self.installed())
            self.assertEqual((self.root / "etc/cua-image/spacesd-release").read_text(), "0.1.0\n")

    def test_replaced_archive_is_refused_even_with_its_own_checksum(self) -> None:
        for image, arch, _ in self.each():
            self.assertNotEqual(self.build(image, arch).returncode, 0)
            self.assertFalse(self.installed())
            self.assertNotIn(".sha256", self.calls())

    def test_latest_is_refused(self) -> None:
        for image, arch, sha in self.each():
            for version in ("latest", "cua-spacesd-vlatest", "v"):
                res = self.build(image, arch, CUA_SPACESD_VERSION=version, CUA_SPACESD_SHA256=sha)
                self.assert_refused(res, "not latest")
                self.assertFalse(self.installed())
        self.assertNotIn("curl", self.calls())

    def test_other_release_needs_its_digest(self) -> None:
        for image, arch, sha in self.each():
            for bad in ("", "abc", "g" * 64, sha.upper() if sha.upper() != sha else "G" * 64):
                res = self.build(image, arch, CUA_SPACESD_VERSION="0.2.0", CUA_SPACESD_SHA256=bad)
                self.assert_refused(res, "needs CUA_SPACESD_SHA256")
            res = self.build(image, arch, CUA_SPACESD_VERSION="0.2.0", CUA_SPACESD_SHA256="0" * 64)
            self.assertNotEqual(res.returncode, 0)
            self.assertFalse(self.installed())
        res = self.build("linux", "amd64", CUA_SPACESD_VERSION="v0.2.0", CUA_SPACESD_SHA256=self.serve("amd64"))
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertTrue(self.installed())

    def test_both_images_pin_the_same_digests(self) -> None:
        linux, omarchy = (
            (ROOT / "libs/images" / i / "Dockerfile").read_text(encoding="utf-8") for i in self.IMAGES
        )
        for name in ("VERSION", "SHA256_AMD64"):
            pattern = rf"(?m)^ARG CUA_SPACESD_DEFAULT_{name}=(\S+)$"
            self.assertEqual(re.findall(pattern, linux), re.findall(pattern, omarchy))

    def test_no_dockerfile_trusts_a_checksum_next_to_its_file(self) -> None:
        for path in (ROOT / "libs/images").rglob("*Dockerfile"):
            text = path.read_text(encoding="utf-8")
            self.assertIsNone(re.search(r"\$\{?url\}?\.sha(256|512)", text), path)
            self.assertNotIn('" = latest ]', text, path)


class SpacesdDigestTests(StubCase):
    SCRIPT = ROOT / "scripts/images/with-spacesd-digest.sh"
    COSIGN = LOG + 'exit "${STUB_COSIGN_RC:-0}"\n'

    def setUp(self) -> None:
        super().setUp()
        cosign = ("#!/bin/bash\n" + self.COSIGN).encode()
        (self.server / "cosign-linux-amd64").write_bytes(cosign)
        self.stub("uname", '[ "$1" = -s ] && echo Linux || echo x86_64\n')
        text = self.SCRIPT.read_text(encoding="utf-8")
        text, n = re.subn(r"(cosign-linux-amd64 sha=)\w+", rf"\g<1>{sha256(cosign)}", text)
        self.assertEqual(n, 1)
        self.script = self.tmp / "with-spacesd-digest.sh"
        self.script.write_text(text, encoding="utf-8")
        self.sums = self.server / "SHA256SUMS"
        self.sums.write_text(f"{'a' * 64}  cua-spacesd-linux-x86_64.tar.gz\n")
        (self.server / "SHA256SUMS.sigstore.json").touch()

    def wrap(self, *args: str, script: Path | None = None, **env: str):
        return self.run_cmd("bash", str(script or self.script), *args, "echo", "RAN", **env)

    def test_release_passes_the_signed_digest(self) -> None:
        res = self.wrap("release", "0.9.9", "amd64")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stdout.strip(), f"RAN --build-arg CUA_SPACESD_SHA256={'a' * 64}")
        self.assertIn(
            "--certificate-identity https://github.com/trycua/cua/.github/workflows/"
            "cd-cua-spacesd.yml@refs/tags/cua-spacesd-v0.9.9 ",
            self.calls(),
        )

    def test_other_sources_run_unchanged(self) -> None:
        for source in ("local", "none"):
            res = self.wrap(source, "latest", "amd64")
            self.assertEqual((res.returncode, res.stdout), (0, "RAN\n"))
        self.assertEqual(self.calls(), "")

    def test_refusals_never_run_the_build(self) -> None:
        cases = [
            self.wrap("release", "latest", "amd64"),
            self.wrap("release", "", "amd64"),
            self.wrap("release", "0.9.9", "riscv64"),
            self.wrap("release", "0.9.9", "arm64"),
            self.wrap("release", "0.9.9", "amd64", STUB_COSIGN_RC="1"),
            self.wrap("release", "0.9.9", "amd64", script=self.SCRIPT),
        ]
        self.sums.write_text(self.sums.read_text() * 2)
        cases.append(self.wrap("release", "0.9.9", "amd64"))
        for i, res in enumerate(cases):
            with self.subTest(i):
                self.assertNotEqual(res.returncode, 0)
                self.assertNotIn("RAN", res.stdout)

    def test_release_files_build_through_it(self) -> None:
        for image in ("linux", "omarchy"):
            data = json.loads((ROOT / "libs/images" / image / "release.json").read_text())
            run = next(s for s in data["steps"] if s["id"] == "build/{arch}")["run"]
            self.assertEqual(
                run[:5],
                ["{root}/scripts/images/with-spacesd-digest.sh", "{spacesd_source}", "{spacesd_version}", "{arch}", "{cua}"],
            )
        self.assertTrue(os.access(self.SCRIPT, os.X_OK))


class InstallGvisorTests(StubCase):
    SCRIPT = ROOT / "scripts/images/install-gvisor.sh"

    def setUp(self) -> None:
        super().setUp()
        self.stub("docker", "echo '{}'\n")
        self.stub("uname", "echo x86_64\n")
        self.stub("sudo", LOG + '[ "$1" != install ] || cp "$4" "$5"\n')
        (self.tmp / "sbin").mkdir()
        self.script = self.tmp / "install-gvisor.sh"
        text = self.SCRIPT.read_text(encoding="utf-8")
        self.script.write_text(text.replace("/usr/local/bin", str(self.tmp / "sbin")))
        self.archive = tarball("w:bz2", "runsc", "containerd-shim-runsc-v1")
        self.sha = hashlib.sha512(self.archive).hexdigest()
        (self.server / "gvisor.tar.bz2").write_bytes(self.archive)
        (self.server / "gvisor.tar.bz2.sha512").write_text(f"{self.sha}  gvisor.tar.bz2\n")

    def install(self, **env: str) -> subprocess.CompletedProcess[str]:
        return self.run_cmd("bash", str(self.script), **env)

    def test_refuses_latest_and_unpinned_releases(self) -> None:
        for env, text in (
            ({"GVISOR_VERSION": "latest", "GVISOR_SHA512": self.sha}, "not latest"),
            ({"GVISOR_VERSION": "20261201.0"}, "needs GVISOR_SHA512"),
            ({"GVISOR_VERSION": "20261201.0", "GVISOR_SHA512": "abc"}, "needs GVISOR_SHA512"),
        ):
            with self.subTest(env):
                self.assert_refused(self.install(**env), text)
        self.assertEqual(self.calls(), "")

    def test_refuses_a_replaced_archive(self) -> None:
        # Its own published .sha512 matches, and GVISOR_SHA512 does not move the default.
        for env in (
            {},
            {"GVISOR_SHA512": self.sha},
            {"GVISOR_VERSION": "20261201.0", "GVISOR_SHA512": "0" * 128},
        ):
            with self.subTest(env):
                self.assertNotEqual(self.install(**env).returncode, 0)
        self.assertNotIn("sudo", self.calls())
        self.assertNotIn(".sha512", self.calls())

    def test_installs_an_explicit_release_with_its_digest(self) -> None:
        res = self.install(GVISOR_VERSION="20261201.0", GVISOR_SHA512=self.sha)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            sorted(p.name for p in (self.tmp / "sbin").iterdir()), ["containerd-shim-runsc-v1", "runsc"]
        )

    def test_pins_match_the_runtime_disk(self) -> None:
        disk = pins(ROOT / "libs/images/runtime-gvisor/versions.env")
        text = self.SCRIPT.read_text(encoding="utf-8")
        self.assertIn(f"default_version={disk['GVISOR_VERSION']}\n", text)
        self.assertIn(f"x86_64) sha={disk['GVISOR_SHA512_amd64']} ;;", text)
        self.assertIn(f"aarch64) sha={disk['GVISOR_SHA512_arm64']} ;;", text)


if __name__ == "__main__":
    unittest.main()
