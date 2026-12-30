"""The container scripts talk to the Lume API and the VM without mangling values.

``curl``, ``sshpass`` and ``sleep`` are stand-ins on PATH; nothing leaves the
machine. Run with ``python3 -m unittest discover libs/lumier/tests``.
"""

import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlsplit

SRC = Path(__file__).resolve().parents[1] / "src"
VNC_PASSWORD = "vnc-secret"


def vm_json(status, ip=None, vnc_url=None):
    """A VM as the Lume API writes it: compact, escaped slashes, null for what is unknown."""
    vm = {"status": status, "ipAddress": ip, "vncUrl": vnc_url}
    return json.dumps(vm, separators=(",", ":")).replace("/", "\\/")


STOPPED = vm_json("stopped")
BOOTING = vm_json("running")
RUNNING = vm_json("running", "192.0.2.1", f"vnc://:{VNC_PASSWORD}@127.0.0.1:5901")
NASTY = '/Users Shared/a b&c#d%25/it\'s "quoted" $(touch injected)'

CURL = f"""#!{sys.executable}
import json, os, sys
with open(os.environ["CURL_LOG"], "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\\n")
if os.environ.get("PULL_HANGS") and sys.argv[-1].endswith("/pull"):
    os.execv("/bin/sleep", ["sleep", "8"])
failing = os.environ.get("API_FAILS")
if failing and "-X" in sys.argv and sys.argv[-1].endswith(failing):
    print('{{"message": "refused by the API"}}')
    sys.exit(22 if "--fail-with-body" in sys.argv else 0)
if "-X" not in sys.argv:
    # One line per GET; the last one repeats.
    count = os.environ["CURL_LOG"] + ".gets"
    with open(count, "a+") as gets:
        gets.seek(0)
        seen = len(gets.read())
        gets.write(".")
    replies = os.environ["CURL_REPLY"].split("\\n")
    print(replies[min(seen, len(replies) - 1)])
"""
# Runs the remote command here, as the VM's login shell would.
SSHPASS = f"""#!{sys.executable}
import os, subprocess, sys
command = sys.argv[-1]
with open(os.environ["SSH_LOG"], "a") as log:
    log.write(command + "\\n")
with open(os.environ["SSH_LOG"] + ".args", "a") as log:
    log.write(" ".join(sys.argv[1:]) + "\\n")
with open(os.environ["SSH_LOG"] + ".passwords", "a") as log:
    log.write(os.environ.get("SSHPASS", "") + "\\n")
if os.environ.get("SSH_HANGS"):
    os.execv("/bin/sleep", ["sleep", "8"])
if command == "exit":
    sys.exit(0)
if os.environ.get("SSH_FAILS"):
    sys.exit(255)
sys.exit(subprocess.run(["bash", "-c", command]).returncode)
"""
HOOK = 'printf "%s\\n" "$1" "$2" "$VNC_PASSWORD" "$SHARED_FOLDER_PATH" "$VNC_DEBUG"\n'


