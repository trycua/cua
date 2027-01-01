"""Regression tests for standalone cua-driver provisioning in libs/images/linux.

Stdlib unittest only so this runs in minimal CI environments alongside the
other scripts/images/tests suites.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[3]
LINUX_DIR = REPO_ROOT / "libs/images/linux"
DOCKERFILE = LINUX_DIR / "Dockerfile"
IMAGE_JSON = LINUX_DIR / "image.json"
RELEASE_JSON = LINUX_DIR / "release.json"
BUILD_SCRIPT = LINUX_DIR / "build-cua-driver-linux.sh"
SUPERVISORD_CONF = LINUX_DIR / "files/supervisor/supervisord.conf"
MANIFEST_FIXTURE = REPO_ROOT / "libs/images/common/tools/tests/fixtures/manifest.linux.json"
WORKFLOW = REPO_ROOT / ".github/workflows/cd-image-linux.yml"
DRIVER_RELEASE_WORKFLOW = REPO_ROOT / ".github/workflows/cd-rust-cua-driver.yml"


def parse_dockerfile_args() -> dict[str, str]:
    args: dict[str, str] = {}
    for line in DOCKERFILE.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^ARG\s+([A-Z0-9_]+)=(.*)$", line)
        if m:
            args[m.group(1)] = m.group(2).strip()
    return args


def extract_cua_driver_run_script() -> str:
    """Return the shell body of the Dockerfile RUN block that installs cua-driver."""
    lines = DOCKERFILE.read_text(encoding="utf-8").splitlines()
    start = None
    for i, line in enumerate(lines):
        if line.startswith("RUN --mount=type=bind,source=linux/dist,target=/dist"):
            # Look ahead inside the block for `bin=/usr/local/bin/cua-driver;`.
            j = i
            while j < len(lines):
                if "bin=/usr/local/bin/cua-driver;" in lines[j]:
                    start = i + 1
                    break
                if not lines[j].rstrip().endswith("\\"):
                    break
                j += 1
            if start is not None:
                break
    assert start is not None, "could not find cua-driver RUN block in Dockerfile"
    body: list[str] = []
    for line in lines[start:]:
        stripped = line.rstrip()
        if stripped.endswith("\\"):
            body.append(stripped[:-1])
        else:
            body.append(stripped)
            break
    # BuildKit strips the trailing backslash and newline before passing the RUN
    # command to /bin/sh -c.
    return "".join(body) + "\n"


def make_driver_tarball(dest: Path, version: str, *, symlink: bool = False) -> str:
    with tarfile.open(dest, "w:gz") as tar:
        if symlink:
            info = tarfile.TarInfo("cua-driver")
            info.type = tarfile.SYMTYPE
            info.linkname = "/etc/passwd"
            tar.addfile(info)
        else:
            payload = (
                "#!/bin/sh\n"
                'if [ "${1:-}" = "--version" ]; then\n'
                f'  echo "cua-driver {version}"\n'
                "  exit 0\n"
                "fi\n"
                "exit 0\n"
            ).encode("utf-8")
            info = tarfile.TarInfo("cua-driver")
            info.size = len(payload)
            info.mode = 0o777  # verifies --no-same-permissions + install -m 0755
            tar.addfile(info, io.BytesIO(payload))
    return hashlib.sha256(dest.read_bytes()).hexdigest()


class LinuxImageCuaDriverTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.root = self.tmp / "root"
        (self.root / "usr/local/bin").mkdir(parents=True)
        (self.root / "dist").mkdir(parents=True)
        (self.root / "tmp").mkdir(parents=True)
        (self.root / "etc/cua-image").mkdir(parents=True)
        self.server = self.tmp / "server"
        self.server.mkdir()
        self.stubs = self.tmp / "stubs"
        self.stubs.mkdir()
        self.curl_log = self.tmp / "curl.log"
        self.install_log = self.tmp / "install.log"
        self.args = parse_dockerfile_args()
        self.default_version = self.args["CUA_DRIVER_DEFAULT_VERSION"]

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write_stubs(self, *, ldd_output: str = "libc.so.6 => /lib/libc.so.6 (0x1)\n") -> None:
        curl = self.stubs / "curl"
        curl.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            'out=""\n'
            'url=""\n'
            "while [ $# -gt 0 ]; do\n"
            '  case "$1" in\n'
            '    -o) out="$2"; shift ;;\n'
            "    --retry|--retry-delay|--connect-timeout) shift ;;\n"
            "    -*) ;;\n"
            '    *) url="$1" ;;\n'
            "  esac\n"
            "  shift\n"
            "done\n"
            f'printf "%s\\n" "$url" >> "{self.curl_log}"\n'
            'name="${url##*/}"\n'
            f'if [ -f "{self.server}/$name" ]; then\n'
            '  if [ -n "$out" ]; then\n'
            f'    cp "{self.server}/$name" "$out"\n'
            "  else\n"
            f'    cat "{self.server}/$name"\n'
            "  fi\n"
            "else\n"
            '  echo "404: $url" >&2\n'
            "  exit 22\n"
            "fi\n",
            encoding="utf-8",
        )
        curl.chmod(0o755)

        install = self.stubs / "install"
        install.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            f'printf "%s\\n" "$*" >> "{self.install_log}"\n'
            'mode="0755"\n'
            "while [ $# -gt 0 ]; do\n"
            '  case "$1" in\n'
            '    -o|-g) shift 2 ;;\n'
            '    -m) mode="$2"; shift 2 ;;\n'
            "    *) break ;;\n"
            "  esac\n"
            "done\n"
            'cp "$1" "$2"\n'
            'chmod "$mode" "$2"\n',
            encoding="utf-8",
        )
        install.chmod(0o755)

        sha256sum = self.stubs / "sha256sum"
        sha256sum.write_text(
            "#!/usr/bin/env python3\n"
            "import hashlib, sys\n"
            "assert sys.argv[1:] == ['-c', '-'], sys.argv\n"
            "line = sys.stdin.read().strip()\n"
            "parts = line.split(None, 1)\n"
            "assert len(parts) == 2, line\n"
            "want, path = parts[0].lower(), parts[1].lstrip('*')\n"
            "got = hashlib.sha256(open(path, 'rb').read()).hexdigest()\n"
            "if want != got:\n"
            "    print(f'{path}: FAILED', file=sys.stderr)\n"
            "    sys.exit(1)\n"
            "print(f'{path}: OK')\n",
            encoding="utf-8",
        )
        sha256sum.chmod(0o755)

        ldd = self.stubs / "ldd"
        ldd.write_text(f"#!/bin/sh\nprintf '%s' {ldd_output!r}\n", encoding="utf-8")
        ldd.chmod(0o755)

    def _run_dockerfile_block(
        self,
        *,
        targetarch: str = "amd64",
        source: str = "",
        version: str = "",
        release_url: str = "",
        sha256: str = "",
        default_sha_amd64: str | None = None,
        default_sha_arm64: str | None = None,
        ldd_output: str = "libc.so.6 => /lib/libc.so.6 (0x1)\n",
    ) -> subprocess.CompletedProcess[str]:
        self._write_stubs(ldd_output=ldd_output)
        script = extract_cua_driver_run_script()
        replacements = (
            ("/usr/local/bin/cua-driver", str(self.root / "usr/local/bin/cua-driver")),
            ("/dist/", f"{self.root / 'dist'}/"),
            ("/tmp/cua-driver", str(self.root / "tmp/cua-driver")),
            ("/etc/cua-image", str(self.root / "etc/cua-image")),
        )
        for old, new in replacements:
            script = script.replace(old, new)
        env = {
            "PATH": f"{self.stubs}:/usr/bin:/bin",
            "TARGETARCH": targetarch,
            "CUA_DRIVER_SOURCE": source,
            "CUA_DRIVER_VERSION": version,
            "CUA_DRIVER_RELEASE_URL": release_url,
            "CUA_DRIVER_SHA256": sha256,
            "CUA_DRIVER_DEFAULT_VERSION": self.default_version,
            "CUA_DRIVER_DEFAULT_SHA256_AMD64": (
                self.args["CUA_DRIVER_DEFAULT_SHA256_AMD64"]
                if default_sha_amd64 is None
                else default_sha_amd64
            ),
            "CUA_DRIVER_DEFAULT_SHA256_ARM64": (
                self.args["CUA_DRIVER_DEFAULT_SHA256_ARM64"]
                if default_sha_arm64 is None
                else default_sha_arm64
            ),
        }
        return subprocess.run(
            ["/bin/sh", "-c", script],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def _curl_urls(self) -> list[str]:
        if not self.curl_log.exists():
            return []
        return self.curl_log.read_text(encoding="utf-8").splitlines()

    def test_dockerfile_pins_are_well_formed(self) -> None:
        self.assertRegex(self.default_version, r"^[0-9]+\.[0-9]+\.[0-9]+$")
        for key in ("CUA_DRIVER_DEFAULT_SHA256_AMD64", "CUA_DRIVER_DEFAULT_SHA256_ARM64"):
            self.assertRegex(self.args[key], r"^[0-9a-f]{64}$", key)
        self.assertNotEqual(
            self.args["CUA_DRIVER_DEFAULT_SHA256_AMD64"],
            self.args["CUA_DRIVER_DEFAULT_SHA256_ARM64"],
        )
        dockerfile_text = DOCKERFILE.read_text(encoding="utf-8")
        self.assertNotIn("releases/latest", dockerfile_text)

    def test_release_default_amd64_and_arm64(self) -> None:
        cases = [
            ("amd64", f"cua-driver-rs-{self.default_version}-linux-x86_64-cli.tar.gz"),
            ("arm64", f"cua-driver-rs-{self.default_version}-linux-arm64-cli.tar.gz"),
        ]
        for targetarch, asset in cases:
            with self.subTest(targetarch=targetarch):
                self.tearDown()
                self.setUp()
                digest = make_driver_tarball(self.server / asset, self.default_version)
                res = self._run_dockerfile_block(
                    targetarch=targetarch,
                    default_sha_amd64=digest if targetarch == "amd64" else "0" * 64,
                    default_sha_arm64=digest if targetarch == "arm64" else "0" * 64,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                expected_url = (
                    f"https://github.com/trycua/cua/releases/download/"
                    f"cua-driver-rs-v{self.default_version}/{asset}"
                )
                self.assertEqual(self._curl_urls(), [expected_url])
                installed = self.root / "usr/local/bin/cua-driver"
                self.assertTrue(installed.is_file())
                self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
                self.assertIn("-o root -g root -m 0755", self.install_log.read_text())
                self.assertIn(f"cua-driver {self.default_version}", res.stdout)
                self.assertEqual(
                    (self.root / "etc/cua-image/cua-driver-source").read_text().strip(),
                    "release",
                )
                self.assertEqual(
                    (self.root / "etc/cua-image/cua-driver-release").read_text().strip(),
                    self.default_version,
                )
                self.assertFalse((self.root / "tmp/cua-driver.tar.gz").exists())
                self.assertFalse((self.root / "tmp/cua-driver-extract").exists())

    def test_release_override_fetches_sha256sums_and_strips_prefixes(self) -> None:
        for raw_version, sep in (("cua-driver-rs-v0.99.0", "  "), ("v0.99.0", " *")):
            with self.subTest(raw_version=raw_version, sep=sep):
                self.tearDown()
                self.setUp()
                asset = "cua-driver-rs-0.99.0-linux-x86_64-cli.tar.gz"
                digest = make_driver_tarball(self.server / asset, "0.99.0")
                (self.server / "SHA256SUMS").write_text(
                    f"{'a' * 64}  cua-driver-rs-0.99.0-linux-arm64-cli.tar.gz\n"
                    f"{digest}{sep}{asset}\n",
                    encoding="utf-8",
                )
                res = self._run_dockerfile_block(source="release", version=raw_version)
                self.assertEqual(res.returncode, 0, res.stderr)
                base = "https://github.com/trycua/cua/releases/download/cua-driver-rs-v0.99.0"
                self.assertEqual(self._curl_urls(), [f"{base}/{asset}", f"{base}/SHA256SUMS"])
                self.assertEqual(
                    (self.root / "etc/cua-image/cua-driver-release").read_text().strip(),
                    "0.99.0",
                )

    def test_release_rejects_unpinned_or_unsafe_versions(self) -> None:
        for bad in ("latest", "../1.0.0", ".hidden", "-flag", "1.0.0;id", "cua-driver-rs-v"):
            with self.subTest(bad=bad):
                self.tearDown()
                self.setUp()
                res = self._run_dockerfile_block(source="release", version=bad)
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("pinned CUA_DRIVER_VERSION", res.stderr)
                self.assertEqual(self._curl_urls(), [])

    def test_release_rejects_unsupported_arch(self) -> None:
        res = self._run_dockerfile_block(source="release", targetarch="riscv64")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("no cua-driver release for riscv64", res.stderr)
        self.assertEqual(self._curl_urls(), [])

    def test_release_rejects_checksum_mismatch_and_bad_sha256sums(self) -> None:
        asset = f"cua-driver-rs-{self.default_version}-linux-x86_64-cli.tar.gz"
        make_driver_tarball(self.server / asset, self.default_version)
        res = self._run_dockerfile_block(default_sha_amd64="f" * 64)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("FAILED", res.stderr)
        self.assertFalse((self.root / "usr/local/bin/cua-driver").exists())

        # Duplicate SHA256SUMS entry is rejected.
        self.tearDown()
        self.setUp()
        override_asset = "cua-driver-rs-0.99.0-linux-x86_64-cli.tar.gz"
        digest = make_driver_tarball(self.server / override_asset, "0.99.0")
        (self.server / "SHA256SUMS").write_text(
            f"{digest}  {override_asset}\n{digest}  {override_asset}\n",
            encoding="utf-8",
        )
        res = self._run_dockerfile_block(version="0.99.0")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("no unique sha256", res.stderr)

        # Malformed explicit SHA256 is rejected.
        self.tearDown()
        self.setUp()
        make_driver_tarball(self.server / override_asset, "0.99.0")
        res = self._run_dockerfile_block(version="0.99.0", sha256="not-a-sha")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("invalid CUA_DRIVER_SHA256", res.stderr)

    def test_release_rejects_symlink_member(self) -> None:
        asset = "cua-driver-rs-0.99.0-linux-x86_64-cli.tar.gz"
        digest = make_driver_tarball(self.server / asset, "0.99.0", symlink=True)
        res = self._run_dockerfile_block(version="0.99.0", sha256=digest)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("not a regular file", res.stderr)
        self.assertFalse((self.root / "usr/local/bin/cua-driver").exists())

    def test_release_custom_url_with_explicit_sha256_skips_sha256sums(self) -> None:
        asset = "custom-driver-0.99.0-x86_64.tar.gz"
        digest = make_driver_tarball(self.server / asset, "0.99.0")
        res = self._run_dockerfile_block(
            version="0.99.0",
            release_url="https://mirror.example/custom-driver-{version}-{arch}.tar.gz",
            sha256=digest,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(self._curl_urls(), [f"https://mirror.example/{asset}"])

    def test_local_source_installs_or_fails_when_missing(self) -> None:
        missing = self._run_dockerfile_block(source="local", targetarch="arm64")
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("build-cua-driver-linux.sh", missing.stderr)

        staged_dir = self.root / "dist/arm64"
        staged_dir.mkdir(parents=True)
        staged = staged_dir / "cua-driver"
        staged.write_text("#!/bin/sh\necho 'cua-driver 0.84.1'\n", encoding="utf-8")
        staged.chmod(0o644)
        ok = self._run_dockerfile_block(source="local", targetarch="arm64")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        installed = self.root / "usr/local/bin/cua-driver"
        self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
        self.assertIn("-o root -g root -m 0755", self.install_log.read_text())
        self.assertEqual(
            (self.root / "etc/cua-image/cua-driver-source").read_text().strip(),
            "local",
        )
        self.assertFalse((self.root / "etc/cua-image/cua-driver-release").exists())

    def test_none_and_unknown_source(self) -> None:
        ok = self._run_dockerfile_block(source="none")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(self._curl_urls(), [])
        self.assertFalse((self.root / "usr/local/bin/cua-driver").exists())
        self.assertEqual(
            (self.root / "etc/cua-image/cua-driver-source").read_text().strip(),
            "none",
        )

        bad = self._run_dockerfile_block(source="bogus")
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("unknown CUA_DRIVER_SOURCE=bogus", bad.stderr)

    def test_missing_shared_library_fails(self) -> None:
        staged_dir = self.root / "dist/amd64"
        staged_dir.mkdir(parents=True)
        staged = staged_dir / "cua-driver"
        staged.write_text("#!/bin/sh\necho 'cua-driver 0.84.1'\n", encoding="utf-8")
        res = self._run_dockerfile_block(
            source="local",
            ldd_output="libmissing.so.1 => not found\n",
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("libmissing.so.1 => not found", res.stderr)

    def test_build_script_syntax_and_staging(self) -> None:
        self.assertTrue(os.access(BUILD_SCRIPT, os.X_OK))
        syntax = subprocess.run(["bash", "-n", str(BUILD_SCRIPT)], capture_output=True, text=True)
        self.assertEqual(syntax.returncode, 0, syntax.stderr)

        fake_linux = self.tmp / "repo/libs/images/linux"
        fake_linux.mkdir(parents=True)
        copied = fake_linux / "build-cua-driver-linux.sh"
        shutil.copy2(BUILD_SCRIPT, copied)

        src = self.tmp / "prebuilt-cua-driver"
        src.write_bytes(b"#!/bin/sh\necho ok\n")
        src.chmod(0o644)
        res = subprocess.run(
            ["bash", str(copied), "amd64"],
            env={**os.environ, "CUA_DRIVER_BIN": str(src)},
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        staged = fake_linux / "dist/amd64/cua-driver"
        self.assertTrue(staged.is_file())
        self.assertEqual(stat.S_IMODE(staged.stat().st_mode), 0o755)
        self.assertEqual(staged.read_bytes(), b"#!/bin/sh\necho ok\n")

        bad_arch = subprocess.run(
            ["bash", str(copied), "s390x"],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(bad_arch.returncode, 0)
        self.assertIn("unknown arch s390x", bad_arch.stderr)

        missing_bin = subprocess.run(
            ["bash", str(copied), "amd64"],
            env={**os.environ, "CUA_DRIVER_BIN": str(self.tmp / "nope")},
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(missing_bin.returncode, 0)

    def test_release_workflow_asset_names_match_dockerfile(self) -> None:
        wf = DRIVER_RELEASE_WORKFLOW.read_text(encoding="utf-8")
        self.assertIn('tar -czf "release/${STAGE}-cli.tar.gz" -C "release/${STAGE}"', wf)
        self.assertIn("cua-driver-rs-${VERSION}-${LABEL}", wf)
        self.assertIn("x86_64", wf)
        self.assertIn("arm64", wf)

    def test_image_json_manifest_and_release_json_wiring(self) -> None:
        image = json.loads(IMAGE_JSON.read_text(encoding="utf-8"))
        claim = image["tiers"]["slim"]["claims"]["tools"]["cua-driver"]
        self.assertEqual(claim["argv"], ["cua-driver", "--version"])
        self.assertEqual(claim["expect"], "^cua-driver [0-9]")

        manifest = json.loads(MANIFEST_FIXTURE.read_text(encoding="utf-8"))
        self.assertEqual(manifest["tools"]["cua-driver"], claim)

        release = json.loads(RELEASE_JSON.read_text(encoding="utf-8"))
        self.assertEqual(release["vars"]["driver_source"], "local")
        self.assertEqual(release["vars"]["driver_version"], "")
        steps = {s["id"]: s for s in release["steps"]}
        self.assertIn("driver/{arch}", steps)
        self.assertEqual(steps["driver/{arch}"]["phase"], "prepare")
        self.assertEqual(
            steps["driver/{arch}"]["run"],
            ["{root}/libs/images/linux/build-cua-driver-linux.sh", "{arch}"],
        )
        build_run = steps["build/{arch}"]["run"]
        self.assertIn("CUA_DRIVER_SOURCE={driver_source}", build_run)
        self.assertIn("CUA_DRIVER_VERSION={driver_version}", build_run)
        self.assertIn("libs/cua-driver/rust", steps["content/{arch}"]["run"])
        self.assertGreaterEqual(int(steps["size/{arch}"]["run"][-1]), 1600000000)

    def test_cd_image_linux_workflow_wires_driver_job(self) -> None:
        wf = WORKFLOW.read_text(encoding="utf-8")
        self.assertRegex(wf, r"(?m)^  driver:\s*$")
        self.assertIn("workspaces: libs/cua-driver/rust", wf)
        self.assertIn(
            "cargo build --release --locked -p cua-driver "
            "--features cua-driver/portal-input,cua-driver/portal-capture",
            wf,
        )
        self.assertIn("CUA_DRIVER_GIT_SHA:", wf)
        self.assertIn("name: cua-driver-linux-${{ matrix.arch }}", wf)
        self.assertIn("path: libs/cua-driver/rust/target/release/cua-driver", wf)
        self.assertIn("needs: [meta, spacesd, cli, driver]", wf)
        self.assertIn("needs.driver.result == 'success'", wf)
        self.assertIn(
            'CUA_DRIVER_BIN="$RUNNER_TEMP/driver/cua-driver" libs/images/linux/build-cua-driver-linux.sh "$ARCH"',
            wf,
        )
        self.assertIn(
            "needs: [meta, spacesd, cli, driver, release, plain, changes, push, publish]",
            wf,
        )
        self.assertNotIn("actions/download-artifact@", wf)

    def test_no_second_driver_daemon_is_autostarted(self) -> None:
        sup = SUPERVISORD_CONF.read_text(encoding="utf-8")
        self.assertNotIn("[program:cua-driver]", sup)
        vm_units = re.search(r"printf '([^']+)' >/etc/cua-image/vm-units", DOCKERFILE.read_text())
        assert vm_units is not None
        self.assertNotIn("cua-driver", vm_units.group(1))


if __name__ == "__main__":
    unittest.main()
