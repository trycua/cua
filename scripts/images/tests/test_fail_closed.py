"""The image release scripts fail when a step fails: no stale report, swallowed
error or unrelated message may read as a pass. Fake tools on PATH; no network."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

IMAGES = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(IMAGES))
import doctor_ledger  # noqa: E402

PASSING = {"schema_version": 1, "status": "pass", "checks": [],
           "summary": {"status": "pass", "pass": 1, "warn": 0, "fail": 0, "skip": 0, "strict": True}}


class Case(unittest.TestCase):
    """A scratch repository tree holding copies of the scripts under test."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.bin = self.root / "bin"
        self.scripts = self.root / "scripts/images"
        self.out = self.root / "out"
        for d in (self.bin, self.scripts, self.out):
            d.mkdir(parents=True)

    def copy(self, *names: str) -> None:
        for name in names:
            shutil.copy2(IMAGES / name, self.scripts / name)

    def script(self, path: Path, body: str) -> Path:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/usr/bin/env bash\n" + body)
        path.chmod(0o755)
        return path

    def tool(self, name: str, body: str) -> Path:
        return self.script(self.bin / name, body)

    def run_script(self, name: str, *args: str, **env: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["bash", str(self.scripts / name), *map(str, args)], cwd=self.root, text=True, capture_output=True, timeout=60,
            stdin=subprocess.DEVNULL, env={**os.environ, "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}", **env})

    def git(self, *args: str) -> str:
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false",
                               "-c", "core.hooksPath=/dev/null", *args], cwd=self.root, check=True, capture_output=True, text=True).stdout


