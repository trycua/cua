"""The image scripts keep to their own files, processes and inputs.

Runs the real scripts, or the block of one under test, with fake tools on
PATH: no root, network, VM or container.
"""

from __future__ import annotations

import bz2
import functools
import getpass
import gzip
import hashlib
import http.client
import importlib.machinery
import importlib.util
import io
import json
import os
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import types
import unittest
import unittest.mock
from http.server import ThreadingHTTPServer
from pathlib import Path

IMAGES = Path(__file__).resolve().parents[3]
LOG = 'printf "%s %s\\n" "${0##*/}" "$*" >>"$TMP_DIR/log"\n'


def load(path: Path) -> types.ModuleType:
    loader = importlib.machinery.SourceFileLoader(re.sub(r"\W", "_", path.stem), str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


class ScriptCase(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.env = {
            **os.environ,
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "TMP_DIR": str(self.tmp),
            "HOME": str(self.tmp),
        }

    def stub(self, name: str, body: str) -> None:
        path = self.bin / name
        path.write_text("#!/usr/bin/env bash\n" + body, encoding="utf-8")
        path.chmod(0o755)

    def run_cmd(self, *cmd: str, **env: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            cmd, env={**self.env, **env}, capture_output=True, text=True, timeout=40
        )

    def log(self) -> str:
        path = self.tmp / "log"
        return path.read_text(encoding="utf-8") if path.exists() else ""


class GvisorBuild(ScriptCase):
    """runtime-gvisor/build.sh mounts the host's /dev inside its work directory."""

    # A mount is a line in $TMP_DIR/mounts; the bind mount of /dev shows a
    # file that stands for the host's devices.
    MOUNTS = {
        "mount": 'for t; do :; done\nmkdir -p "$t"; echo "$t" >>"$TMP_DIR/mounts"\n'
        'case "$*" in *--bind*) echo host >"$t/host-device" ;; esac\n'
        'case "$t" in */root) mkdir -p "$t/dev" "$t/etc" ;; esac\n',
        "mountpoint": 'for t; do :; done\ngrep -qxF -- "$t" "$TMP_DIR/mounts" 2>/dev/null\n',
        "umount": """[ -z "${STUCK:-}" ] || exit 32
recursive=0; [ "$1" != -R ] || { recursive=1; shift; }
for t; do
  if grep -qF -- "$t/" "$TMP_DIR/mounts"; then
    [ "$recursive" = 1 ] || { echo "umount: $t: target is busy" >&2; exit 32; }
  fi
  # What was mounted is no longer seen there, and still exists
  rm -f "$t/dev/host-device"; echo "$t" >>"$TMP_DIR/unmounted"
  python3 - "$TMP_DIR/mounts" "$t" <<'PY'
import sys
path, gone = sys.argv[1:]
left = [m for m in open(path).read().splitlines() if m != gone and not m.startswith(gone + "/")]
open(path, "w").write("".join(m + "\\n" for m in left))
PY
done
""",
        # Says so when it reaches the host's devices
        "rm": """for t; do
  [ ! -e "$t/root/dev/host-device" ] || echo "deleted the host's /dev" >>"$TMP_DIR/log"
done
args=(); for a; do [ "$a" = --one-file-system ] || args+=("$a"); done
exec /bin/rm "${args[@]}"
""",
    }

    def build(self, **env: str) -> subprocess.CompletedProcess[str]:
        for name, body in self.MOUNTS.items():
            self.stub(name, body)
        for name in ("udevadm", "sync"):
            self.stub(name, "exit 0\n")
        self.stub("id", "echo 0\n")
        self.stub("losetup", LOG + 'case "$*" in *--find*) echo /dev/loop9 ;; esac\n')
        self.stub("sha512sum", 'exec shasum -a 512 "$@"\n')
        self.stub("chroot", LOG + "exit 1\n")  # the step that fails while everything is mounted
        served = self.tmp / "served"
        served.mkdir()
        (served / "base").write_bytes(gzip.compress(b"disk"))
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w") as tar:
            for name in ("runsc", "gvisor-bin/gvisor_sentry"):
                tar.addfile(tarfile.TarInfo(name), io.BytesIO())
        (served / "gvisor").write_bytes(bz2.compress(data.getvalue()))
        self.stub(
            "curl",
            'while [ $# -gt 0 ]; do [ "$1" != -o ] || { out="$2"; shift; }; url="$1"; shift; done\n'
            'cp "$TMP_DIR/served/${url##*/}" "$out"\n',
        )
        recipe = self.tmp / "recipe"
        recipe.mkdir()
        shutil.copy(IMAGES / "runtime-gvisor/build.sh", recipe)
        pins = (IMAGES / "runtime-gvisor/versions.env").read_text(encoding="utf-8")
        for key, name in (("BASE", "base"), ("GVISOR", "gvisor")):
            digest = hashlib.sha512((served / name).read_bytes()).hexdigest()
            pins += f"\n{key}_URL_amd64=https://example.com/{name}\n{key}_SHA512_amd64={digest}\n"
        (recipe / "versions.env").write_text(pins, encoding="utf-8")
        self.work = self.tmp / "work"
        self.work.mkdir()
        return self.run_cmd(
            "bash",
            str(recipe / "build.sh"),
            "amd64",
            str(self.tmp / "out"),
            TMPDIR=str(self.work),
            **env,
        )

    def test_a_failed_build_unmounts_everything_before_it_deletes(self) -> None:
        res = self.build()
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("chroot", self.log(), res.stderr)
        self.assertNotIn("deleted the host's /dev", self.log())
        self.assertEqual((self.tmp / "mounts").read_text(), "")
        self.assertIn("losetup -d /dev/loop9", self.log())
        self.assertEqual(list(self.work.iterdir()), [])

    def test_nothing_is_deleted_while_a_mount_is_stuck(self) -> None:
        res = self.build(STUCK="1")
        self.assertNotEqual(res.returncode, 0)
        self.assertNotIn("deleted the host's /dev", self.log())
        self.assertIn("still mounted", res.stderr)
        self.assertEqual(len(list(self.work.iterdir())), 1)


class GvisorPush(ScriptCase):
    @unittest.skipUnless(
        sys.platform == "darwin", "bash 3.2 (macOS) only: later versions accept it"
    )
    def test_push_works_without_a_registry_config(self) -> None:
        recipe = self.tmp / "libs/images/runtime-gvisor"
        recipe.mkdir(parents=True)
        for name in ("push.sh", "versions.env"):
            shutil.copy(IMAGES / "runtime-gvisor" / name, recipe)
        guard = self.tmp / "scripts/images/check-tag-safety.sh"
        guard.parent.mkdir(parents=True)
        guard.write_text("#!/bin/sh\n", encoding="utf-8")
        guard.chmod(0o755)
        self.stub("oras", LOG)
        version = re.search(r"(?m)^RUNTIME_VERSION=(\S+)", (recipe / "versions.env").read_text())
        assert version
        out = self.tmp / "out"
        out.mkdir()
        for arch in ("arm64", "amd64"):
            disk = f"runtime-gvisor-{version.group(1)}-{arch}.raw.gz"
            (out / disk).write_bytes(b"disk")
            (out / f"{disk}.sha256").write_text(f"{hashlib.sha256(b'disk').hexdigest()}  {disk}\n")
        env = {"REGISTRY_CONFIG": ""}
        res = self.run_cmd("/bin/bash", str(recipe / "push.sh"), version.group(1), str(out), **env)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("oras push ghcr.io/", self.log())


class MacosVms(ScriptCase):
    """The macOS gates only stop and delete the VM, and end the process, of their own run."""

    LUME = (
        LOG
        + """
case "$1" in
  clone) [ -z "${CLONE_FAILS:-}" ] || { echo "VM already exists" >&2; exit 1; } ;;
  get) echo '{"memorySize": 1, "status": "stopped"}' ;;
  run)
    # As a detached run: a process that goes on, and its PID
    nohup "$TMP_DIR/lume-vm" run "$@" >/dev/null 2>&1 &
    echo $! >"$TMP_DIR/own-pid"
    echo "Started 'vm' in the background (PID $!)."
    exit "${RUN_STATUS:-0}" ;;
  ssh) exit 1 ;;
esac
"""
    )

    def gate(self, *args: str, **env: str) -> subprocess.CompletedProcess[str]:
        self.stub("lume", self.LUME)
        self.stub("sleep", "exit 0\n")
        vm = self.tmp / "lume-vm"
        vm.write_text(
            "#!/bin/sh\nfor i in 1 2 3 4 5 6 7 8 9 10 11 12; do /bin/sleep 1; done\n",
            encoding="utf-8",
        )
        vm.chmod(0o755)
        return self.run_cmd(
            "bash",
            str(IMAGES / "macos/dev-image-gate.sh"),
            "--base-vm",
            "base",
            "--out",
            str(self.tmp / "out"),
            *args,
            CUA_LUME_BIN=str(self.bin / "lume"),
            CUA_LUME_STORAGE="",
            **env,
        )

    def test_an_existing_vm_of_that_name_is_left_alone(self) -> None:
        res = self.gate("--name", "mine", CLONE_FAILS="1")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("lume clone", self.log())
        self.assertNotIn("lume stop", self.log())
        self.assertNotIn("lume delete", self.log())

    def test_only_the_process_of_this_run_is_ended(self) -> None:
        # Another VM, whose name contains this one's
        name = f"gate-{os.getpid()}"
        (self.tmp / "lume").mkdir()
        other_bin = self.tmp / "lume" / "lume"
        other_bin.write_text(
            "#!/bin/sh\nfor i in 1 2 3 4 5 6 7 8 9 10 11 12; do /bin/sleep 1; done\n"
        )
        other_bin.chmod(0o755)
        other = subprocess.Popen([str(other_bin), "run", "--display", "none", f"other-{name}-2"])
        try:
            res = self.gate("--name", name)
            self.assertNotEqual(res.returncode, 0)  # the fake guest never answers
            self.assertIn("lume delete", self.log(), res.stderr)
            time.sleep(0.3)
            self.assertIsNone(other.poll(), "ended the process of another VM")
            own = (self.tmp / "own-pid").read_text().strip()
            state = subprocess.run(
                ["ps", "-o", "stat=", "-p", own], capture_output=True, text=True
            ).stdout.strip()
            self.assertIn(state[:1], ("", "Z"), "its own process still runs")
        finally:
            other.terminate()
            other.wait()

    def test_build_and_input_gate_use_the_same_rules(self) -> None:
        for name in ("build.sh", "dev-image-gate.sh", "live-input-gate.sh"):
            text = (IMAGES / "macos" / name).read_text(encoding="utf-8")
            self.assertNotRegex(text, r"pgrep -f \"lume run", name)
            self.assertIn("end_lume_run", text, name)
        build = (IMAGES / "macos/build.sh").read_text(encoding="utf-8")
        cleanup = build[build.index("cleanup() {") :]
        self.assertLess(cleanup.index('[ "$CREATED" = 1 ] || return 0'), cleanup.index("lume stop"))
        self.assertLess(cleanup.index("\n}\n"), cleanup.index("\nCREATED=1\n"))

    def test_doctor_arguments_reach_the_guest_as_given(self) -> None:
        self.stub(
            "lume",
            'printf "%s\\0" "$@" >>"$TMP_DIR/lume-args"\ncase "$*" in *http_code*) echo 204 ;; esac\n',
        )
        expect = "audio=a b; touch 'x' $HOME"
        self.run_cmd(
            "bash",
            str(IMAGES / "macos/doctor-gate.sh"),
            "--vm",
            "vm",
            "--out",
            str(self.tmp / "out"),
            "--expect",
            expect,
        )
        commands = (self.tmp / "lume-args").read_bytes().decode().split("\0")
        doctor = next(c for c in commands if "cua-spacesd doctor" in c)
        words = shlex.split(doctor)
        self.assertEqual(words[words.index("--expect") + 1], expect)
        self.assertIn("--strict", words)


class MacosTiers(ScriptCase):
    """tiers.sh deletes the VMs of its own run at exit, and no other."""

    def tiers(self, *existing: str) -> subprocess.CompletedProcess[str]:
        recipe = self.tmp / "libs/images/macos"
        recipe.mkdir(parents=True)
        for name in ("tiers.sh", "versions.env"):
            shutil.copy(IMAGES / "macos" / name, recipe)
        self.vms = self.tmp / "vms"
        self.vms.mkdir()
        for vm in existing:
            (self.vms / vm).touch()
        self.stub(
            "lume",
            LOG
            + 'case "$1" in\n  get) [ -e "$TMP_DIR/vms/$2" ] ;;\n  delete) rm "$TMP_DIR/vms/$2" ;;\nesac\n',
        )
        # Like the real one: refuses a name in use, and --keep leaves a failed VM
        build = recipe / "build.sh"
        build.write_text(
            "#!/usr/bin/env bash\n"
            + LOG
            + 'while [ "$1" != --name ]; do shift; done\n'
            + '[ ! -e "$TMP_DIR/vms/$2" ] || exit 1\n'
            + 'touch "$TMP_DIR/vms/$2"\nexit 1\n',
            encoding="utf-8",
        )
        build.chmod(0o755)
        return self.run_cmd(
            "bash",
            str(recipe / "tiers.sh"),
            "--upto",
            "full",
            "--prefix",
            "mine",
            "--app",
            "x.app",
            "--out",
            str(self.tmp / "out"),
        )

    def test_a_vm_of_an_earlier_run_is_not_deleted(self) -> None:
        for vm in ("mine-slim", "mine-full"):
            with self.subTest(vm):
                shutil.rmtree(self.tmp / "libs", ignore_errors=True)
                shutil.rmtree(self.tmp / "vms", ignore_errors=True)
                (self.tmp / "log").unlink(missing_ok=True)
                res = self.tiers(vm)
                self.assertNotEqual(res.returncode, 0)
                self.assertEqual([p.name for p in self.vms.iterdir()], [vm])
                # Found before the hours of work on the tiers below it
                self.assertNotIn("build.sh", self.log())
                self.assertIn(f"{vm} already exists", res.stderr)

    def test_the_vm_of_a_failed_tier_is_deleted(self) -> None:
        res = self.tiers("mine-slim-2")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("lume delete mine-slim --force", self.log())
        self.assertEqual([p.name for p in self.vms.iterdir()], ["mine-slim-2"])


class MacosDoctorGate(ScriptCase):
    """doctor-gate.sh saves its record whatever the doctor and the probe left behind."""

    def gate(self, exit_file: str, probe: str, *args: str) -> tuple[int, dict]:
        self.stub(
            "lume",
            f"""case "$*" in
  *http_code*) echo 204 ;;
  *"cat /tmp/cua-doctor/exit") {exit_file} ;;
  get*) echo '{{"ipAddress": "192.0.2.1"}}' ;;
esac
""",
        )
        self.stub("sleep", "exit 0\n")
        self.stub("timeout", 'shift; exec "$@"\n')
        self.stub("uv", LOG + probe)
        out = self.tmp / "out"
        res = self.run_cmd(
            "bash", str(IMAGES / "macos/doctor-gate.sh"), "--vm", "vm", "--out", str(out), *args
        )
        self.assertTrue((out / "lane.json").exists(), res.stderr)
        return res.returncode, json.loads((out / "lane.json").read_text())

    def test_a_doctor_that_never_finished_is_recorded(self) -> None:
        code, lane = self.gate("exit 1", "exit 0\n")
        self.assertEqual((code, lane["exit"]), (2, 2))

    def test_a_probe_that_wrote_no_record_is_retried(self) -> None:
        probe = '[ "$(grep -c "^uv" "$TMP_DIR/log")" = 2 ]\n'
        code, lane = self.gate("echo 0", probe, "--token-file", "token")
        self.assertEqual((code, lane["ax_probe"]), (0, "pass"))


class MacosTierChecks(ScriptCase):
    """A check of a tool's output holds when the match comes before the end of it."""

    MORE = "for i in $(seq 1 20000); do echo 'another line of output'; done\n"

    def check(self, script: str, start: str, end: str, **env: str) -> subprocess.CompletedProcess[str]:
        text = (IMAGES / "macos/files" / script).read_text(encoding="utf-8")
        block = text[text.index(start) :]
        block = block[: block.index(end)]
        return self.run_cmd("/bin/bash", "-c", "set -euo pipefail\n" + block + "\necho accepted", **env)

    def test_chrome_signature(self) -> None:
        for team, accepted in (("EQHXZ8M8AV", True), ("XXXXXXXXXX", False)):
            with self.subTest(team):
                self.stub("codesign", f"echo TeamIdentifier={team} >&2\n{{ {self.MORE}}} >&2\n")
                res = self.check("tier-slim.sh", "codesign --verify", "got=")
                self.assertEqual("accepted" in res.stdout, accepted, res.stderr)

    def test_command_line_tools_offer(self) -> None:
        self.stub("softwareupdate", f"echo '* Label: CLT 1'\n{self.MORE}")
        for label, accepted in (("CLT 1", True), ("CLT 2", False)):
            with self.subTest(label):
                res = self.check(
                    "tier-full.sh", '    touch "$flag"', "    sudo_run softwareupdate", CLT_LABEL=label, flag=str(self.tmp / "flag"),
                )
                self.assertEqual("accepted" in res.stdout, accepted, res.stderr)


class WindowsBuild(ScriptCase):
    """Blocks of windows-2022/build-image.sh, which as a whole needs KVM."""

    def setUp(self) -> None:
        super().setUp()
        self.text = (IMAGES / "windows-2022/build-image.sh").read_text(encoding="utf-8")
        self.work = self.tmp / "work"
        self.work.mkdir()

    def extract(
        self, digest: str, base: str = "example.com/windows:2022", **env: str
    ) -> subprocess.CompletedProcess[str]:
        block = re.search(r'(?ms)^BASE_DIGEST=.*?^fi$', self.text)
        assert block
        self.stub(
            "crane",
            'case "$1" in\n  digest) echo "$DIGEST" ;;\n'
            '  export) d="$(mktemp -d)"; mkdir "$d/disk"; echo "disk of $4" >"$d/disk/disk.img"\n'
            '    tar -c -C "$d" disk/disk.img; [ -z "${CUT_OFF:-}" ] || exit 1 ;;\nesac\n',
        )
        code = f"set -euo pipefail\nBASE={base}\n" + block.group(0)
        return self.run_cmd("bash", "-c", code, WORK=str(self.work), DIGEST=digest, **env)

    def disk(self) -> str:
        return (self.work / "base/disk/disk.img").read_text(encoding="utf-8").strip()

    def test_the_disk_is_of_the_base_the_manifest_names(self) -> None:
        for digest in ("sha256:one", "sha256:two"):
            res = self.extract(digest)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(self.disk(), f"disk of example.com/windows@{digest}")

    def test_the_port_of_the_registry_is_not_taken_for_the_tag(self) -> None:
        for base in ("localhost:5000/a/windows:2022", "localhost:5000/a/windows"):
            res = self.extract("sha256:one", base)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(self.disk(), "disk of localhost:5000/a/windows@sha256:one")
        self.extract("sha256:one", "windows:2022")
        self.assertEqual(self.disk(), "disk of windows@sha256:one")

    def test_a_base_that_was_cut_off_is_not_reused(self) -> None:
        self.assertNotEqual(self.extract("sha256:one", CUT_OFF="1").returncode, 0)
        (self.work / "base/disk/disk.img").write_text("half", encoding="utf-8")
        self.assertEqual(self.extract("sha256:one").returncode, 0)
        self.assertEqual(self.disk(), "disk of example.com/windows@sha256:one")

    def test_a_complete_base_is_reused(self) -> None:
        self.assertEqual(self.extract("sha256:one").returncode, 0)
        (self.work / "base/disk/disk.img").write_text("kept", encoding="utf-8")
        self.assertEqual(self.extract("sha256:one").returncode, 0)
        self.assertEqual(self.disk(), "kept")

    def test_the_work_directory_goes_also_when_qemu_has_ended(self) -> None:
        block = re.search(r"(?ms)^cleanup\(\) \{$.*?^trap cleanup EXIT$", self.text)
        assert block
        # An ended child: bash keeps its PID, so no other process has it
        code = (
            "set -euo pipefail\nKEEP=0 HTTP_PID=\n"
            + block.group(0)
            + "\ntrue &\nQEMU_PID=$!\nwait $QEMU_PID\nexit 2\n"
        )
        res = self.run_cmd("bash", "-c", code, WORK=str(self.work))
        self.assertFalse(self.work.exists())
        self.assertEqual(res.returncode, 2)


class SshKeys(ScriptCase):
    """The container entrypoints run as root in a home the user controls."""

    ENTRYPOINTS = ("common/desktop/entrypoint.sh", "plain/ubuntu-server/files/entrypoint.sh")

    def install_keys(self, entrypoint: str) -> Path:
        text = (IMAGES / entrypoint).read_text(encoding="utf-8")
        block = re.search(r'(?ms)^if \[ -n "\$\{SSH_AUTHORIZED_KEYS:-\}" \]; then$.*?^fi$', text)
        assert block
        home = self.tmp / "home"
        code = "set -euo pipefail\nDESKTOP_USER=cua\n" + block.group(0).replace(
            "/home/", f"{home}/"
        )
        res = self.run_cmd("bash", "-c", code, SSH_AUTHORIZED_KEYS="ssh-ed25519 NEW")
        self.assertEqual(res.returncode, 0, res.stderr)
        return home / "cua/.ssh/authorized_keys"

    def setUp(self) -> None:
        super().setUp()
        self.stub(
            "runuser", LOG + 'while [ "$1" != -- ]; do shift; done; shift; AS_USER=1 exec "$@"\n'
        )
        # Root changing the owner or mode of something in the user's home
        self.stub("chown", LOG)
        self.stub(
            "install",
            'args=(); while [ $# -gt 0 ]; do case "$1" in -o|-g) shift ;; *) args+=("$1") ;; esac; shift; done\n'
            'exec /usr/bin/install "${args[@]}"\n',
        )

    def test_a_link_left_by_the_user_is_not_followed(self) -> None:
        for entrypoint in self.ENTRYPOINTS:
            with self.subTest(entrypoint):
                ssh = self.tmp / "home/cua/.ssh"
                shutil.rmtree(self.tmp / "home", ignore_errors=True)
                ssh.mkdir(parents=True)
                target = self.tmp / "system-file"
                target.write_text("system")
                (ssh / "authorized_keys").symlink_to(target)
                keys = self.install_keys(entrypoint)
                self.assertEqual(target.read_text(), "system")
                self.assertNotIn("chown", self.log())
                self.assertIn("runuser -u cua --", self.log())
                self.assertFalse(keys.is_symlink())
                self.assertEqual(keys.read_text(), "ssh-ed25519 NEW\n")
                self.assertEqual(stat.S_IMODE(keys.stat().st_mode), 0o600)
                self.assertEqual(stat.S_IMODE(ssh.stat().st_mode), 0o700)
                self.assertEqual([p.name for p in ssh.iterdir()], ["authorized_keys"])


class VncPassword(ScriptCase):
    def test_the_password_file_is_never_readable_by_others(self) -> None:
        text = (IMAGES / "common/desktop/start-desktop.sh").read_text(encoding="utf-8")
        block = re.search(r'(?ms)^if \[ "\$X_SERVER" = xvnc \].*?^fi$', text)
        assert block
        # Notes the file's mode while it is being written
        self.stub("vncpasswd", 'ls -l "$HOME/.vnc/passwd" | cut -c1-10 >"$TMP_DIR/mode"; cat\n')
        for name, before in (("first start", False), ("file of an earlier start", True)):
            with self.subTest(name):
                shutil.rmtree(self.tmp / ".vnc", ignore_errors=True)
                if before:
                    (self.tmp / ".vnc").mkdir()
                    (self.tmp / ".vnc/passwd").write_text("old")
                    (self.tmp / ".vnc/passwd").chmod(0o644)
                code = "set -euo pipefail\numask 022\nX_SERVER=xvnc\n" + block.group(0)
                res = self.run_cmd("bash", "-c", code, VNC_PASSWORD="secret")
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual((self.tmp / "mode").read_text().strip(), "-rw-------")
                self.assertEqual((self.tmp / ".vnc/passwd").read_text(), "secret\n")


class BootQemu(ScriptCase):
    def test_the_token_reaches_cloud_init_unchanged(self) -> None:
        token = 'it\'s a "token": #1 \\ {x}'
        self.stub("qemu-img", "exit 0\n")
        # Keeps the seed and ends the script before it boots anything
        self.stub("hdiutil", 'for d; do :; done; cp "$d/user-data" "$TMP_DIR/user-data"; exit 9\n')
        disk = self.tmp / "disk.img"
        disk.touch()
        self.run_cmd("bash", str(IMAGES / "common/boot-qemu.sh"), str(disk), "--env-token", token)
        text = (self.tmp / "user-data").read_text(encoding="utf-8")
        found = re.search(r"(?m)path: /etc/cua/env-token, .*content: (.*)\}$", text)
        assert found
        self.assertEqual(json.loads(found.group(1)), token)

    def test_a_check_whose_port_is_not_forwarded_is_refused(self) -> None:
        # Ends the script where it would go on to boot
        self.stub("qemu-img", "exit 9\n")
        disk = self.tmp / "disk.img"
        disk.touch()

        def status(*args: str) -> int:
            script = str(IMAGES / "common/boot-qemu.sh")
            return self.run_cmd("bash", script, str(disk), *args).returncode

        for args in (("--ssh",), ("--ssh-cmd", "true"), ("--rfb", "x.png"), ("--probe", "80,3211")):
            with self.subTest(args):
                self.assertEqual(status("--fwd", "80,2222", *args), 2)
                self.assertEqual(status("--fwd", "80,22,3211,5901", *args), 9)


class Fixtures(ScriptCase):
    def test_an_unknown_name_stops_no_other_program(self) -> None:
        other = subprocess.Popen(["sleep", "60"])
        self.addCleanup(other.wait)
        self.addCleanup(other.kill)
        # Finds the other program like a python3 of the user: by a pattern without a script
        self.stub("pgrep", f'[ "$4" != "python3 " ] || echo {other.pid}\n')
        for command in ("stop", "start"):
            res = self.run_cmd(
                "bash",
                str(IMAGES / "linux/fixtures/bin/cua-fixtures"),
                command,
                "typo",
                CUA_DESKTOP_RUNTIME_DIR=str(self.tmp),
                CUA_FIXTURE_LOG_DIR=str(self.tmp / "logs"),
            )
            self.assertEqual((res.returncode, res.stdout), (2, ""))
            self.assertIn("unknown fixture: typo", res.stderr)
            self.assertIsNone(other.poll())


class FirefoxRepo(ScriptCase):
    """The full tier takes only Firefox from Mozilla's APT repo, by a checked key."""

    def build(self, key: str) -> subprocess.CompletedProcess[str]:
        text = (IMAGES / "linux/Dockerfile").read_text(encoding="utf-8")
        blocks = re.findall(r"(?m)^RUN ((?:.*\\\n)*.*)$", text)
        code = next(b for b in blocks if "packages.mozilla.org/apt/repo-signing-key.gpg" in b)
        for name in ("etc/apt/keyrings", "etc/apt/sources.list.d", "etc/apt/preferences.d"):
            (self.tmp / name).mkdir(parents=True, exist_ok=True)
        code = re.sub(r"(?<![\w.])/(etc/apt|usr/lib/firefox|var/lib/apt)", rf"{self.tmp}/\1", code)
        self.stub(
            "curl",
            f'out=; while [ $# -gt 0 ]; do [ "$1" != -o ] || out="$2"; shift; done\n'
            f'if [ -n "$out" ]; then echo {key} >"$out"; else echo {key}; fi\n',
        )
        self.stub(
            "gpg",
            'case "$1" in --dearmor) cat ;; *) for f; do :; done; echo "fpr:::::::::$(cat "$f"):" ;; esac\n',
        )
        self.stub("apt-get", LOG)
        self.stub("firefox", "echo 1\n")
        pin = re.search(r"(?m)^ARG MOZILLA_APT_KEY=(\S+)$", text)
        return self.run_cmd("sh", "-c", code, MOZILLA_APT_KEY=pin.group(1) if pin else "")

    def test_another_key_stops_the_build(self) -> None:
        res = self.build("0" * 40)
        self.assertNotEqual(res.returncode, 0)
        self.assertNotIn("apt-get", self.log())

    def test_only_firefox_may_come_from_the_repo(self) -> None:
        res = self.build("35BAA0B33E9EB396F59CA838C0BA5CE6DC6315A3")
        self.assertEqual(res.returncode, 0, res.stderr)
        text = (self.tmp / "etc/apt/preferences.d/mozilla").read_text()
        rules = [
            dict(line.split(": ", 1) for line in rule.splitlines())
            for rule in text.strip().split("\n\n")
        ]
        priorities = {rule["Package"]: int(rule["Pin-Priority"]) for rule in rules}
        self.assertEqual(set(priorities), {"*", "firefox"})
        self.assertLess(priorities["*"], 0)
        self.assertGreater(priorities["firefox"], 1000)


class ContentLength(unittest.TestCase):
    """A negative length must not make a server read until the client hangs up."""

    def post(self, handler: type, path: str, length: str) -> int:
        server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        conn = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
        try:
            conn.putrequest("POST", path)
            conn.putheader("Content-Length", length)
            conn.endheaders()
            return conn.getresponse().status
        except (TimeoutError, OSError, http.client.HTTPException) as e:
            self.fail(f"no answer: {e!r}")
        finally:
            conn.close()
            server.shutdown()
            server.server_close()

    def test_fixture_server(self) -> None:
        sys.path.insert(0, str(IMAGES / "linux/fixtures"))
        self.addCleanup(sys.path.remove, str(IMAGES / "linux/fixtures"))
        with (
            tempfile.TemporaryDirectory() as tmp,
            unittest.mock.patch.dict(os.environ, CUA_FIXTURE_LOG_DIR=tmp),
        ):
            module = load(IMAGES / "linux/fixtures/http_server.py")
        module.LOG._fh.close()
        module.LOG = types.SimpleNamespace(emit=lambda *a, **k: None)
        for length in ("-1", "x"):
            with self.subTest(length):
                self.assertEqual(self.post(module.Handler, "/echo", length), 400)
        self.assertEqual(self.post(module.Handler, "/echo", "0"), 200)

    def test_fixture_server_logs_the_status_it_sent(self) -> None:
        sys.path.insert(0, str(IMAGES / "linux/fixtures"))
        self.addCleanup(sys.path.remove, str(IMAGES / "linux/fixtures"))
        with (
            tempfile.TemporaryDirectory() as tmp,
            unittest.mock.patch.dict(os.environ, CUA_FIXTURE_LOG_DIR=tmp),
        ):
            module = load(IMAGES / "linux/fixtures/http_server.py")
        module.LOG._fh.close()
        logged: list[tuple[str, int]] = []
        module.LOG = types.SimpleNamespace(emit=lambda _t, **k: logged.append((k["path"], k["status"])))
        web = str(IMAGES / "linux/fixtures/web")
        server = ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(module.Handler, directory=web))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        want = [("/", 200), ("/missing", 404), ("/health", 200)]
        for path, status in want:
            conn = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
            conn.request("GET", path)
            self.assertEqual(conn.getresponse().status, status)
            conn.close()
        server.shutdown()
        server.server_close()  # waits for the handlers
        self.assertEqual(logged, want)

    def test_bench_web_ctl(self) -> None:
        # websocket-client is in the image, not needed here
        with unittest.mock.patch.dict(sys.modules, websocket=types.ModuleType("websocket")):
            module = load(IMAGES / "bench/web/files/bench-web-ctl.py")
        module.Handler.log_message = lambda *a: None
        self.assertEqual(self.post(module.Handler, "/nothing", "-1"), 500)
        self.assertEqual(self.post(module.Handler, "/nothing", "0"), 404)


class BenchWebOrigin(unittest.TestCase):
    """The page in the benchmark's browser cannot use the API that drives it."""

    def test_requests_of_web_pages_are_refused(self) -> None:
        with unittest.mock.patch.dict(sys.modules, websocket=types.ModuleType("websocket")):
            module = load(IMAGES / "bench/web/files/bench-web-ctl.py")
        module.Handler.log_message = lambda *a: None
        ran: list[str] = []
        module.evaluate = lambda expression, await_promise: ran.append(expression) or {"value": 1}
        module.state = lambda: ran.append("state") or {"url": "", "title": ""}
        server = ThreadingHTTPServer(("127.0.0.1", 0), module.Handler)
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)

        def request(method: str, path: str, **headers: str) -> int:
            conn = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
            try:
                body = '{"expression": "1"}' if method == "POST" else None
                conn.request(method, path, body, headers)
                return conn.getresponse().status
            finally:
                conn.close()

        # What a browser sends for a form or a fetch without a CORS preflight
        for origin in ("https://site.example", "null"):
            page = {"Origin": origin, "Content-Type": "text/plain"}
            self.assertEqual(request("POST", "/eval", **page), 403)
            self.assertEqual(request("GET", "/state", **page), 403)
        self.assertEqual(ran, [])
        self.assertEqual(request("POST", "/eval"), 200)
        self.assertEqual(request("GET", "/state"), 200)
        self.assertEqual(ran, ["1", "state"])


