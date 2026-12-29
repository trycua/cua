"""The container scripts talk to the Lume API and the VM without mangling values.

``curl``, ``sshpass`` and ``sleep`` are stand-ins on PATH; nothing leaves the
machine. Run with ``python3 -m unittest discover libs/lumier/tests``.
"""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlsplit

SRC = Path(__file__).resolve().parents[1] / "src"
VNC_PASSWORD = "vnc-secret"
RUNNING = json.dumps(
    {
        "status": "running",
        "ipAddress": "192.0.2.1",
        "vncUrl": f"vnc://:{VNC_PASSWORD}@127.0.0.1:5901",
    },
    separators=(",", " : "),
)
NASTY = '/Users Shared/a b&c#d%25/it\'s "quoted" $(touch injected)'

CURL = f"""#!{sys.executable}
import json, os, sys
with open(os.environ["CURL_LOG"], "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\\n")
if "POST" in sys.argv and sys.argv[-1].endswith("/pull") and os.environ.get("PULL_FAILS"):
    print('{{"message": "manifest unknown"}}')
    sys.exit(22 if "--fail-with-body" in sys.argv else 0)
if "POST" not in sys.argv and "PATCH" not in sys.argv:
    print(os.environ["CURL_REPLY"])
"""
# Runs the remote command here, as the VM's login shell would.
SSHPASS = f"""#!{sys.executable}
import os, subprocess, sys
command = sys.argv[-1]
with open(os.environ["SSH_LOG"], "a") as log:
    log.write(command + "\\n")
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
            env={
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
            },
        )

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
        result = self.bash("start_vm", CURL_REPLY=missing, PULL_FAILS="1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("manifest unknown", result.stderr)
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

    def test_a_failed_hook_is_reported_and_leaves_the_vm_running(self):
        script = f'execute_remote_script h u p "{self.tmp}/hook.sh" pw ""'
        self.assertEqual(self.bash(script, SSH_FAILS="1").returncode, 1)
        result = self.bash("start_vm", SSH_FAILS="1")
        self.assertEqual(result.returncode, 0)
        self.assertIn("on-logon hook did not run", result.stderr)
        # One stop before the start, because the VM was running; none after it.
        self.assertEqual(len([r for r in self.requests() if r[0].endswith("/stop")]), 1)


if __name__ == "__main__":
    unittest.main()