class StaleReports(Case):
    def test_doctor_lane_ignores_the_report_of_an_earlier_run(self) -> None:
        self.copy("image-doctor-lane.sh")
        self.script(self.root / "libs/images/common/boot-qemu.sh", "echo 'boot failed' >&2; exit 1\n")
        (self.root / "disk.img").write_text("disk")
        (self.out / "report.json").write_text(json.dumps(PASSING))
        got = self.run_script("image-doctor-lane.sh", "--lane", "qemu", "--disk", self.root / "disk.img", "--out", self.out)
        self.assertNotEqual(got.returncode, 0, got.stdout)
        self.assertFalse((self.out / "report.json").exists())
        self.assertNotEqual(json.loads((self.out / "lane.json").read_text())["exit"], 0)

    def test_parity_lane_ignores_the_verdict_of_an_earlier_run(self) -> None:
        self.copy("image-parity-lane.sh")
        self.script(self.root / "libs/images/common/boot-qemu.sh", "exit 1\n")
        self.tool("docker", 'case "$1" in inspect) echo healthy ;; port) echo 127.0.0.1:1 ;; esac\n')
        cua = self.tool("cua", "exit 0\n")
        (self.root / "disk.img").write_text("disk")
        (self.out / "parity.json").write_text(json.dumps(PASSING))
        got = self.run_script("image-parity-lane.sh", "--rootfs", "r", "--disk", self.root / "disk.img", "--cua", cua, "--out", self.out)
        self.assertNotEqual(got.returncode, 0, got.stdout)

    def windows_lane(self, guest_exec: str, qemu: str) -> subprocess.CompletedProcess:
        self.copy("image-doctor-windows.sh")
        # The two host paths the lane needs, moved into the scratch tree.
        lane = self.scripts / "image-doctor-windows.sh"
        lane.write_text(lane.read_text().replace("/dev/kvm", f"{self.root}/kvm").replace("/usr/share/OVMF", f"{self.root}/ovmf"))
        (self.root / "kvm").write_text("")
        (self.root / "ovmf").mkdir()
        for name in ("OVMF_CODE.fd", "OVMF_VARS.fd"):
            (self.root / "ovmf" / name).write_text("")
        self.tool("qemu-img", 'if [ "$1" = info ]; then echo \'{"format": "raw"}\'; fi\n')
        self.tool("qemu-system-x86_64", qemu)
        self.tool("grpcurl", "case \"$*\" in *'\"token\":\"x\"'*) exit 1 ;; esac; echo '{}'\n")
        guest = self.root / "libs/images/windows-2022"
        guest.mkdir(parents=True)
        (guest / "guest-exec.py").write_text(guest_exec)
        (guest / "run-doctor.ps1").write_text("")
        (self.root / "disk.img").write_text("disk")
        (self.root / "tmp").mkdir()
        return self.run_script("image-doctor-windows.sh", "--disk", self.root / "disk.img", "--out", self.out,
                               RUNNER_TEMP=str(self.root / "tmp"))

    def test_windows_lane_ignores_the_report_of_an_earlier_run(self) -> None:
        (self.out / "report.json").write_text(json.dumps(PASSING))
        got = self.windows_lane("", "exec sleep 30\n")  # the guest answers, but writes no report
        self.assertEqual(got.returncode, 2, got.stdout + got.stderr)
        self.assertIn("the guest doctor wrote no report", got.stderr)
        self.assertFalse((self.out / "report.json").exists())

    def test_windows_lane_cleans_up_after_a_qemu_that_died(self) -> None:
        got = self.windows_lane("import sys, time\ntime.sleep(1)\nsys.exit(1)\n", "echo 'no such cpu' >&2; exit 1\n")
        self.assertEqual(got.returncode, 2, got.stdout + got.stderr)
        self.assertIn("no such cpu", got.stdout)
        self.assertEqual(list((self.root / "tmp").iterdir()), [])  # the extracted disk is gone

    def test_lume_lane_drops_the_report_of_an_earlier_run(self) -> None:
        self.copy("image-doctor-lume.sh")
        self.tool("lume", 'if [ "$1" = pull ]; then echo "pull failed" >&2; exit 1; fi\n')
        (self.out / "report.json").write_text(json.dumps(PASSING))
        (self.out / "lane.json").write_text('{"lane": "lume", "exit": 0}')
        got = self.run_script("image-doctor-lume.sh", "--image", "registry.example.org/o/i:t", "--out", self.out)
        self.assertNotEqual(got.returncode, 0, got.stdout)
        self.assertEqual([p.name for p in self.out.iterdir()], [])

    def test_doctor_lane_passes_only_a_known_good_status(self) -> None:
        self.copy("image-doctor-lane.sh")
        (self.root / "disk.img").write_text("disk")
        for status, strict, want in (("pass", "--strict", 0), ("warn", "--no-strict", 0), ("warn", "--strict", 1),
                                     ("fail", "--strict", 1), ("error", "--strict", 1), ("error", "--no-strict", 1)):
            with self.subTest(status=status, strict=strict):
                report = {**PASSING, "summary": {**PASSING["summary"], "status": status}}
                (self.root / "report").write_text(json.dumps(report))
                self.script(self.root / "libs/images/common/boot-qemu.sh", f'cp "{self.root}/report" "{self.out}/report.json"\n')
                got = self.run_script("image-doctor-lane.sh", "--lane", "qemu", "--disk", self.root / "disk.img",
                                      "--out", self.out, strict)
                self.assertEqual(got.returncode, want, got.stdout + got.stderr)