class BenchWebNavigate(unittest.TestCase):
    """/navigate says whether the page loaded, as soon as that is known."""

    def navigate(
        self, reply: dict, events: tuple[str, ...] = (), early: tuple[str, ...] = ()
    ) -> dict:
        class Socket:
            def __init__(self) -> None:
                self.inbox: list[dict] = []

            def send(self, text: str) -> None:
                msg = json.loads(text)
                if msg["method"] == "Page.navigate":
                    self.inbox.extend({"method": event} for event in early)
                    self.inbox.append({"id": msg["id"], "result": reply})
                    self.inbox.extend({"method": event} for event in events)

            def recv(self) -> str:
                if not self.inbox:
                    raise TimeoutError("timed out")
                return json.dumps(self.inbox.pop(0))

            def close(self) -> None:
                pass

        websocket = types.ModuleType("websocket")
        websocket.create_connection = lambda *a, **k: Socket()  # type: ignore[attr-defined]
        with unittest.mock.patch.dict(sys.modules, websocket=websocket):
            module = load(IMAGES / "bench/web/files/bench-web-ctl.py")
        module.active_page = lambda: {"id": "1", "webSocketDebuggerUrl": "ws://x"}
        module._json = lambda *a, **k: None
        module.state = lambda: {"url": "u", "title": "t"}
        self.failure = module.CdpError
        return module.navigate("http://site.example/#part", "load", 5)

    def test_a_page_that_loads(self) -> None:
        reply = {"frameId": "f", "loaderId": "l"}
        self.assertEqual(self.navigate(reply, ("Page.loadEventFired",))["title"], "t")

    def test_the_load_of_the_page_before_does_not_count(self) -> None:
        reply = {"frameId": "f", "loaderId": "l"}
        load = ("Page.loadEventFired",)
        with self.assertRaisesRegex(TimeoutError, "timed out"):
            self.navigate(reply, early=load)
        self.assertEqual(self.navigate(reply, load, early=load)["title"], "t")

    def test_a_move_within_the_page_has_no_load_event(self) -> None:
        self.assertEqual(self.navigate({"frameId": "f"})["title"], "t")

    def test_a_failed_navigation_is_an_error(self) -> None:
        # The browser's error page fires a load event of its own.
        reply = {"frameId": "f", "loaderId": "l", "errorText": "net::ERR_NAME_NOT_RESOLVED"}
        with self.assertRaisesRegex(Exception, "ERR_NAME_NOT_RESOLVED"):
            self.navigate(reply, ("Page.loadEventFired",))


