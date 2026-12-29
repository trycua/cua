#!/usr/bin/env python3
"""Offline tests for bench.py (no network, no docker): python3 test_bench.py"""

from __future__ import annotations

import hashlib
import http.server
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import bench  # noqa: E402


def sample(**over) -> dict:
    b = {
        "schema_version": 1, "id": "demo", "name": "Demo", "version": "1.0", "kind": "image",
        "repository": "ghcr.io/trycua/bench-demo", "redistribution": "public", "visibility": "public",
        "license": {"code": "MIT"}, "upstream": {"repo": "https://example.com/demo"},
        "sources": [], "os": "linux", "arch": ["amd64", "arm64"], "variants": ["rootfs", "containerdisk"],
        "requires": {"rootfs": [], "containerdisk": ["kvm"]},
        "server": {"name": "demo", "port": 7000, "protocol": "http", "health": "GET /healthz"},
        "spacesd": True, "build": {"kind": "dockerfile"},
    }
    b.update(over)
    return b


class Validate(unittest.TestCase):
    def test_checked_in_benchmarks_are_valid(self):
        for i in bench.bench_ids():
            with self.subTest(i):
                self.assertEqual(bench.validate(json.loads((bench.BENCH_ROOT / i / "bench.json").read_text()), i), [])

    def test_sample_is_valid(self):
        self.assertEqual(bench.validate(sample()), [])

    def test_rules(self):
        cases = {
            "repository must be ghcr.io/trycua/bench-<id>": sample(repository="ghcr.io/trycua/linux"),
            "linux benchmarks ship both": sample(variants=["containerdisk"]),
            "VM-only": sample(os="windows", variants=["rootfs", "containerdisk"]),
            "reserved": sample(version="latest"),
            "plain tag word": sample(version="1.0-20260923-abcdef1"),
            "publishes private packages": sample(redistribution="private-only", visibility="public"),
            "unknown words": sample(requires={"rootfs": ["gpu"]}),
            "not a branch": sample(sources=[{"kind": "qcow2", "hf": {"repo": "a/b", "file": "x", "revision": "main"}, "sha256": "0" * 64}]),
            "64 hex": sample(sources=[{"kind": "qcow2", "url": "https://x/y", "sha256": "abc"}]),
        }
        for needle, doc in cases.items():
            with self.subTest(needle):
                problems = bench.validate(doc)
                self.assertTrue(any(needle in p for p in problems), problems)

    def test_windows_vm_only_ok(self):
        self.assertEqual(bench.validate(sample(os="windows", arch=["amd64"], variants=["containerdisk"],
                                               requires={"containerdisk": ["kvm"]})), [])


class Documents(unittest.TestCase):
    def test_labels(self):
        lab = bench.labels(sample(), "containerdisk", "20260923-abcdef1")
        self.assertEqual(lab["ai.cua.image.os"], "linux")
        self.assertEqual(lab["ai.cua.spacesd"], "true")
        self.assertEqual(lab["ai.cua.env-driver"], "true")
        self.assertEqual(json.loads(lab["ai.cua.image.requires"]), ["kvm"])
        self.assertEqual(json.loads(lab["ai.cua.bench.server"])["port"], 7000)
        self.assertEqual(lab["ai.cua.bench.id"], "demo")
        self.assertEqual(lab["org.opencontainers.image.revision"], "abcdef1")

    def test_private_benchmarks_never_link_to_the_public_repo(self):
        # ghcr gives a package linked to a public repository public visibility.
        self.assertIn(bench.SOURCE_LABEL, bench.labels(sample(), "rootfs"))
        private = sample(redistribution="private-only", visibility="private")
        self.assertNotIn(bench.SOURCE_LABEL, bench.labels(private, "rootfs"))
        disk_only, _ = bench.build_indexes(private, "20260923-abcdef1", [], [])
        self.assertNotIn(bench.SOURCE_LABEL, disk_only["annotations"])

    def test_indexes(self):
        b = sample()
        mk = lambda d, a: {"mediaType": bench.OCI_MANIFEST, "digest": d, "size": 1,
                           "platform": {"architecture": a, "os": "linux"}}
        rootfs = [mk("sha256:r1", "amd64"), mk("sha256:r2", "arm64")]
        disks = [mk("sha256:d1", "amd64"), mk("sha256:d2", "arm64")]
        disk_index, rootfs_index = bench.build_indexes(b, "20260923-abcdef1", rootfs, disks)
        self.assertIsNone(rootfs_index)  # needs the pushed disk index's digest
        # One variant per index: docker/containerd take the first platform match.
        self.assertEqual([m["digest"] for m in disk_index["manifests"]], ["sha256:d1", "sha256:d2"])
        self.assertTrue(all("variant" not in m["platform"] for m in disk_index["manifests"]))
        self.assertEqual(json.loads(disk_index["annotations"]["ai.cua.image.variants"]),
                         {"rootfs": "ghcr.io/trycua/bench-demo:1.0-20260923-abcdef1"})
        self.assertEqual(disk_index["annotations"]["ai.cua.image.variant"], "containerdisk")
        self.assertEqual(json.loads(disk_index["annotations"]["ai.cua.image.requires"]), ["kvm"])
        _, rootfs_index = bench.build_indexes(b, "20260923-abcdef1", rootfs, disks, "sha256:dd")
        self.assertEqual([m["digest"] for m in rootfs_index["manifests"]], ["sha256:r1", "sha256:r2"])
        self.assertEqual({m["annotations"]["ai.cua.image.variant"] for m in rootfs_index["manifests"]},
                         {"rootfs"})
        self.assertEqual(json.loads(rootfs_index["annotations"]["ai.cua.image.variants"]),
                         {"containerdisk": "ghcr.io/trycua/bench-demo@sha256:dd"})
        for k in ("ai.cua.image.os", "ai.cua.spacesd", "ai.cua.bench.id", "ai.cua.bench.version",
                  "ai.cua.bench.server", "ai.cua.image.requires"):
            self.assertIn(k, rootfs_index["annotations"])

    def test_vm_only_has_no_rootfs_index(self):
        b = sample(os="windows", arch=["amd64"], variants=["containerdisk"], requires={"containerdisk": ["kvm"]})
        mk = {"mediaType": bench.OCI_MANIFEST, "digest": "sha256:d", "size": 1,
              "platform": {"architecture": "amd64", "os": "linux"}}
        disk_index, rootfs_index = bench.build_indexes(b, "20260923-abcdef1", [], [mk], "sha256:x")
        self.assertIsNone(rootfs_index)
        self.assertNotIn("ai.cua.image.variants", disk_index["annotations"])