class RegistryLookups(Case):
    REF = "registry.example.org/linux:24.04-20260923-404abcd"
    # Failures that say nothing about whether the tag exists.
    ERRORS = (
        'error getting credentials: exec: "docker-credential-x": executable file not found in $PATH',
        f'Get "https://registry.example.org/v2/linux/manifests/{REF.split(":")[1]}": dial tcp: lookup registry.example.org: host not found',
        "unexpected status code 503 Service Unavailable",
    )
    MISSING = (
        "GET https://ghcr.io/v2/trycua/linux/manifests/x: MANIFEST_UNKNOWN: manifest unknown",
        "HEAD https://ghcr.io/v2/trycua/linux/manifests/x: unexpected status code 404 Not Found",
    )

    def crane(self, message: str) -> str:
        (self.root / "message").write_text(message + "\n")
        return str(self.tool("crane", f'cat "{self.root}/message" >&2; exit 1\n'))

    def test_tag_safety_refuses_when_the_lookup_fails(self) -> None:
        self.copy("check-tag-safety.sh")
        for message in self.ERRORS:
            with self.subTest(message):
                got = self.run_script("check-tag-safety.sh", self.REF, CRANE=self.crane(message))
                self.assertEqual(got.returncode, 2, got.stdout)
        for message in self.MISSING:
            with self.subTest(message):
                got = self.run_script("check-tag-safety.sh", self.REF, CRANE=self.crane(message))
                self.assertEqual((got.returncode, "(new tag)" in got.stdout), (0, True), got.stderr)

    def docker_lookup(self, output: str, *args: str) -> subprocess.CompletedProcess:
        """check-tag-safety.sh on a machine with docker and no crane."""
        self.copy("check-tag-safety.sh")
        (self.root / "manifest").write_text(output)
        self.tool("docker", f'cat "{self.root}/manifest"\n')
        for name in ("bash", "cat", "dirname", "grep", "head", "python3", "sed"):
            link = self.bin / name
            if not link.exists():
                link.symlink_to(shutil.which(name))
        return self.run_script("check-tag-safety.sh", *args, self.REF, PATH=str(self.bin), CRANE="")

    def test_tag_safety_reads_the_digest_docker_prints(self) -> None:
        top, child = "sha256:" + "a" * 64, "sha256:" + "b" * 64
        index = {"schemaVersion": 2, "digest": top, "manifests": [{"digest": child}]}
        for indent in (None, 2):
            for text in (json.dumps(index, indent=indent), json.dumps(index, indent=indent, separators=(",", ":"))):
                with self.subTest(text):
                    self.assertEqual(self.docker_lookup(text).returncode, 1)  # the tag exists
                    self.assertEqual(self.docker_lookup(text, "--digest", top).returncode, 0)
                    self.assertEqual(self.docker_lookup(text, "--digest", child).returncode, 1)

    def test_tag_safety_refuses_docker_output_without_a_digest(self) -> None:
        for text in ("", "Name: x\n", "{}", '{"digest": "sha256:abc"}', '{"digest": null}'):
            with self.subTest(text):
                got = self.docker_lookup(text)
                self.assertEqual(got.returncode, 2, got.stdout)

    def test_promoted_digest_reports_a_failed_lookup(self) -> None:
        self.copy("content-digest.sh")
        for message in self.ERRORS:
            with self.subTest(message):
                got = self.run_script("content-digest.sh", "--promoted", self.REF, CRANE=self.crane(message))
                self.assertEqual((got.returncode, got.stdout), (2, ""))
        for message in self.MISSING:
            with self.subTest(message):
                got = self.run_script("content-digest.sh", "--promoted", self.REF, CRANE=self.crane(message))
                self.assertEqual((got.returncode, got.stdout), (0, ""), got.stderr)


class PinsPr(Case):
    def close_run(self, prs: list[dict]) -> str:
        self.copy("pins-pr.sh")
        (self.scripts / "image_pins.py").write_text('print(\'{"moved": []}\')\n')
        for name in ("sandbox-images.json", "README.md"):
            (self.root / "libs/images").mkdir(parents=True, exist_ok=True)
            (self.root / "libs/images" / name).write_text("{}\n")
        self.git("init", "-q")
        self.git("add", "libs")
        self.git("commit", "-qm", "init")
        (self.root / "prs.json").write_text(json.dumps(prs))
        log = self.root / "gh.log"
        log.write_text("")
        self.tool("gh", f'''echo "$*" >>"{log}"
if [ "$1 $2" = "pr list" ]; then
    while [ $# -gt 0 ]; do if [ "$1" = -q ]; then jq -r "$2" "{self.root}/prs.json"; fi; shift; done
fi
''')
        got = self.run_script("pins-pr.sh", "1.2.3")
        self.assertEqual(got.returncode, 0, got.stderr)
        return "\n".join(line for line in log.read_text().splitlines() if line.startswith("pr close"))

    def test_a_fork_pr_with_the_same_branch_name_is_never_closed(self) -> None:
        self.assertEqual(self.close_run([{"number": 666, "isCrossRepository": True}]), "")

    def test_the_repository_pr_is_found_behind_a_fork_pr(self) -> None:
        closed = self.close_run([{"number": 666, "isCrossRepository": True}, {"number": 7, "isCrossRepository": False}])
        self.assertTrue(closed.startswith("pr close 7 "), closed)