class OsworldEntrypoint(ScriptCase):
    """The desktop's programs do not inherit the token of the computer."""

    def test_no_spelling_of_the_token_is_inherited(self) -> None:
        text = (IMAGES / "bench/osworld/container/files/entrypoint.sh").read_text(encoding="utf-8")
        self.stub("ensure-env-token.sh", 'env | grep -c "TOKEN=secret" >"$TMP_DIR/given"\n')
        # Names only: a failure must not print the environment of whoever runs the tests
        self.stub("supervisord", 'env | grep -o "^CUA_[A-Z]*_TOKEN" >"$TMP_DIR/inherited"\n:\n')
        self.stub("install", "")
        self.stub("rm", "")
        for tool in ("/opt/cua/bin/ensure-env-token.sh", "/usr/local/bin/supervisord"):
            self.assertIn(tool, text)
            text = text.replace(tool, str(self.bin / Path(tool).name))
        names = ("CUA_ENV_TOKEN", "CUA_SPACESD_TOKEN", "CUA_GUESTD_TOKEN")
        res = self.run_cmd(
            "bash", "-c", text, CUA_DESKTOP_USER=getpass.getuser(), **dict.fromkeys(names, "secret")
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((self.tmp / "given").read_text().strip(), "3")
        self.assertEqual((self.tmp / "inherited").read_text().split(), [])


class GoldenPreflight(ScriptCase):
    """The macOS Space image's build checks the registry login before it starts."""

    def test_the_registry_token_is_not_in_the_process_arguments(self) -> None:
        script = IMAGES.parents[1] / "apps/cua-spaces/scripts/build-macos-golden.sh"
        text = script.read_text(encoding="utf-8")
        start = text.index('if [ -n "$PUSH_IMAGE" ]; then\n')
        block = text[start : text.index("\nfi\n", start) + 4]
        self.stub(
            "curl",
            'printf "%s\\n" "$*" >"$TMP_DIR/arguments"\n'
            'while [ $# -gt 0 ]; do [ "$1" != -K ] || cat "$2" >"$TMP_DIR/config"; shift; done\n'
            "echo '{\"token\": \"t\"}'\n",
        )
        env = {"PUSH_IMAGE": "macos:1", "PUSH_ORG": "org", "GITHUB_USERNAME": "me"}
        res = self.run_cmd("bash", "-euc", block, GITHUB_TOKEN="hidden-token", **env)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertNotIn("hidden-token", (self.tmp / "arguments").read_text())
        self.assertIn('user = "me:hidden-token"', (self.tmp / "config").read_text())


def _bash_with_wait_n() -> str | None:
    bash = shutil.which("bash")
    if not bash:
        return None
    probe = [bash, "-c", "((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 403))"]
    return bash if subprocess.run(probe).returncode == 0 else None


class DesktopRestart(ScriptCase):
    """A desktop whose session ended is torn down at once, so it can start again."""

    BASH = _bash_with_wait_n() or next(
        (b for b in ("/opt/homebrew/bin/bash", "/usr/local/bin/bash") if Path(b).exists()), None
    )

    @unittest.skipUnless(BASH, "start-desktop.sh needs bash 4.3")
    def test_the_accessibility_helper_does_not_hold_up_the_teardown(self) -> None:
        text = (IMAGES / "common/desktop/start-desktop.sh").read_text(encoding="utf-8")
        script = self.tmp / "start-desktop.sh"
        script.write_text(text.replace("/tmp/.X", f"{self.tmp}/.X"), encoding="utf-8")
        (self.tmp / "browser-sandbox.sh").write_text("browser_sandbox_env() { :; }\n")
        (self.tmp / ".X11-unix").mkdir()
        # Creates the socket the script waits for, by a short relative name
        serve = (
            'cd "$1" && exec python3 -c \'import socket, sys, time\n'
            "s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); time.sleep(60)' \"$2\"\n"
        )
        self.stub("Xvfb", 'set -- "$TMP_DIR/.X11-unix" "X${1#:}"\n' + serve)
        self.stub("dbus-daemon", 'set -- "$TMP_DIR" bus\n' + serve)
        # The session ends while the accessibility bus has not come up
        self.stub("startxfce4", "sleep 1\n")
        self.stub("busctl", "exit 1\n")
        self.stub("dbus-send", "exit 1\n")
        begin = time.monotonic()
        res = self.run_cmd(
            str(self.BASH), str(script), CUA_X_SERVER="xvfb", XDG_RUNTIME_DIR=str(self.tmp)
        )
        self.assertIn("a desktop process exited", res.stdout, res.stderr)
        self.assertEqual(res.returncode, 1)
        self.assertLess(time.monotonic() - begin, 20)


if __name__ == "__main__":
    unittest.main()