class LumierScripts(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        for name, body in {
            "curl": CURL,
            "sshpass": SSHPASS,
            "sleep": "#!/bin/sh\n",
        }.items():
            path = self.tmp / "bin" / name
            path.parent.mkdir(exist_ok=True)
            path.write_text(body)
            path.chmod(0o755)
        (self.tmp / "shared").mkdir()
        (self.tmp / "hook.sh").write_text(HOOK)
        for name in ("curl.log", "ssh.log"):
            (self.tmp / name).touch()

    def bash(self, script, **env):
        """``script`` with both libraries, whose fixed paths point into the test."""
        libraries = "\n".join(
            (SRC / "lib" / name).read_text(encoding="utf-8") for name in ("utils.sh", "vm.sh")
        )
        libraries = libraries.replace('"/shared"', f'"{self.tmp}/shared"')
        libraries = libraries.replace("/run/lifecycle/on-logon.sh", f"{self.tmp}/hook.sh")
        return subprocess.run(
            ["bash", "-c", f"{libraries}\n{script}\nstatus=$?; wait; exit $status"],
            cwd=self.tmp,
            capture_output=True,
            text=True,
            timeout=60,
            env=self.env(**env),
        )

    def env(self, **env):
        return {
            "PATH": f"{self.tmp}/bin:{os.environ['PATH']}",
            "CURL_LOG": str(self.tmp / "curl.log"),
            "SSH_LOG": str(self.tmp / "ssh.log"),
            "CURL_REPLY": RUNNING,
            "LUME_API_TOKEN": "token",
            "LUMIER_DEBUG": "0",
            "VERSION": "ghcr.io/example/image:latest",
            "VM_NAME": "vm",
            "HOST_STORAGE_PATH": "ephemeral",
            "HOST_SHARED_PATH": "",
            "HOST_USER": "lume",
            "HOST_PASSWORD": "lume",
            "RAM_SIZE": "8192",
            "CPU_CORES": "4",
            "DISPLAY": "1024x768",
            **env,
        }

    def requests(self):
        """(path, query, JSON body) of every API call."""
        found = []
        for line in (self.tmp / "curl.log").read_text().splitlines():
            args = json.loads(line)
            url = urlsplit(args[-1])
            body = json.loads(args[args.index("-d") + 1]) if "-d" in args else None
            found.append((url.path, parse_qs(url.query), body))
        return found

    def request(self, suffix):
        [found] = [r for r in self.requests() if r[0].endswith(suffix)]
        return found

    def changes(self):
        """The last path segment of every API call that changes something, in order."""
        return [path.rsplit("/", 1)[1] for path, _, body in self.requests() if body is not None]

    def test_the_shared_directory_reaches_the_api_whole(self):
        result = self.bash("start_vm", HOST_SHARED_PATH=NASTY)
        self.assertEqual(result.returncode, 0, result.stderr)
        path, _, body = self.request("/run")
        self.assertEqual(path, "/lume/vms/vm/run")
        self.assertEqual(body["sharedDirectories"], [{"hostPath": NASTY, "readOnly": False}])
        self.assertEqual(
            (body["noDisplay"], body["recoveryMode"], body["storage"]), (True, False, "ephemeral")
        )

    def test_the_storage_path_is_the_same_in_every_call(self):
        script = """
            storage=$STORAGE_UNDER_TEST
            lume_get "a vm" "$storage"; lume_delete "a vm" "$storage"
            lume_stop "a vm" "$storage"; lume_set "a vm" "$storage" 6 4096 800x600
            lume_pull image vm "$storage"; lume_run --storage "$storage" "a vm"
        """
        self.bash(script, STORAGE_UNDER_TEST=NASTY)
        requests = self.requests()
        self.assertEqual(len(requests), 6)
        for path, query, body in requests:
            self.assertEqual(body["storage"] if body else query["storage"][0], NASTY)
            self.assertIn(unquote(path).split("/")[2:4], (["vms", "a vm"], ["pull"]))
        settings = {"cpu": 6, "memory": "4.0GB", "display": "800x600", "storage": NASTY}
        self.assertIn(settings, [body for _, _, body in requests])
        self.assertFalse((self.tmp / "injected").exists())

    def test_a_vm_name_stays_one_part_of_the_url(self):
        name = "my vm/../other?x=1#y"
        self.bash('lume_get "$NAME" s; lume_delete "$NAME" s; lume_stop "$NAME" s', NAME=name)
        self.bash('lume_set "$NAME" s 4 8192 1x1; lume_run --storage s "$NAME"', NAME=name)
        paths = [path for path, _, _ in self.requests()]
        self.assertEqual(len(paths), 5)
        for path in paths:
            self.assertEqual(unquote(path.split("/")[3]), name)
        self.assertEqual([len(path.split("/")) for path in paths], [4, 4, 5, 4, 5])

    def test_a_pull_names_its_image_and_registry(self):
        self.bash('lume_pull "$IMAGE" vm s ghcr.io org', IMAGE=NASTY)
        _, _, body = self.request("/pull")
        self.assertEqual(
            body,
            {
                "image": NASTY,
                "name": "vm",
                "registry": "ghcr.io",
                "organization": "org",
                "storage": "s",
            },
        )

    def test_an_image_reference_is_split_like_the_registry_does(self):
        missing = '{"message": "Virtual machine not found"}'
        for reference, expected in {
            "ghcr.io/example/macos:1": ("ghcr.io", "example", "macos:1"),
            "ghcr.io/org/team/image:1": ("ghcr.io", "org/team", "image:1"),
            "localhost:5000/org/image:1": ("localhost:5000", "org", "image:1"),
            "org/image:1": ("ghcr.io", "org", "image:1"),
            "org/team/image:1": ("ghcr.io", "org/team", "image:1"),
            "image:1": ("ghcr.io", "trycua", "image:1"),
        }.items():
            with self.subTest(reference):
                (self.tmp / "curl.log").write_text("")
                self.bash("start_vm", VERSION=reference, CURL_REPLY=missing, API_FAILS="/pull")
                _, _, body = self.request("/pull")
                self.assertEqual((body["registry"], body["organization"], body["image"]), expected)

    def test_a_cpu_count_cannot_add_fields(self):
        result = self.bash("""lume_set vm s '4, "storage": "other"' 8192 1024x768""")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.requests(), [])

    def test_debug_mode_starts_the_vm_and_hides_the_vnc_password(self):
        result = self.bash('start_vm && echo "port=$VNC_PORT"', LUMIER_DEBUG="1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("Timed out", result.stdout)
        hook = f"{VNC_PASSWORD}\n\n{VNC_PASSWORD}\n\n1\n"
        self.assertIn(hook, result.stdout)
        self.assertNotIn(VNC_PASSWORD, result.stdout.replace(hook, "") + result.stderr)
        self.assertIn("[DEBUG]", result.stderr)

    def test_a_failed_pull_is_reported(self):
        missing = '{"message": "Virtual machine not found"}'
        result = self.bash("start_vm", CURL_REPLY=missing, API_FAILS="/pull")
        self.assertEqual(result.returncode, 1)
        self.assertIn("refused by the API", result.stderr)
        self.assertNotIn("Timed out", result.stdout)

    def test_the_hook_gets_its_values_and_no_command_line_shows_them(self):
        password = "a'b $(touch injected)"
        script = f'execute_remote_script h u p "{self.tmp}/hook.sh" "$PASSWORD" "$HOST_SHARED_PATH"'
        result = self.bash(script, PASSWORD=password, HOST_SHARED_PATH=NASTY)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.splitlines(),
            [password, NASTY, password, "/Volumes/My Shared Files", "0"],
        )
        self.assertFalse((self.tmp / "injected").exists())
        self.assertNotIn(password, (self.tmp / "ssh.log").read_text())

    def test_a_user_script_that_reads_stdin_leaves_the_hook_its_own(self):
        shared = self.tmp / "vm shared"
        (shared / "lifecycle").mkdir(parents=True)
        (shared / "lifecycle" / "on-logon.sh").write_text("#!/bin/bash\ncat\nexit 3\n")
        hook = (SRC / "hooks" / "on-logon.sh").read_text(encoding="utf-8")
        hook = hook.replace("/Volumes/My Shared Files", str(shared))
        (self.tmp / "hook.sh").write_text(hook)
        result = self.bash(f'execute_remote_script h u p "{self.tmp}/hook.sh" pw data')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.splitlines(),
            [
                "[VM] Executing user lifecycle script",
                "[VM] User lifecycle script failed with exit code: 3",
            ],
        )

    def test_a_failed_hook_is_reported_and_leaves_the_vm_running(self):
        script = f'execute_remote_script h u p "{self.tmp}/hook.sh" pw ""'
        self.assertEqual(self.bash(script, SSH_FAILS="1").returncode, 1)
        result = self.bash("start_vm", SSH_FAILS="1")
        self.assertEqual(result.returncode, 0)
        self.assertIn("on-logon hook did not run", result.stderr)
        # One stop before the start, because the VM was running; none after it.
        self.assertEqual(self.changes(), ["stop", "vm", "run"])

    def test_a_running_vm_is_stopped_before_it_gets_new_settings(self):
        result = self.bash("start_vm")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.changes(), ["stop", "vm", "run"])

    def test_a_vm_without_an_address_is_still_booting(self):
        replies = "\n".join((STOPPED, BOOTING, BOOTING, RUNNING))
        result = self.bash('start_vm && echo "password=$VNC_PASSWORD"', CURL_REPLY=replies)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"password={VNC_PASSWORD}\n", result.stdout)
        ssh = (self.tmp / "ssh.log.args").read_text()
        self.assertIn("lume@192.0.2.1 ", ssh)
        self.assertNotIn("lume@null", ssh)

    def test_a_vm_that_never_gets_an_address_times_out(self):
        result = self.bash("start_vm", CURL_REPLY=f"{STOPPED}\n{BOOTING}")
        self.assertEqual(result.returncode, 1)
        self.assertIn("Timed out", result.stdout)
        self.assertEqual((self.tmp / "ssh.log").read_text(), "")
        self.assertEqual(self.changes(), ["vm", "run", "stop"])

    def test_a_refused_change_ends_the_start(self):
        for failing, done in (
            ("/stop", ["stop"]),
            ("/vms/vm", ["stop", "vm"]),
            ("/run", ["stop", "vm", "run"]),
        ):
            with self.subTest(failing):
                (self.tmp / "curl.log").write_text("")
                result = self.bash("start_vm", API_FAILS=failing)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("refused by the API", result.stderr)
                self.assertEqual(self.changes(), done)

    def test_an_unusable_answer_is_not_taken_for_a_vm(self):
        for answer in ("", '{"message":"Unauthorized"}', "<html>"):
            with self.subTest(answer):
                result = self.bash("start_vm", CURL_REPLY=answer)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(answer or "no answer", result.stderr)
                self.assertEqual(self.changes(), [])

    def test_ssh_attempts_are_bounded(self):
        self.assertEqual(self.bash("start_vm").returncode, 0)
        calls = (self.tmp / "ssh.log.args").read_text().splitlines()
        self.assertEqual(len(calls), 2)
        for call in calls:
            self.assertIn("-o ConnectTimeout=10 ", call)

    def test_no_command_line_shows_the_ssh_password(self):
        result = self.bash("start_vm", HOST_PASSWORD="ssh-secret")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("ssh-secret", (self.tmp / "ssh.log.args").read_text())
        # Once to wait for SSH, once for the hook.
        self.assertEqual((self.tmp / "ssh.log.passwords").read_text(), "ssh-secret\n" * 2)

    def start_entry(self, **env):
        text = (SRC / "bin" / "entry.sh").read_text(encoding="utf-8")
        for old, new in {"/run/config": SRC / "config", "/run/lib": SRC / "lib"}.items():
            self.assertIn(old, text)
            text = text.replace(old, str(new))
        entry = self.tmp / "entry.sh"
        entry.write_text(text)
        with (self.tmp / "output").open("wb") as output:
            process = subprocess.Popen(
                ["bash", str(entry)],
                stdout=output,
                stderr=output,
                env=self.env(**env),
            )
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        return process

    def test_docker_stop_while_waiting_for_ssh_stops_the_vm(self):
        process = self.start_entry(CURL_REPLY=f"{STOPPED}\n{RUNNING}", SSH_HANGS="1")
        deadline = time.monotonic() + 8
        while not (self.tmp / "ssh.log.args").exists():
            self.assertLess(time.monotonic(), deadline, (self.tmp / "output").read_text())
            time.sleep(0.02)
        process.send_signal(signal.SIGTERM)
        self.assertEqual(process.wait(timeout=5), 0)
        self.assertEqual(self.changes(), ["vm", "run", "stop"])

    def deleted(self):
        """(path, storage) of every VM the scripts deleted."""
        found = []
        for line in (self.tmp / "curl.log").read_text().splitlines():
            args = json.loads(line)
            if "DELETE" in args:
                url = urlsplit(args[-1])
                found.append((url.path, parse_qs(url.query)["storage"]))
        return found

    def test_a_failed_start_leaves_no_ephemeral_vm_behind(self):
        for storage, expected in (
            ("ephemeral", [("/lume/vms/vm", ["ephemeral"])]),
            ("/data/vms", []),
        ):
            with self.subTest(storage):
                (self.tmp / "curl.log").write_text("")
                process = self.start_entry(
                    CURL_REPLY=STOPPED, API_FAILS="/run", HOST_STORAGE_PATH=storage
                )
                self.assertEqual(process.wait(timeout=20), 1)
                self.assertIn("Failed to start VM", (self.tmp / "output").read_text())
                self.assertEqual(self.deleted(), expected)

    def test_a_failed_pull_deletes_nothing(self):
        missing = '{"message": "Virtual machine not found"}'
        process = self.start_entry(CURL_REPLY=missing, API_FAILS="/pull")
        self.assertEqual(process.wait(timeout=20), 1)
        self.assertEqual(self.deleted(), [])

    def test_docker_stop_during_a_pull_is_handled_at_once(self):
        missing = '{"message": "Virtual machine not found"}'
        process = self.start_entry(CURL_REPLY=missing, PULL_HANGS="1")
        deadline = time.monotonic() + 8
        while "/lume/pull" not in (self.tmp / "curl.log").read_text():
            self.assertLess(time.monotonic(), deadline, (self.tmp / "output").read_text())
            time.sleep(0.02)
        process.send_signal(signal.SIGTERM)
        self.assertEqual(process.wait(timeout=5), 0)
        self.assertIn("Interrupted during image pull", (self.tmp / "output").read_text())
        self.assertEqual(self.changes(), ["pull"])


