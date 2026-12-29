import contextlib
import importlib.util
import io
import subprocess
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("chk", Path(__file__).parents[1] / "check-emudhra-distrust.py")
chk = importlib.util.module_from_spec(spec)
spec.loader.exec_module(chk)


def lock(name, v):
    return f'[[package]]\nname = "{name}"\nversion = "{v}"\n'


class Guard(unittest.TestCase):
    def test_webpki(self):
        self.assertTrue(chk.check_cargo_lock(lock("rustls-webpki", "0.103.15")))
        self.assertTrue(chk.check_cargo_lock(lock("rustls-webpki", "0.103.13")))
        self.assertFalse(chk.check_cargo_lock(lock("rustls-webpki", "0.103.16")))
        self.assertFalse(chk.check_cargo_lock(lock("rustls-webpki", "0.104.0")))

    def test_webpki_roots_only_1x_is_gated(self):
        self.assertTrue(chk.check_cargo_lock(lock("webpki-roots", "1.0.9")))
        self.assertFalse(chk.check_cargo_lock(lock("webpki-roots", "1.0.10")))
        self.assertFalse(chk.check_cargo_lock(lock("webpki-roots", "0.26.11")))

    def test_certifi(self):
        self.assertTrue(chk.check_uv_lock(lock("certifi", "2026.7.22")))
        self.assertFalse(chk.check_uv_lock(lock("certifi", "2026.10.19")))
        self.assertTrue(chk.check_requirements("certifi==2025.1.1\n"))
        self.assertFalse(chk.check_requirements("certifi==2026.10.19\nrequests\n"))

    def test_electron(self):
        for v in ("39.8.5", "41.10.6", "42.11.15", "43.7.6", "44.5.1"):
            self.assertTrue(chk.check_package_json('{"dependencies":{"electron":"%s"}}' % v), v)
        for v in ("42.11.16", "^42.11.17", "43.8.1", "44.9.1", "45.0.0"):
            self.assertFalse(chk.check_package_json('{"devDependencies":{"electron":"%s"}}' % v), v)
        self.assertTrue(chk.check_pnpm_lock("  electron@44.5.1:\n    resolution\n"))
        self.assertFalse(chk.check_pnpm_lock("  electron@44.9.1(supports-color@7.2.0):\n"))

    def test_go(self):
        self.assertTrue(chk.check_go_mod("go 1.24.0\ntoolchain go1.24.7\n"))
        self.assertTrue(chk.check_go_mod("go 1.25.8\n"))
        self.assertFalse(chk.check_go_mod("go 1.25.0\ntoolchain go1.26.10\n"))
        self.assertTrue(chk.check_go_mod("go 1.27.1\n"))
        self.assertFalse(chk.check_go_mod("go 1.27.3\n"))

    def test_dockerfile(self):
        self.assertTrue(chk.check_dockerfile("FROM debian\nRUN apt-get install -y ca-certificates\n"))
        self.assertFalse(chk.check_dockerfile("FROM debian\nRUN apt-get install -y ca-certificates\nRUN sed emSign_ECC_Root_CA_-_G3\n"))
        self.assertFalse(chk.check_dockerfile("FROM debian\nRUN apt-get install -y curl\n"))

    def test_certifi_in_every_way_a_requirement_is_written(self):
        for line in ("certifi===2025.1.1", "certifi[x]==2025.1.1", "certifi>=2020.1.1,<2026.1.1", "certifi<2026.10.19",
                     "certifi >= 2020.1.1, <= 2025.1.1 ; python_version > '3.8'"):
            self.assertTrue(chk.check_requirements(line + "\n"), line)
        for line in ("certifi>=2026.10.19", "certifi>=2026.10.19,<2028", "certifi==2026.11.20 --hash=sha256:00", "certifi",
                     "certifi-extra==1.0.0", "# certifi==2025.1.1"):
            self.assertFalse(chk.check_requirements(line + "\n"), line)

    def test_electron_ranges(self):
        def bad(spec):
            return chk.check_package_json('{"devDependencies":{"electron":"%s"}}' % spec)

        for spec in (">=39.0.0", "> 39", "<43", "npm:electron@39.0.0", "^44.9.1 || ^39.0.0", "*", "github:electron/electron"):
            self.assertTrue(bad(spec), spec)
        for spec in (">=44.9.1", "~43.8.1", "^43.8.1 || ^44.9.1", "npm:electron@44.9.1", "latest"):
            self.assertFalse(bad(spec), spec)

    def test_electron_in_every_lockfile_format(self):
        v1 = '{"lockfileVersion":1,"dependencies":{"a":{"version":"1.0.0","dependencies":{"electron":{"version":"%s"}}}}}'
        self.assertTrue(chk.check_package_lock(v1 % "39.0.0"))
        self.assertFalse(chk.check_package_lock(v1 % "44.9.1"))
        v3 = '{"packages":{"":{"name":"electron"},"node_modules/%s":{"name":"electron","version":"%s"}}}'
        self.assertTrue(chk.check_package_lock(v3 % ("shell", "39.0.0")))
        self.assertFalse(chk.check_package_lock(v3 % ("shell", "44.9.1")))
        self.assertTrue(chk.check_package_lock('{"packages":{"node_modules/electron":{}}}'))
        for key in ("/electron@39.0.0:", "/electron/39.0.0:", "/electron/39.0.0_peer@1.0.0:", "'electron@39.0.0(a@1.0.0)':"):
            self.assertTrue(chk.check_pnpm_lock(f"  {key}\n"), key)
        self.assertFalse(chk.check_pnpm_lock("  /electron/44.9.1:\n  '@sentry/electron@8.3.0':\n"))

    def test_a_manifest_that_cannot_be_parsed_does_not_pass(self):
        for text in ('{"dependencies":', "<<<<<<< HEAD\n{}", "[]", ""):
            self.assertTrue(chk.check_package_json(text), text)
            self.assertTrue(chk.check_package_lock(text), text)

    def test_dockerfile_layouts(self):
        for text in ("RUN apt-get install -y \\\nca-certificates\n", "run apk add ca-certificates\n",
                     "RUN <<EOF\napt-get install -y ca-certificates\nEOF\n",
                     "# TODO: distrust-emudhra\nRUN apt-get install -y ca-certificates\n"):
            self.assertTrue(chk.check_dockerfile("FROM debian\n" + text), text)
        for text in ("# ca-certificates is in the base image\n", "COPY ca.crt /usr/local/share/ca-certificates/\n",
                     "COPY distrust-emudhra.sh /tmp/\nRUN apk add ca-certificates && sh /tmp/distrust-emudhra.sh\n"):
            self.assertFalse(chk.check_dockerfile("FROM debian\n" + text), text)


