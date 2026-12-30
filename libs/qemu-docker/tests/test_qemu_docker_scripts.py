"""Entrypoints stop with their VM; guest setup verifies what it installs and fails loudly.

The scripts run here with their fixed paths moved into a temporary directory
and stand-ins for the system commands. The PowerShell tests need ``pwsh``. Run
with ``python3 -m unittest discover libs/qemu-docker/tests``.
"""

import functools
import hashlib
import http.server
import io
import json
import os
import re
import shutil
import signal
import socket
import stat
import subprocess
import tarfile
import tempfile
import threading
import time
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WINDOWS_SETUP = ROOT / "windows" / "src" / "vm" / "setup"
# Loops are bounded, so nothing survives a failing test for long.
VM = """#!/bin/sh
trap 'echo stopped >"{tmp}/vm.stopped"; exit 0' TERM
[ -z "$VM_EXITS" ] || exit "$VM_EXITS"
i=0
while [ $i -lt 200 ]; do
    [ -e "{tmp}/vm.crash" ] && exit 7
    /bin/sleep 0.05
    i=$((i + 1))
done
"""


class ScriptTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.log = self.tmp / "output"
        (self.tmp / "bin").mkdir()

    def stub(self, name, body):
        path = self.tmp / "bin" / name
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)

    def script(self, source, paths):
        text = (ROOT / source).read_text(encoding="utf-8")
        for old, new in paths.items():
            self.assertIn(old, text)
            text = text.replace(old, new)
        path = self.tmp / "script.sh"
        path.write_text(text)
        return path

    def start(self, script, **env):
        env = {"PATH": f"{self.tmp}/bin:{os.environ['PATH']}", **env}
        with self.log.open("wb") as log:
            process = subprocess.Popen(["bash", str(script)], stdout=log, stderr=log, env=env)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        return process

    def wait_for_output(self, text):
        deadline = time.monotonic() + 8
        while text not in self.log.read_text(encoding="utf-8", errors="replace"):
            self.assertLess(time.monotonic(), deadline, self.log.read_text(errors="replace"))
            time.sleep(0.02)

    def wait_for_file(self, name):
        deadline = time.monotonic() + 8
        while not (self.tmp / name).exists():
            self.assertLess(time.monotonic(), deadline, self.log.read_text(errors="replace"))
            time.sleep(0.02)