class Layers(unittest.TestCase):
    def _tar(self, path: Path, entries: dict[str, bytes | None]) -> None:
        with tarfile.open(path, "w") as t:
            for name, data in entries.items():
                ti = tarfile.TarInfo(name)
                if data is None:
                    ti.type = tarfile.DIRTYPE
                    t.addfile(ti)
                else:
                    ti.size = len(data)
                    t.addfile(ti, io.BytesIO(data))

    def test_split_tar(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            self._tar(d / "in.tar", {"./usr": None, "./usr/bin/x": b"x", "./home/user/f": b"f",
                                     "./boot": None, "./boot/vmlinuz": b"k", "./etc/fstab": b"s", "./etc/a": b"a"})
            metas = bench.split_tar(d / "in.tar", d / "out", [("usr", ["usr"]), ("home", ["home"])],
                                    ["boot", "etc/fstab"])
            names = {}
            for m in metas:
                raw = Path(m["path"]).read_bytes()
                self.assertEqual(m["digest"], "sha256:" + hashlib.sha256(raw).hexdigest())
                with tarfile.open(m["path"]) as t:
                    names[Path(m["path"]).name] = sorted(t.getnames())
                import gzip
                self.assertEqual(m["diff_id"], "sha256:" + hashlib.sha256(gzip.decompress(raw)).hexdigest())
            self.assertEqual(names["00-usr.tar.gz"], ["usr", "usr/bin/x"])
            self.assertEqual(names["01-home.tar.gz"], ["home/user/f"])
            self.assertEqual(names["02-rest.tar.gz"], ["boot", "etc/a"])  # mount point kept, content dropped

    def test_disk_layer_and_layout(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "disk.img").write_bytes(b"QFI\xfb" + b"\0" * 1000)
            meta = bench.disk_layer(d / "disk.img", d / "disk.tar")
            self.assertEqual(meta["digest"], meta["diff_id"])
            with tarfile.open(d / "disk.tar") as t:
                m = t.getmember("disk/disk.img")
                self.assertEqual((m.uid, m.gid), (107, 107))
            desc = bench.write_layout(d / "layout", "linux/arm64", {"config": {"Labels": {"a": "b"}}}, [meta])
            man = json.loads((d / "layout/blobs/sha256" / desc["digest"][7:]).read_text())
            cfg = json.loads((d / "layout/blobs/sha256" / man["config"]["digest"][7:]).read_text())
            self.assertEqual(cfg["architecture"], "arm64")
            self.assertEqual(cfg["rootfs"]["diff_ids"], [meta["diff_id"]])
            self.assertTrue((d / "layout/blobs/sha256" / meta["digest"][7:]).is_file())
            idx = json.loads((d / "layout/index.json").read_text())
            self.assertEqual(idx["manifests"][0]["digest"], desc["digest"])


class ConsoleCapture(unittest.TestCase):
    """smoke.py keeps the guest console of a VM whose failed create deletes it."""

    def test_console_outlives_the_vm_and_its_golden_recording(self):
        import contextlib
        import smoke

        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            root = d / "home/.cua/vmm/qemu"
            vm, rec = root / "cua-e2e-bench-x", root / "_golden/.rec-1"
            for p, text in ((vm, "booting\ncua-spacesd listening\n"), (rec, "rec boot\nserver never started\n")):
                p.mkdir(parents=True)
                (p / "serial.log").write_text(text)
            (vm / "qemu.log").write_text("qemu-system-x86_64: warning\n")
            (root / "other-vm").mkdir()
            (root / "other-vm/serial.log").write_text("not ours\n")
            tee = smoke.ConsoleTee(d / "evidence", "cua-e2e-bench-x", roots=lambda: [root])
            tee.sweep()
            # The failed create removes both directories.
            for p in (vm / "serial.log", vm / "qemu.log", rec / "serial.log"):
                p.unlink()
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                tee.dump()
            text = out.getvalue()
            self.assertIn("cua-spacesd listening", text)
            self.assertIn("server never started", text)
            self.assertIn("qemu-system-x86_64: warning", text)
            self.assertNotIn("not ours", text)
            self.assertTrue((d / "evidence/golden-recording.rec-1/serial.log").is_file())

    def test_nothing_launched_says_so(self):
        import contextlib
        import smoke

        with tempfile.TemporaryDirectory() as d:
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                smoke.ConsoleTee(Path(d) / "evidence", "x", roots=lambda: []).dump()
            self.assertIn("no guest console was captured", out.getvalue())


class Download(unittest.TestCase):
    def test_the_token_is_not_sent_to_the_host_a_download_redirects_to(self):
        seen = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                seen.append((self.path, self.headers.get("Authorization"), self.headers.get("User-Agent")))
                self.send_response(302 if self.path == "/hub" else 200)
                if self.path == "/hub":
                    self.send_header("Location", f"http://localhost:{self.server.server_port}/cdn")
                self.end_headers()
                self.wfile.write(b"" if self.path == "/hub" else b"data")

            def log_message(self, *args):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        with tempfile.TemporaryDirectory() as d:
            dest = Path(d) / "f"
            bench._download(f"http://127.0.0.1:{server.server_port}/hub", dest, {"Authorization": "Bearer t", "User-Agent": "u"})
            self.assertEqual(dest.read_bytes(), b"data")
        self.assertEqual(seen, [("/hub", "Bearer t", "u"), ("/cdn", None, "u")])


class Scripts(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.bin = self.root / "bin"
        self.bin.mkdir()

    def tool(self, name, body):
        (self.bin / name).write_text("#!/usr/bin/env bash\n" + body)
        (self.bin / name).chmod(0o755)

    def run_script(self, script, *args):
        return subprocess.run(["bash", str(script), *map(str, args)], capture_output=True, text=True, timeout=60,
                              env={**os.environ, "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}"})

    def test_publish_stops_when_a_child_digest_cannot_be_read(self):
        self.tool("docker", "exit 0\n")
        manifest = """if [ "$1" = manifest ]; then echo '{"mediaType": "application/vnd.oci.image.manifest.v1+json"}'; exit 0; fi\n"""
        args = (HERE / "publish.sh", "web", "--stamp", "20260101-abcdef0", "--indexes-only", "--resume", "--dry-run", "--work", self.root)
        self.tool("crane", manifest + "echo 'unexpected status code 503' >&2; exit 1\n")
        self.assertNotEqual(self.run_script(*args).returncode, 0)
        self.tool("crane", manifest + "echo sha256:" + "1" * 64 + "\n")
        got = self.run_script(*args)
        self.assertEqual(got.returncode, 0, got.stderr)

    def test_a_rebuilt_daemon_drops_the_cached_build_info(self):
        shutil.copytree(HERE, self.root / "scripts/bench-images", ignore=shutil.ignore_patterns("__pycache__"))
        shutil.copytree(bench.BENCH_ROOT / "osworld", self.root / "libs/images/bench/osworld")
        daemon = self.root / "libs/images/linux/dist/amd64/cua-spacesd"
        cached = self.root / "work/osworld/build/spacesd"
        for path, text in ((daemon, "new"), (cached / "cua-spacesd", "old"), (cached / "build-info.json", "{}")):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        daemon.chmod(0o755)
        (self.root / "work/osworld/sources.json").write_text('{"image": "none"}')
        args = (self.root / "scripts/bench-images/build-qcow2.sh", "osworld", "--stages", "none", "--work", self.root / "work")
        got = self.run_script(*args)
        self.assertEqual(got.returncode, 0, got.stderr)
        self.assertFalse((cached / "build-info.json").exists())
        (cached / "build-info.json").write_text("{}")
        self.assertEqual(self.run_script(*args).returncode, 0)
        self.assertTrue((cached / "build-info.json").exists(), "an unchanged daemon keeps it")


if __name__ == "__main__":
    unittest.main(verbosity=1)