class AttestCanonical(Case):
    DIGEST = "sha256:" + "1" * 64

    def setUp(self) -> None:
        super().setUp()
        self.copy("attest-doctor-reports.sh", "attest-doctor-reports.py", "doctor_ledger.py")
        self.git("init", "-q")
        self.git("commit", "-q", "--allow-empty", "-m", "init")
        self.git("init", "-q", "--bare", "origin.git")
        self.git("remote", "add", "origin", str(self.root / "origin.git"))
        # The real script needs a registry; this one attaches nothing and records the verdict.
        self.script(self.scripts / "publish-doctor-report.sh", '''while [ $# -gt 0 ]; do case "$1" in --ledger) l="$2" ;; --report) r="$2" ;; esac; shift; done
mkdir -p "$l"  # as doctor_ledger.py record does
echo entry >>"$l/entries"
echo "status=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["summary"]["status"])' "$r")"
''')
        index = {"manifests": [{"digest": self.DIGEST, "platform": {"os": "linux", "architecture": "amd64"}}]}
        self.tool("crane", f"echo '{json.dumps(index)}'\n")

    def attest(self, variants=("rootfs", "containerdisk"), status: str = "pass") -> subprocess.CompletedProcess:
        attest = self.root / "attest"
        (attest / "pushed-amd64").mkdir(parents=True)
        (attest / "pushed-amd64/pushed.json").write_text(json.dumps(
            {"arch": "amd64", "repo": "r", "rootfs": self.DIGEST, "containerdisk": self.DIGEST}))
        for variant in variants:
            lane = attest / f"doctor-{variant}"
            lane.mkdir()
            (lane / "lane.json").write_text(json.dumps({"lane": variant, "arch": "amd64", "variant": variant}))
            (lane / "report.json").write_text(json.dumps({**PASSING, "summary": {**PASSING["summary"], "status": status}}))
        return self.run_script("attest-doctor-reports.sh", "canonical", "r:1", "r:1-disk", "https://x/run/1",
                               ATTEST_DIR=str(attest), GIT_CONFIG_GLOBAL="/dev/null")

    def test_passing_lanes_are_attached(self) -> None:
        got = self.attest()
        self.assertEqual(got.returncode, 0, got.stderr)
        self.assertEqual(got.stdout.count("attached "), 2)

    def test_an_unreadable_index_fails(self) -> None:
        self.tool("crane", "echo 'unexpected status code 503' >&2; exit 1\n")
        self.assertNotEqual(self.attest().returncode, 0)

    def test_a_failing_lane_fails(self) -> None:
        self.assertNotEqual(self.attest(status="fail").returncode, 0)

    def test_a_failed_ledger_worktree_leaves_the_repository_alone(self) -> None:
        (self.root / "work-in-progress").write_text("mine\n")
        head, real = self.git("rev-parse", "HEAD"), shutil.which("git")
        self.tool("git", f'case "$*" in *"worktree add"*) echo "disk full" >&2; exit 1 ;; esac\nexec "{real}" "$@"\n')
        got = self.attest()
        self.assertNotEqual(got.returncode, 0, got.stdout)
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertIn("?? work-in-progress", self.git("status", "--porcelain"))
        self.assertEqual(self.git("ls-remote", "origin"), "")

    def test_an_unreachable_remote_does_not_start_a_new_ledger(self) -> None:
        self.git("remote", "set-url", "origin", str(self.root / "gone.git"))
        got = self.attest()
        self.assertNotEqual(got.returncode, 0)
        self.assertIn("cannot look up the image-doctor-ledger branch", got.stderr)
        self.assertNotIn("attached", got.stdout)

    def test_a_child_without_a_report_fails(self) -> None:
        self.assertNotEqual(self.attest(variants=("rootfs",)).returncode, 0)