class EntrypointTest(ScriptTest):
    READY = "Container running"

    def entrypoint(self, flavor):
        vm = self.tmp / "vm"
        vm.write_text(VM.format(tmp=self.tmp))
        vm.chmod(0o755)
        self.stub("ps", "echo dnsmasq")
        self.stub("grep", 'case "$1" in -oP) echo 192.0.2.1 ;; *) cat ;; esac')
        # Like curl, fails without an answer; its status is 000 then.
        self.stub(
            "curl",
            'echo "$*" >>"$CURL_LOG"; [ -z "$CURL_HANGS" ] || exec /bin/sleep 8;'
            ' printf "%s" "$HTTP_STATUS"; [ "$HTTP_STATUS" != 000 ]',
        )
        self.stub("sleep", f'touch "{self.tmp}/sleeping"; exec /bin/sleep "${{SLEEP:-0.05}}"')
        self.stub("tail", "exec /bin/sleep 8")
        self.stub("find", "true")
        (self.tmp / "oem").mkdir(exist_ok=True)
        paths = {"/run/cua-qmp": f"{self.tmp}/qmp", "/usr/bin/tini -s /run/entry.sh": str(vm)}
        if flavor == "windows":
            paths["/oem/"] = f"{self.tmp}/oem/"
        return self.script(f"{flavor}/src/entry.sh", paths)

    def boot(self, flavor, status="200", **env):
        self.curl_log = self.tmp / "curl.log"
        script = self.entrypoint(flavor)
        return self.start(script, HTTP_STATUS=status, CURL_LOG=str(self.curl_log), **env)

    def test_docker_stop_reaches_the_vm(self):
        for flavor in ("linux", "windows"):
            with self.subTest(flavor):
                (self.tmp / "vm.stopped").unlink(missing_ok=True)
                process = self.boot(flavor)
                self.wait_for_output(self.READY)
                process.send_signal(signal.SIGTERM)
                self.assertEqual(process.wait(timeout=5), 0)
                self.assertTrue((self.tmp / "vm.stopped").exists())

    def test_docker_stop_reaches_the_vm_while_it_boots(self):
        for flavor in ("linux", "windows"):
            for wait, env in (
                ("curl.log", {"CURL_HANGS": "1"}),
                ("sleeping", {"status": "000", "SLEEP": "8"}),
            ):
                with self.subTest(flavor, wait=wait):
                    for name in ("vm.stopped", "curl.log", "sleeping"):
                        (self.tmp / name).unlink(missing_ok=True)
                    process = self.boot(flavor, **env)
                    self.wait_for_file(wait)
                    process.send_signal(signal.SIGTERM)
                    self.assertEqual(process.wait(timeout=5), 0)
                    self.assertTrue((self.tmp / "vm.stopped").exists())

    def test_the_container_ends_with_the_vm(self):
        process = self.boot("linux")
        self.wait_for_output(self.READY)
        (self.tmp / "vm.crash").touch()
        self.assertEqual(process.wait(timeout=5), 7)

    def test_the_windows_container_ends_with_the_vm(self):
        process = self.boot("windows")
        self.wait_for_output(self.READY)
        (self.tmp / "vm.crash").touch()
        self.assertEqual(process.wait(timeout=5), 7)

    def test_a_vm_that_dies_before_it_has_an_address_ends_the_wait(self):
        for flavor in ("linux", "windows"):
            with self.subTest(flavor):
                script = self.entrypoint(flavor)
                self.stub("grep", "exit 1")
                self.assertEqual(self.start(script, VM_EXITS="7").wait(timeout=5), 7)

    def test_a_vm_that_dies_while_booting_is_an_error(self):
        for flavor in ("linux", "windows"):
            for code, expected in (("0", 1), ("3", 3)):
                with self.subTest(flavor=flavor, code=code):
                    process = self.boot(flavor, status="000", VM_EXITS=code)
                    self.assertEqual(process.wait(timeout=5), expected)

    def test_the_readiness_probe_is_bounded(self):
        for flavor in ("linux", "windows"):
            with self.subTest(flavor):
                self.boot(flavor)
                self.wait_for_output(self.READY)
                self.assertIn("--max-time 10", self.curl_log.read_text())

    @unittest.skipUnless(shutil.which("curl"), "needs curl")
    def test_the_answer_of_a_proxy_is_not_the_vm(self):
        # A proxy answers 502 for a VM that does not listen yet.
        asked = []

        class Proxy(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                asked.append(self.path)
                self.send_error(502)

            def log_message(self, *args):
                pass

        proxy = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
        self.addCleanup(proxy.server_close)
        self.addCleanup(proxy.shutdown)
        threading.Thread(target=proxy.serve_forever, daemon=True).start()
        # Bound but not listening: connections are refused.
        closed = socket.socket()
        self.addCleanup(closed.close)
        closed.bind(("127.0.0.1", 0))
        env = {
            "http_proxy": f"http://127.0.0.1:{proxy.server_port}",
            "CUA_ENV_PORT": str(closed.getsockname()[1]),
        }
        for flavor in ("linux", "windows"):
            with self.subTest(flavor):
                script = self.entrypoint(flavor)
                self.stub("grep", 'case "$1" in -oP) echo 127.0.0.1 ;; *) cat ;; esac')
                (self.tmp / "bin" / "curl").unlink()
                self.start(script, **env)
                self.wait_for_output("Waiting for cua-spacesd to be ready")
                self.assertEqual(asked, [])

    def start_android(self, adb="", **env):
        runner = self.tmp / "vm"
        runner.write_text(VM.format(tmp=self.tmp))
        runner.chmod(0o755)
        self.stub(
            "adb",
            f'case "$*" in {adb} devices) echo "emulator-5554 device" ;; *getprop*) echo 1 ;;'
            " *packages) echo com.example.cua.wallpaper ;; esac",
        )
        # macOS has no timeout; every limit is a second here unless a test chooses another.
        self.stub("timeout", 'shift 3; exec perl -e \'alarm shift; exec @ARGV\' "${LIMIT:-1}" "$@"')
        # The container can share the host's processes: only its own emulator is its business.
        self.stub("pkill", f'echo "$*" >>"{self.tmp}/pkill.log"')
        self.stub("sleep", "exec /bin/sleep 0.05")
        paths = {"/home/androidusr/docker-android/mixins/scripts/run.sh": str(runner)}
        return self.start(self.script("android/src/entry.sh", paths), **env)

    def android(self, adb=""):
        process = self.start_android(adb)
        self.wait_for_output("control it over ADB")
        return process

    def test_the_emulator_gets_the_requested_device_or_the_default_one(self):
        for env, device in (({}, "Nexus 5"), ({"EMULATOR_DEVICE": "Phone"}, "Phone")):
            with self.subTest(device):
                self.start_android(**env)
                self.wait_for_output(f'Emulator "{device}" is ready')

    def test_android_leaves_other_emulators_alone(self):
        self.android()
        self.assertFalse((self.tmp / "pkill.log").exists())

    def test_an_emulator_that_dies_while_booting_is_an_error(self):
        for code, expected in (("0", 1), ("3", 3)):
            with self.subTest(code):
                process = self.start_android("devices) ;;", VM_EXITS=code)
                self.assertEqual(process.wait(timeout=5), expected)

    def test_a_failed_wallpaper_install_leaves_the_emulator_running(self):
        process = self.android("*packages) ;; install*) exit 1 ;;")
        self.assertIsNone(process.poll())
        self.assertIn("Failed to install", self.log.read_text(encoding="utf-8"))

    def test_an_installed_wallpaper_is_found_in_a_long_package_list(self):
        self.android(
            "*packages) echo com.example.cua.wallpaper; i=0; while [ $i -lt 20000 ]; do"
            " echo package:com.example.other || exit 1; i=$((i + 1)); done ;;"
        )
        self.assertIn("already installed", self.log.read_text(encoding="utf-8"))

    def test_the_wallpaper_app_may_read_the_images_it_is_given(self):
        # Android 11 gives an app no storage access until someone grants it.
        calls = self.tmp / "adb.log"
        for state, adb in (("new", "*packages) ;;"), ("already installed", "")):
            with self.subTest(state):
                calls.unlink(missing_ok=True)
                self.android(f'log) ;; esac; echo "$*" >>"{calls}"; case "$*" in {adb}')
                self.assertIn(
                    "shell pm grant com.example.cua.wallpaper"
                    " android.permission.READ_EXTERNAL_STORAGE",
                    calls.read_text().splitlines()[-1],
                )

    def test_an_adb_call_that_hangs_while_booting_is_repeated(self):
        for call in ("devices", "*getprop*"):
            with self.subTest(call):
                hung = self.tmp / "hung"
                hung.unlink(missing_ok=True)
                self.start_android(
                    f'{call}) [ -e "{hung}" ] || {{ touch "{hung}"; exec /bin/sleep 30; }};'
                    ' case "$*" in devices) echo "emulator-5554 device" ;; *) echo 1 ;; esac ;;'
                )
                self.wait_for_output("control it over ADB")

    def test_docker_stop_during_the_wallpaper_install_reaches_the_emulator(self):
        installing = self.tmp / "installing"
        process = self.start_android(
            f'*packages) ;; install*) touch "{installing}"; exec /bin/sleep 8 ;;', LIMIT="60"
        )
        self.wait_for_file("installing")
        process.send_signal(signal.SIGTERM)
        self.assertEqual(process.wait(timeout=5), 0)
        self.assertTrue((self.tmp / "vm.stopped").exists())

    def test_docker_stop_during_a_slow_adb_call_reaches_the_emulator(self):
        # Every limit of an adb call is as long as the time docker stop allows, or longer.
        for call, started in (
            ("start-server", False),
            ("devices", True),
            ("*getprop*", True),
            ("*packages", True),
            ("*grant*", True),
        ):
            with self.subTest(call):
                (self.tmp / "vm.stopped").unlink(missing_ok=True)
                slow = self.tmp / "slow"
                slow.unlink(missing_ok=True)
                process = self.start_android(
                    f'{call}) touch "{slow}"; exec /bin/sleep 8 ;;', LIMIT="60"
                )
                self.wait_for_file("slow")
                process.send_signal(signal.SIGTERM)
                self.assertEqual(process.wait(timeout=4), 0)
                self.assertEqual((self.tmp / "vm.stopped").exists(), started)

    def test_android_ends_with_the_status_of_the_emulator(self):
        process = self.android()
        (self.tmp / "vm.crash").touch()
        self.assertEqual(process.wait(timeout=5), 7)

    def test_docker_stop_reaches_the_android_emulator(self):
        process = self.android()
        process.send_signal(signal.SIGTERM)
        self.assertEqual(process.wait(timeout=5), 0)
        self.assertTrue((self.tmp / "vm.stopped").exists())


class AndroidHealthTest(ScriptTest):
    def test_only_an_emulator_that_adb_can_use_is_healthy(self):
        for name in ("Dockerfile", "dev.Dockerfile"):
            text = (ROOT / "android" / name).read_text(encoding="utf-8")
            check = re.search(r"HEALTHCHECK .*\\\n\s+CMD (.*)", text).group(1)
            for state, healthy in (
                ("emulator-5554\\tdevice", True),
                ("emulator-5554\\toffline", False),
                ("emulator-5554\\tunauthorized", False),
                ("", False),
            ):
                with self.subTest(name, state=state):
                    self.stub("adb", f'printf "List of devices attached\\n{state}\\n\\n"')
                    env = {"PATH": f"{self.tmp}/bin:{os.environ['PATH']}"}
                    result = subprocess.run(["sh", "-c", check], env=env)
                    self.assertEqual(result.returncode == 0, healthy)


class LinuxSetupTest(ScriptTest):
    SETUP = "linux/src/vm/setup/"

    def setUp(self):
        super().setUp()
        self.oem = self.tmp / "oem"
        self.oem.mkdir()
        # sudo without root: package and service commands do nothing here.
        self.stub(
            "sudo",
            'case "$1" in apt-get|systemctl|ufw) exit 0 ;; chown) ls -l "$3" >>"$CHOWN_LOG"; exit 0 ;;'
            ' install) shift; for a in "$@"; do shift; case "$a" in -o|root|-g|docker) ;;'
            ' *) set -- "$@" "$a" ;; esac; done; exec install "$@" ;; esac; exec "$@"',
        )
        self.stub("sleep", "true")

    def run_setup(self, name, **env):
        script = self.script(self.SETUP + name, {"/opt/oem": str(self.oem)})
        return self.start(script, **env).wait(timeout=30)

    def test_a_failed_setup_step_fails_the_installation(self):
        (self.oem / "setup.sh").write_text("exit 3\n")
        self.assertNotEqual(self.run_setup("install.sh"), 0)
        self.assertNotIn("Completed", self.log.read_text())

        (self.oem / "setup-spacesd.sh").write_text("exit 3\n")
        self.assertNotEqual(self.run_setup("setup.sh"), 0)
        self.assertNotIn("Completed", self.log.read_text())

        (self.oem / "setup-spacesd.sh").unlink()
        self.assertNotEqual(self.run_setup("setup.sh"), 0)

    def test_the_status_of_a_failed_setup_step_is_passed_on(self):
        (self.oem / "setup.sh").write_text("exit 4\n")
        self.assertEqual(self.run_setup("install.sh"), 4)
        self.assertIn("exit code: 4", self.log.read_text())
        (self.oem / "setup-spacesd.sh").write_text("exit 5\n")
        self.assertEqual(self.run_setup("setup.sh"), 5)

    def test_working_setup_steps_complete(self):
        (self.oem / "setup.sh").write_text("true\n")
        self.assertEqual(self.run_setup("install.sh"), 0, self.log.read_text())
        (self.oem / "setup-spacesd.sh").write_text("true\n")
        self.assertEqual(self.run_setup("setup.sh"), 0, self.log.read_text())

    def install_spacesd(self, checksum=None, pinned=True, **env):
        archive = self.tmp / "archive"
        with tarfile.open(archive, "w:gz") as tar:
            member = tarfile.TarInfo("cua-spacesd")
            member.size = 6
            tar.addfile(member, io.BytesIO(b"daemon"))
        actual = hashlib.sha256(archive.read_bytes()).hexdigest()
        digest = checksum or actual
        if pinned:
            env["CUA_SPACESD_SHA256"] = actual
        (self.tmp / "archive.sha256").write_text(f"{digest}  asset\n")
        self.stub(
            "curl",
            'file=archive; out=/dev/stdout; while [ $# -gt 0 ]; do case "$1" in'
            ' *.sha256) file=archive.sha256 ;; -o) out="$2" ;; esac; shift; done;'
            f' cat "{self.tmp}/$file" >"$out"',
        )
        self.stub("sha256sum", 'exec shasum -a 256 "$@"')
        self.stub("ufw", "true")
        self.stub("uname", "echo x86_64")
        for name in ("local", "etc/systemd/system", "etc/X11/Xsession.d"):
            (self.tmp / name).mkdir(parents=True, exist_ok=True)
        text = (ROOT / self.SETUP / "setup-spacesd.sh").read_text(encoding="utf-8")
        for old, new in {
            "/usr/local/bin": f"{self.tmp}/local",
            "/etc/": f"{self.tmp}/etc/",
            "/opt/oem": str(self.oem),
        }.items():
            self.assertIn(old, text)
            text = text.replace(old, new)
        script = self.tmp / "script.sh"
        script.write_text(text)
        env["CHOWN_LOG"] = str(self.tmp / "chown.log")
        return self.start(script, **env).wait(timeout=30)

    @unittest.skipUnless(shutil.which("shasum"), "needs shasum")
    def test_spacesd_with_the_published_checksum_is_installed(self):
        self.assertEqual(self.install_spacesd(), 0, self.log.read_text())
        self.assertEqual((self.tmp / "local" / "cua-spacesd").read_text(), "daemon")
        token = self.tmp / "etc" / "cua" / "env-token"
        self.assertRegex(token.read_text(), r"\A[0-9a-f]{64}\Z")
        self.assertEqual(stat.S_IMODE(token.stat().st_mode), 0o640)
        # The token was never written first and restricted later.
        self.assertFalse((self.tmp / "chown.log").exists())

    @unittest.skipUnless(shutil.which("shasum"), "needs shasum")
    def test_no_readable_copy_of_a_chosen_token_is_left(self):
        (self.oem / "env-token").write_text("chosen")
        self.assertEqual(self.install_spacesd(), 0, self.log.read_text())
        token = self.tmp / "etc" / "cua" / "env-token"
        self.assertEqual(token.read_text(), "chosen")
        self.assertEqual(stat.S_IMODE(token.stat().st_mode), 0o640)
        self.assertFalse((self.oem / "env-token").exists())
        # Running setup again keeps the token.
        self.assertEqual(self.install_spacesd(), 0, self.log.read_text())
        self.assertEqual(token.read_text(), "chosen")

    @unittest.skipUnless(shutil.which("shasum"), "needs shasum")
    def test_spacesd_with_another_checksum_is_refused(self):
        self.assertNotEqual(self.install_spacesd("0" * 64), 0)
        self.assertFalse((self.tmp / "local" / "cua-spacesd").exists())

    @unittest.skipUnless(shutil.which("shasum"), "needs shasum")
    def test_a_replaced_spacesd_is_refused_with_its_own_checksum(self):
        # Whoever can replace the archive of a release can replace its .sha256.
        self.assertNotEqual(self.install_spacesd(pinned=False), 0)
        self.assertIn("Checksum mismatch", self.log.read_text())
        self.assertFalse((self.tmp / "local" / "cua-spacesd").exists())

    @unittest.skipUnless(shutil.which("shasum"), "needs shasum")
    def test_another_spacesd_version_needs_its_digest(self):
        version = {"CUA_SPACESD_VERSION": "0.2.0"}
        self.assertNotEqual(self.install_spacesd(pinned=False, **version), 0)
        self.assertIn("CUA_SPACESD_SHA256", self.log.read_text())
        self.assertFalse((self.tmp / "local" / "cua-spacesd").exists())
        self.assertEqual(self.install_spacesd(**version), 0, self.log.read_text())
        self.assertTrue((self.tmp / "local" / "cua-spacesd").exists())

    @unittest.skipUnless(shutil.which("shasum"), "needs shasum")
    def test_the_new_token_is_never_where_others_can_read_it(self):
        self.stub(
            "install",
            'for a in "$@"; do case "$a" in */env-token)'
            f' ls -ld "$(dirname "$a")" >>"{self.tmp}/token-dirs"; break ;; esac; done\n'
            'exec /usr/bin/install "$@"',
        )
        self.assertEqual(self.install_spacesd(), 0, self.log.read_text())
        self.assertRegex((self.tmp / "token-dirs").read_text(), r"\Adrwx------")


class AndroidBuildTest(ScriptTest):
    def test_replaced_downloads_stop_the_build(self):
        used = self.tmp / "used"
        self.stub("sha256sum", 'exec shasum -a 256 "$@"')
        for tool in ("apt-get", "dos2unix"):
            self.stub(tool, "true")
        self.stub("wget", 'for url; do :; done; echo replaced >"${url##*/}"')
        self.stub("curl", 'while [ "$1" != -o ]; do shift; done; echo replaced >"$2"')
        self.stub("unzip", f'echo used >>"{used}"; mkdir -p cmdline-tools')
        self.stub("chmod", f'echo used >>"{used}"')
        for dockerfile in ("Dockerfile", "dev.Dockerfile"):
            text = (ROOT / "android" / dockerfile).read_text(encoding="utf-8")
            runs = re.findall(r"(?m)^RUN ((?:.*\\\n)*.*)$", text)
            for file in ("commandlinetools", "gradle-wrapper.jar"):
                with self.subTest(dockerfile, file=file):
                    work = Path(tempfile.mkdtemp(dir=self.tmp))
                    (work / "gradle" / "wrapper").mkdir(parents=True)
                    code = next(run for run in runs if file in run)
                    result = subprocess.run(
                        ["sh", "-c", code.replace("/opt/android-sdk", f"{work}/sdk")],
                        cwd=work,
                        env={"PATH": f"{self.tmp}/bin:{os.environ['PATH']}"},
                        capture_output=True,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(used.exists(), "a replaced download was used")


class AndroidImageTest(unittest.TestCase):
    def test_every_build_download_is_verified(self):
        for name in ("Dockerfile", "dev.Dockerfile"):
            text = (ROOT / "android" / name).read_text(encoding="utf-8")
            downloads = re.findall(r"(?:wget|curl) .*?https://\S+/(\S+)", text, re.DOTALL)
            self.assertEqual(len(downloads), 2)
            for file in downloads:
                with self.subTest(name, file=file):
                    self.assertRegex(
                        text, rf'echo "[0-9a-f]{{64}}  \S*{re.escape(file)}" \| sha256sum -c -'
                    )
        wrapper = ROOT / "android/src/wallpaper-manager/gradle/wrapper/gradle-wrapper.properties"
        self.assertRegex(wrapper.read_text(), r"(?m)^distributionSha256Sum=[0-9a-f]{64}$")


class WindowsSetupTest(unittest.TestCase):
    def test_every_tool_is_pinned(self):
        tools = json.loads((WINDOWS_SETUP / "tools_config.json").read_text(encoding="utf-8"))
        self.assertIn("git", tools)
        for name, tool in tools.items():
            with self.subTest(name):
                self.assertRegex(tool.get("sha256", ""), r"\A[0-9a-f]{64}\Z")
                self.assertTrue(tool["mirrors"])
                for url in tool["mirrors"]:
                    self.assertTrue(url.startswith("https://"), url)
                    self.assertNotRegex(url, "latest|release-essentials")

    def test_a_failed_setup_script_fails_the_installation(self):
        install = (WINDOWS_SETUP / "install.bat").read_text(encoding="utf-8")
        after = install[install.index('setup.ps1" >>') :]
        self.assertRegex(after, r"if %ERRORLEVEL% neq 0 \([^)]*exit /b 1\s*\)")
        self.assertGreater(after.index("completed"), after.index("exit /b 1"))

    def test_setup_only_runs_verified_downloads(self):
        setup = (WINDOWS_SETUP / "setup.ps1").read_text(encoding="utf-8")
        calls = re.findall(r"Invoke-DownloadFileFromAvailableMirrors (.*)", setup)
        self.assertEqual(len(calls), 9)
        for call in calls:
            self.assertRegex(call, r"\A-mirrorUrls (\$\w+)\.mirrors -sha256 \1\.sha256 -outfile ")
        for path in WINDOWS_SETUP.glob("*.ps*1"):
            text = path.read_text(encoding="utf-8")
            self.assertNotRegex(text, r"Invoke-Expression|DownloadString|\biex\b", path.name)
            # Its install script has no fixed version, so nothing to check it against.
            self.assertNotRegex(text, r"(?i)choco", path.name)

    def test_starting_the_spacesd_task_again_adds_no_second_daemon(self):
        setup = (WINDOWS_SETUP / "setup-spacesd.ps1").read_text(encoding="utf-8")
        # The task runs as long as its wrapper, so the wrapper must wait for the daemon loop.
        self.assertRegex(setup, r'(?m)^objShell\.Run ".*\$StartScript.*", 0, True$')
        self.assertIn("-MultipleInstances IgnoreNew", setup)
        self.assertIn("-ExecutionTimeLimit ([TimeSpan]::Zero)", setup)

    def test_gimp_is_looked_up_where_its_installer_puts_it(self):
        tools = json.loads((WINDOWS_SETUP / "tools_config.json").read_text(encoding="utf-8"))
        major, minor = re.search(r"gimp-(\d+)\.(\d+)", tools["GIMP"]["mirrors"][0]).groups()
        setup = (WINDOWS_SETUP / "setup.ps1").read_text(encoding="utf-8")
        folders = re.findall(r"C:\\Program Files\\(GIMP [^\\]+)\\bin(\S*)\"", setup)
        self.assertEqual(
            folders, [(f"GIMP {major}", f"\\gimp-{major}.{minor}.exe"), (f"GIMP {major}", "")]
        )

    @unittest.skipUnless(shutil.which("pwsh"), "needs PowerShell")
    def test_the_spacesd_token_is_private_and_never_empty(self):
        text = (WINDOWS_SETUP / "setup-spacesd.ps1").read_text(encoding="utf-8")
        step = text[text.index("# Persistent token") : text.index("try {\n  netsh")]
        for name, oem, existing, expected in (
            ("generated", None, None, r"[0-9a-f]{64}"),
            ("empty", None, "", r"[0-9a-f]{64}"),
            ("kept", None, "kept-token", "kept-token"),
            ("chosen", "chosen-token\r\n", "kept-token", "chosen-token"),
        ):
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                if oem is not None:
                    (root / "env-token").write_text(oem)
                if existing is not None:
                    (root / "token").write_text(existing)
                result = self.pwsh(
                    f"""
                    Set-StrictMode -Version Latest
                    $ErrorActionPreference = 'Continue'
                    function Write-Log {{}}
                    # Records the grants, and what the file held by then.
                    function icacls {{
                        "$args" | Set-Content '{root}/acl'
                        (Get-Item $args[0]).Length | Set-Content '{root}/size'
                        $global:LASTEXITCODE = 0
                    }}
                    $script:LogFile = '{root}/log'
                    $scriptFolder = '{root}'
                    $TokenFile = '{root}/token'
                    $Username = 'Docker'
                    {step}
                    """
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertRegex((root / "token").read_bytes().decode(), rf"\A{expected}\Z")
                self.assertTrue((root / "acl").exists(), "every local user can read the token")
                self.assertFalse((root / "env-token").exists(), "a readable copy is left")
                self.assertEqual((root / "size").read_text().strip(), "0")
                self.assertEqual(
                    (root / "acl").read_text().strip(),
                    f"{root}/token /inheritance:r /grant:r *S-1-5-18:F *S-1-5-32-544:F Docker:R",
                )

    @unittest.skipUnless(shutil.which("pwsh"), "needs PowerShell")
    def test_every_benchmark_app_is_installed_on_a_new_machine(self):
        setup = (WINDOWS_SETUP / "setup.ps1").read_text(encoding="utf-8")
        apps = setup[setup.index("if ($installWinarenaApps) {") :]
        result = self.pwsh(
            f"""
            Set-StrictMode -Version Latest
            $ErrorActionPreference = 'Continue'
            Import-Module '{WINDOWS_SETUP / "setup-utils.psm1"}'
            # Nothing is installed yet, and every download works.
            function Test-Path {{ $false }}
            function Get-Command {{ }}
            function Get-WmiObject {{ }}
            function Get-ChildItem {{ }}
            function New-Item {{ }}
            function Set-ItemProperty {{ }}
            function Remove-Item {{ }}
            function Add-ToEnvPath {{ }}
            function 7z {{ }}
            function Invoke-DownloadFileFromAvailableMirrors {{ $true }}
            function Start-Process {{ Write-Host "RUN $args" }}
            $env:TEMP = 'T'
            $installWinarenaApps = $true
            $toolsList = Get-Tools -toolsConfigJson (Get-Content -Raw '{WINDOWS_SETUP}/tools_config.json')
            {apps}
            """
        )
        output = result.stdout + result.stderr
        # ffmpeg is an archive. Git is installed before the others.
        for installer in (
            "7_zip.exe",
            "chrome_installer.exe",
            "libreOffice_installer.msi",
            "vlc_installer.exe",
            "gimp_installer.exe",
            "VSCodeSetup.exe",
            "ThunderbirdSetup.exe",
        ):
            with self.subTest(installer):
                self.assertRegex(output, rf"RUN .*{re.escape(installer)}")
        self.assertNotIn("already installed", output)

    @unittest.skipUnless(shutil.which("pwsh"), "needs PowerShell")
    def test_powershell_scripts_parse(self):
        for path in sorted(WINDOWS_SETUP.glob("*.ps*1")):
            with self.subTest(path.name):
                result = self.pwsh(
                    "$errors = $null; [void][System.Management.Automation.Language.Parser]::"
                    f"ParseFile('{path}', [ref]$null, [ref]$errors); $errors; exit $errors.Count"
                )
                self.assertEqual(result.returncode, 0, result.stdout)

    @unittest.skipUnless(shutil.which("pwsh"), "needs PowerShell")
    def test_spacesd_is_unpacked_only_with_the_published_checksum(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with zipfile.ZipFile(root / "spacesd.zip", "w") as archive:
                archive.writestr("cua-spacesd.exe", "daemon")
            digest = hashlib.sha256((root / "spacesd.zip").read_bytes()).hexdigest()
            (root / "spacesd.zip.sha256").write_text(f"{digest}  spacesd.zip\n")
            self.assertEqual(self.install_spacesd(root, "good").returncode, 0)
            self.assertEqual((root / "good" / "cua-spacesd.exe").read_text(), "daemon")
            (root / "spacesd.zip.sha256").write_text("0" * 64 + "  spacesd.zip\n")
            self.assertNotEqual(self.install_spacesd(root, "bad").returncode, 0)
            self.assertFalse((root / "bad").exists())

    def install_spacesd(self, root, name):
        """The download step of setup-spacesd.ps1 against a local server."""
        text = (WINDOWS_SETUP / "setup-spacesd.ps1").read_text(encoding="utf-8")
        step = text[text.index("$zip = ") : text.index("$Exe = ")]

        class Handler(http.server.SimpleHTTPRequestHandler):
            def log_message(self, *args):
                pass

        server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", 0), functools.partial(Handler, directory=str(root))
        )
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            return self.pwsh(
                f"""
                $ErrorActionPreference = 'Continue'
                Import-Module '{WINDOWS_SETUP / "setup-utils.psm1"}'
                function Start-Sleep {{}}
                $env:TEMP = '{root}/temp-{name}'
                New-Item -ItemType Directory $env:TEMP | Out-Null
                $script:LogFile = '{root}/log'
                $InstallDir = '{root}/{name}'
                $Url = 'http://127.0.0.1:{server.server_port}/spacesd.zip'
                $PinnedSha256 = '{hashlib.sha256((root / "spacesd.zip").read_bytes()).hexdigest()}'
                {step}
                """
            )
        finally:
            server.shutdown()
            server.server_close()

    # Functions win over cmdlets of the same name, also inside the module.
    FAKES = """
        $ErrorActionPreference = 'Continue'
        function global:Start-Sleep { }
        function global:Invoke-RestMethod {
            [CmdletBinding()] param($Uri, $OutFile, $Headers)
            if ($env:ARCHIVE) { Copy-Item $env:ARCHIVE $OutFile }
            else { Set-Content -Path $OutFile -Value $Uri -NoNewline }
        }
        function global:Invoke-WebRequest {
            [CmdletBinding()] param($Uri, $OutFile, [switch]$UseBasicParsing, $TimeoutSec)
            (Get-FileHash $env:ARCHIVE).Hash + '  asset' | Set-Content $OutFile
        }
        function global:icacls { $global:LASTEXITCODE = 0 }
    """

    def download(self, mirrors, sha256):
        """What the mirror function left at its target; each fake file holds its URL."""
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "installer.exe"
            urls = ", ".join(f"'{url}'" for url in mirrors)
            result = self.pwsh(
                f"""
                {self.FAKES}
                Import-Module '{WINDOWS_SETUP / "setup-utils.psm1"}'
                $ok = Invoke-DownloadFileFromAvailableMirrors -mirrorUrls {urls} `
                    -sha256 '{sha256}' -outfile '{out}'
                "RESULT=$ok"
                """
            )
            self.assertIn(f"RESULT={out.exists()}", result.stdout, result.stderr)
            self.assertLessEqual(len(list(Path(tmp).iterdir())), 1)
            return out.read_text() if out.exists() else None

    @unittest.skipUnless(shutil.which("pwsh"), "needs PowerShell")
    def test_the_first_mirror_with_the_expected_file_is_used(self):
        mirrors = ["https://one.example/a.exe", "https://two.example/a.exe"]
        digest = hashlib.sha256(mirrors[1].encode()).hexdigest()
        self.assertEqual(self.download(mirrors, digest), mirrors[1])

    @unittest.skipUnless(shutil.which("pwsh"), "needs PowerShell")
    def test_unexpected_or_unverifiable_files_are_refused(self):
        for digest in ("0" * 64, ""):
            with self.subTest(digest):
                self.assertIsNone(self.download(["https://one.example/a.exe"], digest))

    def setup_spacesd(self, archive, **env):
        """setup-spacesd.ps1 up to the firewall rule; whether it got there and installed."""
        text = (WINDOWS_SETUP / "setup-spacesd.ps1").read_text(encoding="utf-8")
        text = text[: text.index("try {\n  netsh")]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for old, new in {
                "C:\\OEM": WINDOWS_SETUP,
                "C:\\Windows\\Temp": root / "log",
                "C:\\Program Files\\cua-spacesd": root / "app",
                "C:\\ProgramData\\cua": root / "data",
            }.items():
                self.assertIn(old, text)
                text = text.replace(old, str(new))
            (root / "setup.ps1").write_text(text + "\n'SETUP DONE'\n")
            (root / "archive.zip").write_bytes(archive)
            env = {"TEMP": tmp, "ARCHIVE": f"{tmp}/archive.zip", **env}
            variables = "\n".join(f"$env:{name} = '{value}'" for name, value in env.items())
            result = self.pwsh(f"{self.FAKES}\n{variables}\n& '{tmp}/setup.ps1'")
            installed = (root / "app" / "cua-spacesd.exe").exists()
            return "SETUP DONE" in result.stdout, installed, result.stdout + result.stderr

    @unittest.skipUnless(shutil.which("pwsh"), "needs PowerShell")
    def test_only_the_pinned_windows_spacesd_is_installed(self):
        data = io.BytesIO()
        with zipfile.ZipFile(data, "w") as archive:
            archive.writestr("cua-spacesd.exe", "daemon")
        good = data.getvalue()
        broken = b"not a zip"
        version = {"CUA_SPACESD_VERSION": "0.2.0"}

        def pin(content):
            return {"CUA_SPACESD_SHA256": hashlib.sha256(content).hexdigest()}

        for name, content, env, works, message in (
            ("pinned", good, pin(good), True, "installed at"),
            ("another version", good, {**version, **pin(good)}, True, "installed at"),
            ("no digest for it", good, version, False, "needs CUA_SPACESD_SHA256"),
            ("replaced with its checksum", good, {}, False, "is published with SHA-256"),
            ("broken archive", broken, pin(broken), False, "Failed to download"),
        ):
            with self.subTest(name):
                done, installed, output = self.setup_spacesd(content, **env)
                self.assertEqual((done, installed), (works, works), output)
                self.assertIn(message, output)

    def pwsh(self, script):
        return subprocess.run(
            ["pwsh", "-NoProfile", "-NonInteractive", "-Command", script],
            capture_output=True,
            text=True,
            timeout=120,
        )


if __name__ == "__main__":
    unittest.main()