class Main(unittest.TestCase):
    """main() over a real git repository."""

    def check(self, files, remove=()):
        with tempfile.TemporaryDirectory() as root:
            subprocess.run(["git", "init", "-q", root], check=True)
            for name, body in files.items():
                path = Path(root) / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(body)
            subprocess.run(["git", "add", "-A"], cwd=root, check=True)
            for name in remove:
                (Path(root) / name).unlink()
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = chk.main(root)
            return code, out.getvalue()

    GOOD = {"Cargo.lock": lock("rustls-webpki", "0.103.16").encode()}
    OLD = lock("rustls-webpki", "0.103.15").encode()

    def test_fixed_versions_pass(self):
        self.assertEqual(self.check(self.GOOD)[0], 0)

    def test_a_path_that_is_not_ascii_is_checked(self):
        name = "caf\u00e9/Cargo.lock"
        code, out = self.check({**self.GOOD, name: self.OLD})
        self.assertEqual(code, 1)
        self.assertIn("rustls-webpki 0.103.15", out)

    def test_a_file_that_is_not_utf8_is_checked(self):
        code, out = self.check({**self.GOOD, "a/Cargo.lock": b"# caf\xe9\n" + self.OLD})
        self.assertEqual(code, 1)
        self.assertIn("a/Cargo.lock: rustls-webpki 0.103.15", out)

    def test_a_file_that_cannot_be_read_does_not_pass(self):
        code, out = self.check({**self.GOOD, "a/Cargo.lock": self.OLD}, remove=["a/Cargo.lock"])
        self.assertEqual(code, 1)
        self.assertIn("a/Cargo.lock: cannot be read", out)

    def test_nothing_to_check_does_not_pass(self):
        self.assertEqual(self.check({"README.md": b"x"})[0], 1)


if __name__ == "__main__":
    unittest.main()