class LumierImage(unittest.TestCase):
    def test_novnc_and_websockify_are_built_in_at_fixed_commits(self):
        dockerfile = (SRC.parent / "Dockerfile").read_text(encoding="utf-8")
        self.assertNotRegex(dockerfile, r"refs/heads|/(master|main)\b")
        for name in ("NOVNC", "WEBSOCKIFY"):
            self.assertRegex(dockerfile, rf"(?m)^ARG {name}_COMMIT=[0-9a-f]{{40}}$")
        # Where novnc_proxy looks before it clones the default branch.
        self.assertRegex(dockerfile, r'"\$WEBSOCKIFY_COMMIT" /opt/noVNC/utils/websockify;')

    def test_the_build_stops_when_a_commit_cannot_be_fetched(self):
        dockerfile = (SRC.parent / "Dockerfile").read_text(encoding="utf-8")
        runs = re.findall(r"(?m)^RUN ((?:.*\\\n)*.*)$", dockerfile)
        [code] = [run for run in runs if "$NOVNC_COMMIT" in run]
        with tempfile.TemporaryDirectory() as tmp:
            git = Path(tmp) / "git"
            git.write_text('#!/bin/sh\ncase "$*" in *fetch*) exit 1 ;; esac\n')
            git.chmod(0o755)
            result = subprocess.run(
                ["sh", "-c", code.replace("/opt/noVNC", f"{tmp}/noVNC") + "\necho done"],
                env={
                    "PATH": f"{tmp}:{os.environ['PATH']}",
                    "NOVNC_COMMIT": "a",
                    "WEBSOCKIFY_COMMIT": "b",
                },
                capture_output=True,
                text=True,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("done", result.stdout)


if __name__ == "__main__":
    unittest.main()