class Release(Case):
    def publish(self, attested: str) -> tuple[subprocess.CompletedProcess, bool]:
        self.copy("release-publish.sh", "attest-doctor-reports.py")
        (self.out / "content-digest-amd64").write_text("sha256:abc\n")
        (self.out / "attested.json").write_text(attested)
        log = self.root / "cua.log"
        cua = self.tool("cua", f'printf "%s\\n" "$@" >"{log}"; echo "{{}}" >"{self.out}/pins.json"\n')
        got = self.run_script("release-publish.sh", "--image-dir", "d", "--tag", "t", "--series", "s", "--stamp", "x",
                              "--arches", "amd64", "--evidence", self.out, "--cua", cua, "--run-url", "u")
        return got, log.exists()

    def test_unreadable_doctor_verdicts_stop_the_publish(self) -> None:
        for attested in ("{truncated", "[]"):
            with self.subTest(attested):
                got, published = self.publish(attested)
                self.assertNotEqual(got.returncode, 0)
                self.assertFalse(published)

    def test_doctor_verdicts_reach_the_publish(self) -> None:
        got, published = self.publish(json.dumps(
            [{"arch": "amd64", "variant": "rootfs", "lane": "runc", "status": "pass", "report_ref": "r@x"}]))
        self.assertEqual((got.returncode, published), (0, True), got.stderr)
        self.assertIn("rootfs/amd64:ai.cua.doctor.status=pass", (self.root / "cua.log").read_text())

    def test_an_interrupted_unpack_leaves_no_app_to_reuse(self) -> None:
        self.copy("release-macos.sh")
        self.git("init", "-q")
        self.git("commit", "-q", "--allow-empty", "-m", "init")
        for name in ("lume", "cua", "crane", "oras", "uv"):
            self.tool(name, "exit 1\n")
        self.tool("uname", 'case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; esac\n')
        self.tool("gh", '''if [ "$1 $2" = "release view" ]; then echo false; exit 0; fi
if [ "$1 $2" = "release download" ]; then
    while [ $# -gt 0 ]; do if [ "$1" = -D ]; then cd "$2"; fi; shift; done
    echo zip >cua-spacesd-macos-universal.app.zip
    shasum -a 256 cua-spacesd-macos-universal.app.zip >SHA256SUMS
    exit 0
fi
exit 1
''')
        # Killed halfway: the app directory exists, its contents do not.
        self.tool("ditto", 'for last; do :; done; mkdir -p "$last/Cua Spacesd.app"; exit 1\n')
        got = self.run_script("release-macos.sh", "1.2.3", WORK=str(self.out))
        self.assertNotEqual(got.returncode, 0)
        self.assertFalse((self.out / "app/Cua Spacesd.app").exists(), got.stderr)


class Ledger(unittest.TestCase):
    def test_an_entry_never_lands_outside_the_ledger(self) -> None:
        digest = "sha256:" + "1" * 64
        for repo in ("ghcr.io/trycua/linux", "localhost:5000/a/b_c-d", "registry.example.org/a1/b.c"):
            with self.subTest(repo):
                self.assertEqual(doctor_ledger.entry_path("/l", repo, digest), f"/l/{repo}/{'1' * 64}.json")
        for repo in ("../../etc/x", "ghcr.io/../../x", "ghcr.io/a/..", "ghcr.io/./a", "ghcr.io//a", "ghcr.io/.git/x", "ghcr.io/a\n"):
            with self.subTest(repo), self.assertRaises(ValueError):
                doctor_ledger.entry_path("/l", repo, digest)
        with self.assertRaises(ValueError):
            doctor_ledger.entry_path("/l", "ghcr.io/a/b", digest + "\n")

    def test_only_known_good_statuses_pass(self) -> None:
        for statuses, want in ((["pass", "warn"], "pass"), (["pass", "error"], "fail"), (["pass", None], "fail"),
                               (["fail"], "fail"), (["fail", "regressed"], "regressed"), ([], "missing")):
            with self.subTest(statuses):
                self.assertEqual(doctor_ledger.overall({str(i): {"status": s} for i, s in enumerate(statuses)}), want)


if __name__ == "__main__":
    unittest.main()
