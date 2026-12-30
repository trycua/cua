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

    def tree(self, bench_id, **changes):
        """A scratch tree with BENCH_ID, its bench.json changed (None removes a field)."""
        tree = self.root / "tree"
        shutil.copytree(HERE, tree / "scripts/bench-images", ignore=shutil.ignore_patterns("__pycache__"), dirs_exist_ok=True)
        shutil.copytree(bench.BENCH_ROOT / bench_id, tree / "libs/images/bench" / bench_id, dirs_exist_ok=True)
        path = tree / "libs/images/bench" / bench_id / "bench.json"
        spec = json.loads(path.read_text())
        spec["build"].update(changes.pop("build", {}))
        spec.update(changes)
        path.write_text(json.dumps({k: v for k, v in spec.items() if v is not None}))
        return tree

    def split_rootfs(self, **build):
        """Runs build-qcow2.sh's rootfs stage with its container command run
        here; returns the arguments split-tar got (None: never started)."""
        tree = self.tree("osworld", build=build)
        work, daemon = self.root / "work/osworld", tree / "libs/images/linux/dist/amd64/cua-spacesd"
        for path, text in ((work / "disk", ""), (work / "sources.json", json.dumps({"image": str(work / "disk")})), (daemon, "")):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        daemon.chmod(0o755)
        seen, guest = self.root / "split-args", self.root / "guest"
        seen.unlink(missing_ok=True)
        guest.mkdir(exist_ok=True)
        for name, body in (("mkfifo", ""), ("guestfish", ""), ("python3", f'shift 4; printf "%s\\n" "$@" >"{seen}"\n')):
            (guest / name).write_text("#!/bin/bash\n" + body)
            (guest / name).chmod(0o755)
        (self.bin / "docker").write_text(f"""#!{sys.executable}
import os, sys
if "-c" in sys.argv:
    command = [a.replace("/work/", "{work}/build/") for a in sys.argv[sys.argv.index("bash"):]]
    os.chdir("{guest}")
    os.environ["PATH"] = "{guest}:" + os.environ["PATH"]
    os.execvp("bash", command)
""")
        (self.bin / "docker").chmod(0o755)
        got = self.run_script(tree / "scripts/bench-images/build-qcow2.sh", "osworld", "--stages", "rootfs", "--work", self.root / "work")
        return got, seen.read_text().splitlines() if seen.exists() else None

    def test_layer_names_reach_split_tar_as_written(self):
        names = ["home/a b", "*", "$(touch injected)", "x; touch injected"]
        got, seen = self.split_rootfs(rootfs_layers={"usr": ["usr", "opt"]}, rootfs_excludes=names)
        self.assertEqual(seen, ["--group", "usr=usr,opt", *(a for n in names for a in ("--exclude", n))], got.stderr)
        self.assertFalse((self.root / "guest/injected").exists())

    def test_unreadable_layer_settings_stop_the_rootfs_stage(self):
        for build in ({"rootfs_excludes": 5}, {"rootfs_layers": 5}):
            with self.subTest(build):
                got, seen = self.split_rootfs(**build)
                self.assertNotEqual(got.returncode, 0)
                self.assertIsNone(seen, "the tree was split without the settings")

    def test_an_interrupted_vm_build_is_not_taken_for_a_finished_disk(self):
        tree = self.tree("osworld")
        work, daemon = self.root / "work/osworld", tree / "libs/images/linux/dist/amd64/cua-spacesd"
        manifest = tree / "libs/images/common/tools/cua-image-manifest"
        for path, text in ((work / "disk", ""), (work / "sources.json", json.dumps({"image": str(work / "disk")})),
                           (daemon, ""), (work / "build/spacesd/cua-spacesd", ""), (work / "build/spacesd/build-info.json", "{}"),
                           (manifest, "import sys\nopen(sys.argv[sys.argv.index('--out') + 1], 'w').close()\n")):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        daemon.chmod(0o755)
        args = (tree / "scripts/bench-images/build-qcow2.sh", "osworld", "--stages", "vm", "--work", self.root / "work")
        customize = f"""case "$*" in *customize.sh*) ;; *) exit 0 ;; esac
out="${{@: -1}}"; out="{work}/build/${{out#/work/}}"
[ -f "$out/manifest.json" ] || exit 9
"""
        self.tool("docker", customize + 'echo half >"$out/disk.img"; echo "no space left" >&2; exit 1\n')
        self.assertNotEqual(self.run_script(*args).returncode, 0)
        self.assertFalse((work / "out/amd64/disk.img").exists())
        self.tool("docker", customize + 'echo whole >"$out/disk.img"\n')
        got = self.run_script(*args)
        self.assertEqual(got.returncode, 0, got.stderr)
        self.assertEqual((work / "out/amd64/disk.img").read_text(), "whole\n")
        self.tool("docker", customize + "exit 8\n")
        self.assertEqual(self.run_script(*args).returncode, 0, "a finished disk is reused")

    def docker_build(self, **changes):
        tree = self.tree("web", **changes)
        log = self.root / "build-args"
        log.unlink(missing_ok=True)
        (tree / "libs/images/build.sh").write_text(f'printf "%s\\n" "$@" >"{log}"\n')
        (tree / "libs/images/build.sh").chmod(0o755)
        self.tool("env-build", f'export CUA_BENCH_BASE_IMAGE=base; exec bash "{tree}/scripts/bench-images/build-docker.sh" "$@"\n')
        got = self.run_script(self.bin / "env-build", "web", "--platform", "linux/amd64", "--outputs", "rootfs", "--work", self.root / "work")
        return got, log.read_text() if log.exists() else None

    def test_docker_build_needs_its_contexts_and_labels(self):
        got, args = self.docker_build()
        self.assertEqual(got.returncode, 0, got.stderr)
        self.assertIn("--build-context\nbenchui=", args)
        self.assertIn("--label\n", args)
        got, args = self.docker_build(build={"build_contexts": {}})
        self.assertEqual(got.returncode, 0, got.stderr)
        self.assertNotIn("--build-context", args)
        for changes in ({"build": {"build_contexts": 5}}, {"version": None}):
            with self.subTest(changes):
                got, args = self.docker_build(**changes)
                self.assertNotEqual(got.returncode, 0)
                self.assertIsNone(args, "the image was built without them")

    def test_publish_needs_the_labels(self):
        tree = self.tree("web")
        (tree / "scripts/images").mkdir()
        shutil.copy2(HERE.parent / "images/check-tag-safety.sh", tree / "scripts/images")
        for args in (["init", "-q"], ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false",
                                      "-c", "core.hooksPath=/dev/null", "commit", "-q", "--allow-empty", "-m", "init"]):
            subprocess.run(["git", *args], cwd=tree, check=True)
        disk = self.root / "web/out/amd64/disk.img"
        disk.parent.mkdir(parents=True)
        disk.write_text("disk")
        self.tool("docker", "exit 0\n")
        self.tool("crane", "echo 'MANIFEST_UNKNOWN: manifest unknown' >&2; exit 1\n")
        self.tool("jq", f"""case "$*" in *to_entries*) echo 'jq: broken' >&2; exit 5 ;; esac\nexec "{shutil.which('jq')}" "$@"\n""")
        real = tree / "scripts/bench-images/real_bench.py"
        os.replace(tree / "scripts/bench-images/bench.py", real)
        (tree / "scripts/bench-images/bench.py").write_text(
            f"import os, sys\nif sys.argv[1] == 'docker-layout':\n    sys.exit('published without labels')\n"
            f"os.execv(sys.executable, [sys.executable, {str(real)!r}, *sys.argv[1:]])\n")
        got = self.run_script(tree / "scripts/bench-images/publish.sh", "web", "--stamp", "20260101-abcdef0", "--arch", "amd64",
                              "--dry-run", "--work", self.root)
        self.assertNotEqual(got.returncode, 0)
        self.assertIn("jq: broken", got.stderr)
        self.assertNotIn("published without labels", got.stderr)

    def stale(self, evidence, tag):
        evidence.mkdir(parents=True, exist_ok=True)
        files = [evidence / f"{tag}.json", evidence / f"{tag}-doctor.json"]
        for path in files:
            path.write_text('{"ok": true}')
        return files

    def test_a_failed_disk_doctor_leaves_no_earlier_evidence(self):
        tree = self.tree("web")
        (tree / "libs/images/bench/web/lock.json").write_text(json.dumps({
            "repository": "r", "disk_index": {"digest": "sha256:" + "1" * 64},
            "children": [{"arch": "arm64", "containerdisk": "sha256:" + "2" * 64}]}))
        files = self.stale(self.root / "evidence", "containerdisk-lane-arm64")
        self.tool("crane", "echo 'unexpected status code 503' >&2; exit 1\n")
        got = self.run_script(tree / "scripts/bench-images/doctor-disk.sh", "web", "arm64", self.root / "evidence")
        self.assertNotEqual(got.returncode, 0)
        self.assertEqual([p.name for p in files if p.exists()], [])

    def test_a_failed_smoke_leaves_no_earlier_evidence(self):
        files = self.stale(self.root / "evidence", "rootfs-local-amd64")
        (self.root / "cua_sandbox.py").write_text(
            "class Image:\n    from_registry = classmethod(lambda cls, *a, **k: cls())\n    expose = lambda self, port: self\n"
            "class Sandbox:\n    @staticmethod\n    def ephemeral(*a, **k):\n        raise RuntimeError('no sandbox')\n")
        got = subprocess.run([sys.executable, str(HERE / "smoke.py"), "web", "--variant", "rootfs", "--arch", "amd64",
                              "--evidence", str(self.root / "evidence")], capture_output=True, text=True, timeout=60,
                             env={**os.environ, "PYTHONPATH": str(self.root)})
        self.assertIn("no sandbox", got.stderr)
        self.assertEqual([p.name for p in files if p.exists()], [])


if __name__ == "__main__":
    unittest.main(verbosity=1)
