"""Tests for uninstall.sh (python3 -m unittest discover scripts/install/tests).

Hermetic, in the style of libs/cua-driver/scripts/tests/test_uninstall_*.py: a
throwaway HOME, a PATH that holds only symlinks to a few real utilities plus
recording fakes (cua, launchctl, systemctl, security, ...), and an `rm` that
refuses anything outside the sandbox. Nothing here touches the real home
folder, /Applications, the real Keychain or a real service.
"""

import contextlib
import http.server
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
SCRIPT = HERE / "uninstall.sh"

# Real utilities the script needs; everything else is a fake or absent.
REAL_TOOLS = (
    "awk", "cat", "cmp", "curl", "cut", "dirname", "env", "grep", "head", "kill", "ls", "mkdir",
    "mktemp", "od", "printf", "readlink", "rmdir", "sed", "sort", "tr", "wc", "bash",
)

FAKE_CUA = """#!/bin/sh
printf 'cua[%s]: %s\\n' "${CUA_HOME:-}" "$*" >>"$FAKE_CALLS"
case "$*" in
"--version") echo "cua 0.31.28 (test)" ;;
"sandbox ls --local --no-size")
    if [ -f "$FAKE_SPACES" ]; then cat "$FAKE_SPACES"; else echo "No sandboxes found."; fi
    ;;
"host remove --force --uninstalling") rm -rf "${CUA_HOME:-$HOME/.cua}/host" ;;
"agents remove --help")
    # A cua before the agents fix has neither --include-cua-driver nor --dry-run.
    echo "Usage: cua agents remove [OPTIONS]"
    echo "      --agents <AGENTS>  --skills-only  --mcp-only  -y, --yes"
    if [ -z "${FAKE_CUA_OLD_AGENTS:-}" ]; then
        echo "      --include-cua-driver  Also remove Cua Driver's skill and MCP server"
        echo "      --dry-run             List exactly what would be removed"
    fi
    ;;
"agents remove --agents all --dry-run" | "agents remove --agents all --include-cua-driver --dry-run")
    echo "Dry run: nothing is changed."
    echo "  would remove MCP server cua: ~/.claude.json"
    echo "  would remove skill cua-spaces: ~/.claude/skills/cua-spaces"
    echo "  - MCP server cua-driver: ~/.claude.json kept (Cua Driver's; --include-cua-driver removes it)"
    if [ -n "${FAKE_CUA_PLAN_FAILS:-}" ]; then
        # One agent's config is unreadable: the others are still listed, and the exit status is 1.
        echo "  FAILED MCP server cua: ~/.codex/config.toml (left unchanged)"
        exit 1
    fi
    ;;
esac
exit 0
"""


def write_executable(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


class Sandbox:
    """A fake computer: HOME, a recording PATH and an rm that stays inside."""

    def __init__(self, root, os_name="Darwin", shell="/bin/sh"):
        self.root = Path(root).resolve()
        self.home = self.root / "home"
        self.bin = self.root / "bin"
        self.calls = self.root / "calls.log"
        self.spaces = self.root / "spaces.txt"
        self.shell = shell
        self.os_name = os_name
        self.home.mkdir()
        (self.root / "tmp").mkdir()
        self.calls.write_text("")
        for tool in REAL_TOOLS:
            real = shutil.which(tool)
            if real:
                (self.bin / tool).parent.mkdir(parents=True, exist_ok=True)
                (self.bin / tool).symlink_to(real)
        # rm keeps real semantics but may only act inside the sandbox.
        guard = self.root / "safe_rm.py"
        guard.write_text(
            "import os, pathlib, sys\n"
            f"root = pathlib.Path({str(self.root)!r})\n"
            "for arg in sys.argv[1:]:\n"
            "    if arg.startswith('-'): continue\n"
            "    parent = pathlib.Path(os.path.abspath(arg)).parent\n"
            "    assert root == parent or root in parent.parents, 'rm outside the sandbox: ' + arg\n"
            "os.execv('/bin/rm', ['/bin/rm', *sys.argv[1:]])\n"
        )
        write_executable(self.bin / "rm", f"#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(guard))} \"$@\"\n")
        # Records every sleep: the timeout watchdog must never park a long one.
        write_executable(self.bin / "sleep", "#!/bin/sh\nprintf 'sleep: %s\\n' \"$*\" >>\"$FAKE_CALLS\"\nexec " + shlex.quote(shutil.which("sleep")) + " \"$@\"\n")
        write_executable(self.bin / "id", '#!/bin/sh\nif [ "${1:-}" = -u ]; then echo "${FAKE_UID:-1000}"; fi\n')
        # No process is seen unless a test adds one: `sys/proc` is empty, lsof silent.
        write_executable(self.bin / "lsof", "#!/bin/sh\nexit 1\n")
        write_executable(self.bin / "ps", "#!/bin/sh\necho 'Mon Dec 28 10:00:00 2026'\n")
        (self.root / "sys" / "proc").mkdir(parents=True)
        for name in (
            "pkill", "killall", "launchctl", "systemctl", "security", "osascript", "defaults", "umount",
            "diskutil", "pkgutil", "apt-get", "sudo", "secret-tool", "fusermount", "tccutil",
        ):
            self.fake_recording(name)
        write_executable(self.bin / "mount", "#!/bin/sh\ncat \"${FAKE_MOUNTS:-/dev/null}\"\n")
        self.fake_security()
        write_executable(self.bin / "cua", FAKE_CUA)
        self.env = {
            "HOME": str(self.home),
            "PATH": str(self.bin),
            "TMPDIR": str(self.root / "tmp"),
            # The macOS system python writes bytecode caches under $HOME.
            "PYTHONDONTWRITEBYTECODE": "1",
            "FAKE_CALLS": str(self.calls),
            "FAKE_SPACES": str(self.spaces),
            "CUA_UNINSTALL_OS": os_name,
            "CUA_UNINSTALL_NONINTERACTIVE": "1",
            # /Applications, /usr/local/bin, /opt and /etc live in here.
            "CUA_UNINSTALL_ROOT": str(self.root / "sys"),
        }
        self.sys = self.root / "sys"

    def fake_recording(self, name):
        write_executable(self.bin / name, f"#!/bin/sh\nprintf '{name}: %s\\n' \"$*\" >>\"$FAKE_CALLS\"\nexit 0\n")

    def fake_security(self):
        """A Keychain with items listed in keychain.txt as `service|account` lines."""
        store = self.root / "keychain.txt"
        store.write_text("")
        write_executable(
            self.bin / "security",
            f"""#!/bin/sh
store={shlex.quote(str(store))}
printf 'security: %s\\n' "$*" >>"$FAKE_CALLS"
verb="$1"; shift
service=""; account=""
while [ $# -gt 0 ]; do
    case "$1" in
    -s) service="$2"; shift ;;
    -a) account="$2"; shift ;;
    esac
    shift
done
match() {{ awk -F'|' -v s="$service" -v a="$account" '$1 == s && (a == "" || $2 == a) {{ print; exit }}' "$store"; }}
case "$verb" in
find-generic-password) [ -n "$(match)" ] ;;
delete-generic-password)
    line="$(match)"
    [ -n "$line" ] || exit 44
    grep -vxF "$line" "$store" >"$store.new" || true
    cat "$store.new" >"$store"
    ;;
esac
""",
        )
        self.keychain = store

    # -- fixtures -------------------------------------------------------------
    def put(self, relative, text="x\n", mode=None):
        path = self.home / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        if mode is not None:
            path.chmod(mode)
        return path

    def put_sys(self, relative, text="x\n", mode=None):
        path = self.sys / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        if mode is not None:
            path.chmod(mode)
        return path

    def cli(self, relative=".local/bin/cua"):
        path = self.home / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(self.bin / "cua", path)
        return path

    def keychain_add(self, *items):
        with open(self.keychain, "a") as fh:
            for item in items:
                fh.write(item + "\n")

    def keychain_items(self):
        return [line for line in self.keychain.read_text().splitlines() if line]

    def run(self, *args, env=None, shell=None):
        e = dict(self.env)
        e.update(env or {})
        return subprocess.run(
            [shell or self.shell, str(SCRIPT), *args],
            env=e, text=True, capture_output=True, cwd=str(self.root), check=False,
        )

    def call_log(self):
        return self.calls.read_text().splitlines()

    def index(self, fragment):
        for i, line in enumerate(self.call_log()):
            if fragment in line:
                return i
        return -1

    def exists(self, relative):
        path = self.home / relative
        return path.exists() or path.is_symlink()


@contextlib.contextmanager
def sandbox():
    with tempfile.TemporaryDirectory(prefix="cua-uninstall-test-") as root:
        yield Sandbox(root)


def shells():
    found = ["/bin/sh"]
    dash = shutil.which("dash")
    if dash and Path(dash).resolve() != Path("/bin/sh").resolve():
        found.append(dash)
    return found


PATH_BLOCK = '\n# Added by the cua installer\nexport PATH="{home}/.local/bin:$PATH"\n'


def installed_mac(box):
    """Everything install.sh and the Cua Spaces app leave on a Mac (sandboxed)."""
    box.put("Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac", "app\n", 0o755)
    box.cli()
    box.put(".zshrc", "alias a=b\n" + PATH_BLOCK.format(home=box.home) + "export KEEP=1\n")
    box.put("Library/LaunchAgents/com.trycua.spacesd.host.plist", "plist\n")
    box.put(".cua/host/config.json", "{}\n")
    box.put(".cua/host/bin/cua-spacesd", "bin\n")
    box.put(".cua/config.toml", "default.on = 'local'\n")
    box.put(".cua/credentials.json", "{}\n")
    box.put(".cua/cache/blob", "blob\n")
    box.put(".cua/telemetry/install_channel", "install_script\n")
    box.put(".cua/volume/cache/block", "cached\n")
    box.put(".cua/volume/data/notes.txt", "my notes\n")
    box.put(".cua/sandboxes/studio/disk.img", "disk\n")
    box.put(".cua/vmm/state", "vm\n")
    box.put("Library/Application Support/com.trycua.spaces.macos/settings.json", "{}\n")
    box.put("Library/Caches/com.trycua.spaces.macos/c", "cache\n")
    box.put("Library/Preferences/com.trycua.spaces.macos.plist", "prefs\n")
    box.keychain_add("run.cua.ai|cua-cli", "run.cua.ai|cua-cli.device-key", "run.cua.ai|cua-cli.agent-keys",
                     "Cua Keyvault|vault-1", "Cua Keyvault Generation|vault-1", "Other App|me")


class UninstallMacTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def box(self, **kw):
        return Sandbox(self.tmp.name, "Darwin", **kw)

    def test_dry_run_prints_the_plan_and_changes_nothing(self):
        for shell in shells():
            with self.subTest(shell=shell):
                box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin", shell=shell)
                installed_mac(box)
                before = sorted(str(p) for p in box.home.rglob("*"))
                zshrc = (box.home / ".zshrc").read_text()
                result = box.run("--dry-run", "--all", "--delete-spaces")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("[dry-run] remove", result.stdout)
                self.assertIn("cua host remove --force --uninstalling", result.stdout)
                self.assertIn("[dry-run] bash lume-uninstall.sh --force --purge", result.stdout)
                # The agent entries are listed one by one, by the command the real run uses with --dry-run.
                self.assertIn("[dry-run] cua agents remove --agents all --include-cua-driver --dry-run:", result.stdout)
                self.assertIn("[dry-run]   would remove MCP server cua: ~/.claude.json", result.stdout)
                self.assertIn("[dry-run]   would remove skill cua-spaces: ~/.claude/skills/cua-spaces", result.stdout)
                self.assertEqual(before, sorted(str(p) for p in box.home.rglob("*")))
                self.assertEqual(zshrc, (box.home / ".zshrc").read_text())
                self.assertEqual(len(box.keychain_items()), 6)
                log = "\n".join(box.call_log())
                # The timeout watchdog polls with one-second sleeps, so nothing is left parked.
                self.assertEqual(sorted({l for l in log.splitlines() if l.startswith("sleep:")} - {"sleep: 1"}), [])
                for destructive in ("delete-generic-password", "bootout", "daemon stop", "host remove"):
                    self.assertNotIn(destructive, log)
                # `agents remove` runs only to read its help and to preview with --dry-run.
                agent_calls = [l for l in log.splitlines() if "agents remove" in l]
                self.assertTrue(agent_calls)
                for call in agent_calls:
                    self.assertTrue(call.endswith("--help") or call.endswith("--dry-run"), call)

    def test_default_removes_programs_and_settings_and_keeps_spaces_data(self):
        for shell in shells():
            with self.subTest(shell=shell):
                box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin", shell=shell)
                installed_mac(box)
                result = box.run("--yes", "--prefix", str(box.home))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                # The app, the CLI, the host service, settings and caches are gone.
                for gone in (
                    "Applications/Cua Spaces.app", ".local/bin/cua",
                    "Library/LaunchAgents/com.trycua.spacesd.host.plist", ".cua/host", ".cua/config.toml",
                    ".cua/credentials.json", ".cua/cache", ".cua/telemetry", ".cua/volume/cache",
                    "Library/Application Support/com.trycua.spaces.macos", "Library/Caches/com.trycua.spaces.macos",
                    "Library/Preferences/com.trycua.spaces.macos.plist",
                ):
                    self.assertFalse(box.exists(gone), gone)
                # Spaces, their disks and the local Cua Volume files stay.
                self.assertEqual((box.home / ".cua/volume/data/notes.txt").read_text(), "my notes\n")
                self.assertTrue(box.exists(".cua/sandboxes/studio/disk.img"))
                self.assertTrue(box.exists(".cua/vmm/state"))
                self.assertIn("kept in", result.stdout)
                # The PATH block goes; the rest of the profile is untouched.
                self.assertEqual((box.home / ".zshrc").read_text(), "alias a=b\nexport KEEP=1\n")
                # Sign-in and device key leave the Keychain; Keyvault and other apps stay.
                self.assertEqual(box.keychain_items(), ["Cua Keyvault|vault-1", "Cua Keyvault Generation|vault-1", "Other App|me"])
                # The right steps, in a safe order: the app, hosting, agents, daemon, sign-out.
                steps = [
                    "host remove --force --uninstalling", "agents remove --agents all --yes",
                    "daemon stop", "auth logout",
                ]
                indexes = [box.index(step) for step in steps]
                self.assertTrue(all(i >= 0 for i in indexes), box.call_log())
                self.assertEqual(indexes, sorted(indexes))
                self.assertGreaterEqual(box.index("launchctl: bootout"), 0)
                # Without --all, Cua Driver's skill and MCP entries stay, and the plan says so.
                self.assertFalse([c for c in box.call_log() if "--include-cua-driver" in c])
                self.assertIn("Cua Driver's skill and MCP server in your agents", result.stdout)

    def test_a_dry_run_still_lists_the_rows_when_one_agents_config_cannot_be_read(self):
        box = self.box()
        installed_mac(box)
        result = box.run("--dry-run", env={"FAKE_CUA_PLAN_FAILS": "1"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[dry-run]   would remove MCP server cua: ~/.claude.json", result.stdout)
        self.assertIn("[dry-run]   would remove skill cua-spaces: ~/.claude/skills/cua-spaces", result.stdout)
        self.assertIn("[dry-run]   FAILED MCP server cua: ~/.codex/config.toml", result.stdout)
        self.assertIn("reported a problem (see above), so the list may be incomplete", result.stderr)

    def test_a_cua_too_old_to_leave_cua_driver_alone_skips_the_agent_step_and_still_succeeds(self):
        """An older `cua agents remove` also strips the `cua-driver` skill and MCP server and
        has no --dry-run: the uninstaller does not run it, says what stays in the agents and how
        to remove it, removes everything else and exits 0. The script is published on merge,
        before the cua release that adds the flag, so this must not look like a failure."""
        box = self.box()
        installed_mac(box)
        box.put(".cua/agent-setup.json", "{}\n")
        result = box.run("--yes", env={"FAKE_CUA_OLD_AGENTS": "1"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(box.exists(".cua/agent-setup.json"))
        self.assertIn("older than the version that removes only Cua Spaces' entries", result.stdout)
        self.assertIn("agent step is skipped", result.stdout)
        self.assertIn("install.sh | sh -s -- --cli-only --yes", result.stdout)
        self.assertIn("run: cua agents remove", result.stdout)
        # A note, not a warning, and the run says it is done.
        self.assertNotIn("older than the version", result.stderr)
        self.assertNotIn("need your attention", result.stdout + result.stderr)
        self.assertIn("cua-uninstall: done", result.stdout)
        log = box.call_log()
        self.assertEqual([c for c in log if "agents remove" in c and not c.endswith("--help")], [])
        # Everything else goes: hosting, sign-out, the CLI and the app; the record of what cua
        # added to the agents stays for a later `cua agents remove` (it is not in the disposable list).
        self.assertGreaterEqual(box.index("host remove --force --uninstalling"), 0)
        self.assertGreaterEqual(box.index("auth logout"), 0)
        self.assertFalse(box.exists(".local/bin/cua"))
        self.assertFalse(box.exists("Applications/Cua Spaces.app"))
        # --delete-spaces deletes that record too: the note says to remove the entries by hand.
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        installed_mac(box)
        result = box.run("--yes", "--delete-spaces", env={"FAKE_CUA_OLD_AGENTS": "1"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("remove them by hand", result.stdout)
        # A dry run says so and lists the rest of the plan.
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        installed_mac(box)
        result = box.run("--dry-run", env={"FAKE_CUA_OLD_AGENTS": "1"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[dry-run] cua agents remove --agents all: skipped, this cua is older than", result.stdout)
        self.assertIn("cua host remove --force --uninstalling", result.stdout)

    @staticmethod
    def app_id_defaults(box, app_id="com.trycua.spaces.macos"):
        """`defaults read <app>/Contents/Info CFBundleIdentifier` answers `app_id`."""
        box.put("Applications/Cua Spaces.app/Contents/Info.plist", "plist\n")
        write_executable(box.bin / "defaults", f"#!/bin/sh\nprintf 'defaults: %s\\n' \"$*\" >>\"$FAKE_CALLS\"\n"
                         f"case \"$*\" in *CFBundleIdentifier*) echo {app_id} ;; esac\nexit 0\n")

    def test_keep_permissions_leaves_them_alone(self):
        box = self.box()
        installed_mac(box)
        self.app_id_defaults(box)
        result = box.run("--yes", "--keep-permissions", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(box.index("tccutil"), -1)
        self.assertFalse(box.exists("Applications/Cua Spaces.app"))
        dry = box.run("--dry-run", "--keep-permissions")
        self.assertNotIn("tccutil", dry.stdout)

    def test_permissions_are_reset_before_the_app_is_removed(self):
        box = self.box()
        installed_mac(box)
        self.app_id_defaults(box)
        # The fake tccutil, like the real one, fails once the app is gone.
        write_executable(box.bin / "tccutil",
                         "#!/bin/sh\nprintf 'tccutil: %s\\n' \"$*\" >>\"$FAKE_CALLS\"\n"
                         f"[ -d {shlex.quote(str(box.home / 'Applications/Cua Spaces.app'))} ] || exit 1\n")
        result = box.run("--yes", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertGreaterEqual(box.index("tccutil: reset All com.trycua.spaces.macos"), 0)
        self.assertNotIn("could not reset the permissions", result.stderr)
        self.assertFalse(box.exists("Applications/Cua Spaces.app"))

    def test_another_apps_bundle_id_is_never_reset(self):
        box = self.box()
        installed_mac(box)
        self.app_id_defaults(box, "com.trycua.driver")
        result = box.run("--yes", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(box.index("tccutil"), -1)

    def test_a_login_item_that_stays_is_reported(self):
        box = self.box()
        installed_mac(box)
        box.put("Applications/Cua Spaces.app/Contents/Library/LaunchAgents/com.trycua.spaces.helper.plist", "plist\n")
        write_executable(box.home / "Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac",
                         "#!/bin/sh\nprintf 'app: %s\\n' \"$*\" >>\"$FAKE_CALLS\"\n"
                         "case \"$2\" in unregister) exit 1 ;; status) echo '{\"status\":\"enabled\"}' ;; esac\n")
        result = box.run("--yes", "--prefix", str(box.home))
        self.assertIn("could not unregister the Cua Spaces login item", result.stderr)
        self.assertIn("still registered", result.stdout)
        # Tried twice before giving up.
        self.assertEqual(len([c for c in box.call_log() if c == "app: --service-helper unregister"]), 2)

    def test_the_app_helper_goes_and_its_permissions_are_reset_first(self):
        box = self.box()
        installed_mac(box)
        self.app_id_defaults(box)
        # Cua Spaces 0.10+: the host service is the app's login item.
        box.put("Applications/Cua Spaces.app/Contents/Library/LaunchAgents/com.trycua.spaces.helper.plist", "plist\n")
        write_executable(box.home / "Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac",
                         "#!/bin/sh\nprintf 'app: %s\\n' \"$*\" >>\"$FAKE_CALLS\"\n")
        box.put(".cua/helper/service.json", "{}\n")
        dry = box.run("--dry-run")
        self.assertEqual(dry.returncode, 0, dry.stdout + dry.stderr)
        self.assertIn("--service-helper unregister", dry.stdout)
        self.assertIn("[dry-run] tccutil reset All com.trycua.spaces.macos", dry.stdout)
        self.assertEqual(box.index("tccutil"), -1)
        self.assertTrue(box.exists(".cua/helper/service.json"))
        result = box.run("--yes", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        # Unregistered by the app before the app goes, then stopped.
        self.assertGreaterEqual(box.index("app: --service-helper unregister"), 0)
        self.assertGreaterEqual(box.index("launchctl: bootout gui/1000/com.trycua.spaces.helper"), 0)
        # Permissions of the app's own id only, reset while the app is installed.
        self.assertGreaterEqual(box.index("tccutil: reset All com.trycua.spaces.macos"), 0)
        self.assertEqual([c for c in box.call_log() if c.startswith("tccutil")],
                         ["tccutil: reset All com.trycua.spaces.macos"])
        self.assertIn("minus button", result.stdout)
        for gone in (".cua/helper", "Applications/Cua Spaces.app",
                     "Library/LaunchAgents/com.trycua.spacesd.host.plist", ".cua/host/bin/cua-spacesd"):
            self.assertFalse(box.exists(gone), gone)

    def test_keep_data_keeps_the_cua_home_but_still_signs_out(self):
        box = self.box()
        installed_mac(box)
        result = box.run("--yes", "--keep-data", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for kept in (".cua/config.toml", ".cua/cache/blob", ".cua/volume/cache/block", ".cua/sandboxes/studio/disk.img",
                     "Library/Application Support/com.trycua.spaces.macos/settings.json"):
            self.assertTrue(box.exists(kept), kept)
        for gone in ("Applications/Cua Spaces.app", ".local/bin/cua", ".cua/credentials.json",
                     "Library/LaunchAgents/com.trycua.spacesd.host.plist"):
            self.assertFalse(box.exists(gone), gone)
        # Only the session item goes; the device key and agent keys stay.
        self.assertIn("run.cua.ai|cua-cli.device-key", box.keychain_items())
        self.assertNotIn("run.cua.ai|cua-cli", box.keychain_items())
        self.assertGreaterEqual(box.index("auth logout"), 0)

    def test_running_spaces_are_listed_and_stopped_but_not_deleted(self):
        box = self.box()
        installed_mac(box)
        box.spaces.write_text("ID            STATUS   LOCATION  KIND       RUNTIME  EXPIRES\n"
                              "local:studio  ready    local     container  gvisor   -\n"
                              "local:old     stopped  local     vm         qemu     -\n")
        result = box.run("--yes", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("local:studio", result.stdout)
        self.assertGreaterEqual(box.index("spaces stop local:studio"), 0)
        self.assertEqual(box.index("spaces stop local:old"), -1)
        self.assertEqual(box.index("sandbox rm"), -1)
        self.assertLess(box.index("spaces stop local:studio"), box.index("daemon stop"))
        self.assertTrue(box.exists(".cua/sandboxes/studio/disk.img"))

    def test_delete_spaces_stops_then_deletes_everything_including_the_keyvault(self):
        box = self.box()
        installed_mac(box)
        box.spaces.write_text("ID            STATUS   LOCATION  KIND       RUNTIME  EXPIRES\n"
                              "local:studio  ready    local     container  gvisor   -\n"
                              "local:old     stopped  local     vm         qemu     -\n")
        result = box.run("--yes", "--delete-spaces", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("DELETES the Spaces", result.stdout)
        self.assertLess(box.index("spaces stop local:studio"), box.index("sandbox rm local:studio --force"))
        self.assertGreaterEqual(box.index("sandbox rm local:old --force"), 0)
        self.assertFalse(box.exists(".cua"))
        self.assertEqual(box.keychain_items(), ["Other App|me"])

    def test_a_running_app_is_asked_to_quit_before_anything_else(self):
        box = self.box()
        installed_mac(box)
        running = box.root / "app-running"
        running.write_text("")
        app = box.home / "Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac"
        child = subprocess.Popen(["sleep", "60"])
        self.addCleanup(child.wait)
        self.addCleanup(child.kill)
        write_executable(box.bin / "lsof", f'#!/bin/sh\n[ -f {shlex.quote(str(running))} ] && '
                         f'printf "%s\\n" p{child.pid} ftxt {shlex.quote("n" + str(app))}\n')
        write_executable(box.bin / "osascript", f'#!/bin/sh\nprintf "osascript: %s\\n" "$*" >>"$FAKE_CALLS"\nrm -f {shlex.quote(str(running))}\n')
        result = box.run("--yes", "--prefix", str(box.home))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        quit_at = box.index('osascript: -e tell application id "com.trycua.spaces.macos" to quit')
        self.assertGreaterEqual(quit_at, 0, box.call_log())
        self.assertLess(quit_at, box.index("daemon stop"))
        self.assertIsNone(child.poll(), "an app that quit when asked needs no signal")

    def test_nothing_is_deleted_without_asking_when_there_is_no_terminal(self):
        box = self.box()
        installed_mac(box)
        before = sorted(str(p) for p in box.home.rglob("*"))
        result = box.run("--prefix", str(box.home))
        self.assertEqual(result.returncode, 1)
        self.assertIn("rerun with --yes", result.stderr)
        self.assertEqual(before, sorted(str(p) for p in box.home.rglob("*")))

    def test_idempotent_and_safe_when_nothing_or_only_a_part_is_installed(self):
        box = self.box()
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("nothing to remove", result.stdout)
        # Only the CLI is there.
        box.cli()
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(box.exists(".local/bin/cua"))
        again = box.run("--yes")
        self.assertEqual(again.returncode, 0)
        self.assertIn("nothing to remove", again.stdout)

    def test_a_cua_that_is_not_the_cua_cli_is_left_alone(self):
        box = self.box()
        box.put(".local/bin/cua", "#!/usr/bin/env python3\nprint('cua 0.9')\n", 0o755)
        box.put(".cua/config.toml", "x\n")
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(box.exists(".local/bin/cua"))
        self.assertFalse(box.exists(".cua/config.toml"))

    def test_standalone_cua_v1_is_preserved_and_not_invoked_for_teardown(self):
        for ver in ("1.0.0-preview.1", "1.0.0"):
            with self.subTest(version=ver):
                box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
                v1_calls = box.root / "v1-calls.log"
                v1_calls.write_text("")
                v1_body = (
                    "#!/bin/sh\n"
                    f'printf "%s\\n" "$*" >>{shlex.quote(str(v1_calls))}\n'
                    f'if [ "${{1:-}}" = --version ]; then echo "cua {ver}"; exit 0; fi\n'
                    "exit 0\n"
                )
                # Replace the default 0.x fake on PATH with standalone cua >= 1.0 as well.
                write_executable(box.bin / "cua", v1_body)
                cua_path = box.put(".local/bin/cua", v1_body, 0o755)
                box.put(".cua/config.toml", "x\n")
                box.put(".cua/host/config.json", "{}\n")
                result = box.run("--yes")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertTrue(cua_path.exists())
                self.assertEqual(cua_path.read_text(), v1_body)
                self.assertFalse(box.exists(".cua/config.toml"))
                self.assertFalse(box.exists(".cua/host"))
                # Only --version probing is permitted; no Spaces teardown commands run.
                invoked = [line for line in v1_calls.read_text().splitlines() if line]
                self.assertTrue(all(line == "--version" for line in invoked), invoked)

    def test_standalone_cua_v1_is_preserved_while_cua_spaces_is_used_and_removed(self):
        box = self.box()
        v1_calls = box.root / "v1-calls.log"
        v1_calls.write_text("")
        v1_body = (
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >>{shlex.quote(str(v1_calls))}\n'
            'if [ "${1:-}" = --version ]; then echo "cua 1.0.0-preview.1"; exit 0; fi\n'
            "exit 0\n"
        )
        write_executable(box.bin / "cua", v1_body)
        cua_path = box.put(".local/bin/cua", v1_body, 0o755)
        spaces_path = box.put(".local/bin/cua-spaces", FAKE_CUA, 0o755)
        box.put(".cua/host/config.json", "{}\n")
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(cua_path.exists())
        self.assertEqual(cua_path.read_text(), v1_body)
        self.assertFalse(spaces_path.exists())
        self.assertGreaterEqual(box.index("host remove --force --uninstalling"), 0, box.call_log())
        invoked = [line for line in v1_calls.read_text().splitlines() if line]
        self.assertTrue(all(line == "--version" for line in invoked), invoked)

    def test_cua_symlink_to_cua_spaces_is_removed_even_when_dangling(self):
        # Live relative symlink `cua -> cua-spaces`.
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        spaces = box.put(".local/bin/cua-spaces", FAKE_CUA, 0o755)
        link = box.home / ".local/bin/cua"
        link.symlink_to("cua-spaces")
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(link.is_symlink())
        self.assertFalse(spaces.exists())

        # Dangling relative symlink `cua -> cua-spaces` with nothing else installed.
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        (box.home / ".local/bin").mkdir(parents=True)
        dangling = box.home / ".local/bin/cua"
        dangling.symlink_to("cua-spaces")
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(dangling.is_symlink())

    def test_the_path_line_stays_while_cua_driver_lives_in_the_same_folder(self):
        box = self.box()
        box.cli()
        box.put(".local/bin/cua-driver", "driver\n", 0o755)
        box.put(".zshrc", PATH_BLOCK.format(home=box.home))
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("# Added by the cua installer", (box.home / ".zshrc").read_text())
        self.assertIn("Cua Driver is separate", result.stdout)

    def test_the_path_line_stays_for_cua_driver_in_a_folder_with_a_space(self):
        with sandbox() as box:
            installed_mac(box)
            prefix = box.home / "my tools"
            box.cli("my tools/bin/cua")
            box.put("my tools/bin/cua-driver", "#!/bin/sh\n", 0o755)
            line = f'export PATH="{prefix}/bin:$PATH"\n'
            box.put(".zshrc", "\n# Added by the cua installer\n" + line)
            result = box.run("--yes", "--prefix", str(prefix))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(line, (box.home / ".zshrc").read_text())

    def test_an_escaped_path_line_is_removed_and_matched_to_its_folder(self):
        for shared in (False, True):
            with self.subTest(shared=shared), sandbox() as box:
                installed_mac(box)
                prefix = box.home / 'a$b`c"d\\e'
                box.cli(f"{prefix.name}/bin/cua")
                if shared:
                    box.put(f"{prefix.name}/bin/cua-driver", "#!/bin/sh\n", 0o755)
                line = f'export PATH="{box.home}/a\\$b\\`c\\"d\\\\e/bin:$PATH"\n'
                box.put(".zshrc", "alias a=b\n\n# Added by the cua installer\n" + line)
                result = box.run("--yes", "--prefix", str(prefix))
                self.assertEqual(result.returncode, 0, result.stderr)
                text = (box.home / ".zshrc").read_text()
                self.assertEqual(line in text, shared)
                self.assertIn("alias a=b\n", text)

    def test_the_programs_installed_next_to_the_cli_go_with_it(self):
        helpers = ("cua-vz", "cua-netgw", "cua-microvm-init", "cua-spacesd-linux-aarch64", "cua-spacesd-linux-x86_64")
        with sandbox() as box:
            installed_mac(box)
            for name in helpers:
                box.put(f".local/bin/{name}", "bin\n", 0o755)
            box.put(".local/bin/cua-other", "mine\n", 0o755)
            result = box.run("--dry-run")
            for name in helpers:
                self.assertIn(f"[dry-run] remove {box.home}/.local/bin/{name}\n", result.stdout)
                self.assertTrue(box.exists(f".local/bin/{name}"))
            result = box.run("--yes")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual([p.name for p in (box.home / ".local/bin").iterdir()], ["cua-other"])

    def test_the_programs_next_to_a_cua_that_stays_are_kept(self):
        with sandbox() as box:
            installed_mac(box)
            box.cli(".local/bin/cua-spaces")
            box.put(".local/bin/cua", "#!/bin/sh\necho 'cua 1.2.0'\n", 0o755)
            box.put(".local/bin/cua-netgw", "bin\n", 0o755)
            for args in (["--dry-run"], ["--yes"]):
                result = box.run(*args)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn("cua-netgw", result.stdout)
            self.assertFalse(box.exists(".local/bin/cua-spaces"))
            self.assertTrue(box.exists(".local/bin/cua-netgw"))

    def test_a_closed_terminal_leaves_no_temp_folder(self):
        for shell in shells():
            with self.subTest(shell=shell), sandbox() as box:
                installed_mac(box)
                pid = box.root / "pid"
                # Hangs up the uninstaller while it looks at the mounts.
                write_executable(
                    box.bin / "mount",
                    f'#!/bin/sh\nwhile [ ! -s "{pid}" ]; do sleep 0.1; done\nkill -HUP "$(cat "{pid}")"\n',
                )
                p = subprocess.Popen([shell, str(SCRIPT), "--yes"], env=box.env, cwd=str(box.root),
                                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                (box.root / "pid.new").write_text(str(p.pid))
                (box.root / "pid.new").rename(pid)
                self.assertEqual(p.wait(60), 130)
                self.assertEqual(list((box.root / "tmp").iterdir()), [])

    def test_no_modify_path_never_edits_the_profile(self):
        box = self.box()
        box.cli()
        box.put(".zshrc", PATH_BLOCK.format(home=box.home))
        before = (box.home / ".zshrc").read_text()
        result = box.run("--yes", "--no-modify-path")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((box.home / ".zshrc").read_text(), before)

    def test_a_volume_that_cannot_be_unmounted_keeps_every_file(self):
        box = self.box()
        installed_mac(box)
        mounts = box.root / "mounts.txt"
        mounts.write_text(f"localhost:/ on {box.home}/Cua Volume (nfs, nodev, nosuid)\n")
        result = box.run("--yes", "--delete-spaces", "--prefix", str(box.home), env={"FAKE_MOUNTS": str(mounts)})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("still mounted", result.stderr)
        self.assertTrue(box.exists(".cua/volume/data/notes.txt"))
        self.assertTrue(box.exists(".cua/sandboxes/studio/disk.img"))

    def test_a_machine_wide_install_is_removed_too(self):
        box = self.box()
        box.put_sys("Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac", "app\n", 0o755)
        link = box.sys / "usr/local/bin/cua"
        link.parent.mkdir(parents=True)
        link.symlink_to("/Applications/Cua Spaces.app/Contents/MacOS/cua")
        box.put_sys("usr/local/bin/other", "keep\n", 0o755)
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((box.sys / "Applications/Cua Spaces.app").exists())
        self.assertFalse(link.is_symlink())
        self.assertTrue((box.sys / "usr/local/bin/other").exists())

    def test_an_app_with_another_bundle_id_is_left_alone(self):
        box = self.box()
        app = box.put_sys("Applications/Cua Spaces.app/Contents/Info.plist", "plist\n").parent.parent
        write_executable(box.bin / "defaults", "#!/bin/sh\necho com.example.other\n")
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(app.exists())

    def test_the_contradicting_flags_are_refused(self):
        result = self.box().run("--keep-data", "--delete-spaces", "--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("contradict", result.stderr)

    def test_unknown_options_and_help(self):
        box = self.box()
        self.assertEqual(box.run("--nope").returncode, 1)
        helped = box.run("--help")
        self.assertEqual(helped.returncode, 0)
        for flag in ("--keep-data", "--delete-spaces", "--all", "--dry-run", "--yes", "--prefix"):
            self.assertIn(flag, helped.stdout)

    def test_a_home_that_is_the_users_home_is_never_deleted(self):
        box = self.box()
        box.put("Documents/keep.txt", "mine\n")
        box.put("sandboxes/a/disk", "disk\n")
        result = box.run("--yes", "--delete-spaces", env={"CUA_HOME": str(box.home)})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(box.exists("Documents/keep.txt"))
        self.assertIn("not touching", result.stderr)

    def test_a_custom_cua_home_without_cua_files_is_left_alone(self):
        box = self.box()
        box.put("elsewhere/notes.txt", "mine\n")
        box.put(".cua/config.toml", "x\n")
        result = box.run("--yes", "--delete-spaces", env={"CUA_HOME": str(box.home / "elsewhere")})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(box.exists("elsewhere/notes.txt"))
        self.assertIn("no Cua files", result.stderr)

    MINE = ("bin/tool", "config/app.conf", "cache/x", "skills/mine/SKILL.md", "telemetry/x")

    def test_a_folder_cua_does_not_own_keeps_its_files_without_delete_spaces(self):
        box = self.box()
        box.cli()
        for name in self.MINE + ("credentials.json.bak",):
            box.put(f"work/{name}", "mine\n")
        result = box.run("--yes", env={"CUA_HOME": str(box.home / "work")})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("no Cua files", result.stderr)
        for name in self.MINE:
            self.assertTrue(box.exists(f"work/{name}"), name)

    def test_the_users_home_as_cua_home_keeps_its_files(self):
        # Even with Cua files among them: bin and config may be the user's.
        box = self.box()
        box.cli()
        for name in self.MINE + ("spaces.json", "credentials.json"):
            box.put(name, "mine\n")
        result = box.run("--yes", env={"CUA_HOME": str(box.home)})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("not touching", result.stderr)
        for name in self.MINE + ("credentials.json",):
            self.assertTrue(box.exists(name), name)

    def test_a_custom_cua_home_with_cua_files_is_cleaned(self):
        box = self.box()
        box.cli()
        for name in ("config.toml", "credentials.json", "bin/x", "sandboxes/a/disk"):
            box.put(f"elsewhere/{name}")
        result = box.run("--yes", env={"CUA_HOME": str(box.home / "elsewhere")})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for name in ("config.toml", "credentials.json", "bin"):
            self.assertFalse(box.exists(f"elsewhere/{name}"), name)
        self.assertTrue(box.exists("elsewhere/sandboxes/a/disk"))


class OtherToolsTest(unittest.TestCase):
    """--all runs the Cua Driver and Lume uninstallers (served here, not cua.ai)."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        served = Path(self.tmp.name) / "served"
        (served / "driver").mkdir(parents=True)
        (served / "lume").mkdir(parents=True)
        self.log = Path(self.tmp.name) / "tools.log"
        for name in ("driver", "lume"):
            (served / name / "uninstall.sh").write_text(f'#!/bin/bash\necho "{name} $*" >>{shlex.quote(str(self.log))}\n')

        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *a, **k):
                super().__init__(*a, directory=str(served), **k)

            def log_message(self, *a):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.shutdown)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"

    def env(self):
        return {
            "CUA_UNINSTALL_DRIVER_URL": f"{self.base}/driver/uninstall.sh",
            "CUA_UNINSTALL_LUME_URL": f"{self.base}/lume/uninstall.sh",
        }

    def test_all_runs_both_uninstallers_and_keeps_lume_vms_by_default(self):
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        box.cli()
        result = box.run("--yes", "--all", env=self.env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), ["driver ", "lume --force"])

    def test_all_also_removes_cua_drivers_agent_entries_and_without_all_they_stay(self):
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        box.cli()
        result = box.run("--yes", "--all", env=self.env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertGreaterEqual(box.index("agents remove --agents all --include-cua-driver --yes"), 0, box.call_log())
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        box.cli()
        result = box.run("--yes", env=self.env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertGreaterEqual(box.index("agents remove --agents all --yes"), 0, box.call_log())
        self.assertEqual([c for c in box.call_log() if "--include-cua-driver" in c], [])

    def test_all_with_delete_spaces_purges_lume(self):
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        box.cli()
        result = box.run("--yes", "--all", "--delete-spaces", env=self.env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), ["driver ", "lume --force --purge"])

    def test_all_never_revokes_the_driver_macos_permissions(self):
        """The driver uninstaller keeps Accessibility and Screen Recording unless
        asked with --reset-permissions; --all must never ask (18 Oct 2026: an
        uninstall wiped the permissions of a Mac that was meant to keep them)."""
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin")
        box.cli()
        result = box.run("--yes", "--all", "--delete-spaces", env=self.env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.log.read_text().splitlines()[0], "driver ")
        self.assertEqual([call for call in box.call_log() if call.startswith("tccutil")], [])
        for name in ("uninstall.sh", "uninstall.ps1"):
            script = (Path(__file__).resolve().parent.parent / name).read_text()
            self.assertNotIn("reset-permissions", script, name)
            # Only the Cua Spaces app's own id is ever reset, never the driver's.
            for line in script.splitlines():
                if "tccutil" in line and "has tccutil" not in line and not line.lstrip().startswith("#"):
                    self.assertTrue("$app_id" in line or "spaces.macos" in line, line)

    def test_on_linux_lume_is_skipped_and_the_driver_runs_even_with_nothing_else_installed(self):
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Linux")
        result = box.run("--yes", "--all", env=self.env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), ["driver "])

    def test_a_plain_http_uninstaller_url_is_refused(self):
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Linux")
        result = box.run("--yes", "--all", env={"CUA_UNINSTALL_DRIVER_URL": "http://example.com/uninstall.sh"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("non-HTTPS", result.stderr)
        self.assertFalse(self.log.exists())


class ProcessStopTest(unittest.TestCase):
    """Only processes that run an installed program are stopped. The processes
    here are real; the others name Cua's folders in their command line."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def spawn(self, *command, **kw):
        child = subprocess.Popen([str(c) for c in command], stdout=subprocess.PIPE, **kw)
        # Reaped as it exits, as launchd or init would: a zombie still answers `kill -0`.
        reaper = threading.Thread(target=child.wait, daemon=True)
        reaper.start()

        def stop():
            with contextlib.suppress(ProcessLookupError):
                child.kill()
            reaper.join(10)
            child.stdout.close()

        self.addCleanup(stop)
        return child, reaper

    def bystander(self, *arguments):
        code = "import time; print('up', flush=True); time.sleep(120)"
        child, _ = self.spawn(sys.executable, "-c", code, *arguments)
        child.stdout.readline()
        return child

    def program(self, path):
        """A real program at PATH that runs until it is stopped. Compiled, because
        macOS kills a copy of a system program as soon as it starts."""
        path.parent.mkdir(parents=True, exist_ok=True)
        path.unlink(missing_ok=True)
        subprocess.run(["cc", "-x", "c", "-", "-o", str(path)], check=True, text=True,
                       input="#include <unistd.h>\nint main(void) { sleep(120); return 0; }\n")
        return path

    def assert_stopped(self, spawned, message):
        spawned[1].join(10)
        self.assertFalse(spawned[1].is_alive(), message)

    def finish(self, box, result, bystanders):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for child in bystanders:
            self.assertIsNone(child.poll(), f"stopped an unrelated process: {child.args}")
        self.assertEqual(box.index("pkill"), -1)
        self.assertEqual(box.index("killall"), -1)

    def keep_host_folder(self, box):
        # `cua host remove` that could not finish: the driver and its folder are still there.
        write_executable(box.home / ".local/bin/cua", FAKE_CUA.replace(' rm -rf "${CUA_HOME:-$HOME/.cua}/host" ;;', " exit 1 ;;"))
        shutil.copy(box.home / ".local/bin/cua", box.bin / "cua")

    @unittest.skipUnless(sys.platform == "darwin" and shutil.which("cc"), "real lsof and ps on macOS, and a C compiler")
    def test_macos_stops_the_installed_programs_and_nothing_that_mentions_them(self):
        for shell in shells():
            with self.subTest(shell=shell):
                box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Darwin", shell=shell)
                installed_mac(box)
                self.keep_host_folder(box)
                for tool, real in (("lsof", "/usr/sbin/lsof"), ("ps", "/bin/ps")):
                    (box.bin / tool).unlink()
                    (box.bin / tool).symlink_to(real)
                # The app does not answer a request to quit; without osascript there is none to wait for.
                (box.bin / "osascript").unlink()
                driver = self.program(box.home / ".cua/host/bin/cua-spacesd")
                app = self.program(box.home / "Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac")
                elsewhere = self.program(box.root / "elsewhere/Cua Spaces.app/Contents/MacOS/CuaSpacesMac")
                running = [self.spawn(driver), self.spawn(app)]
                bystanders = [
                    self.bystander(str(driver.parent) + "/", str(driver)),
                    self.bystander(str(app)),
                    # Calls itself by the program's path.
                    self.spawn(app, "120", executable="/bin/sleep")[0],
                    self.spawn(elsewhere)[0],
                ]
                time.sleep(0.5)
                for child in [spawned[0] for spawned in running] + bystanders:
                    self.assertIsNone(child.poll(), f"not running before the uninstall: {child.args}")
                result = box.run("--yes", "--prefix", str(box.home))
                self.finish(box, result, bystanders)
                self.assert_stopped(running[0], "the host driver still runs")
                self.assert_stopped(running[1], "the app still runs")

    def linux_box(self, shell="/bin/sh"):
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Linux", shell=shell)
        box.cli()
        self.keep_host_folder(box)
        box.put(".cua/host/config.json", "{}\n")
        return box

    def proc(self, box, pid, exe, environ="", started=4242):
        """What Linux shows of a process: its program, start time and environment."""
        entry = box.sys / "proc" / str(pid)
        entry.mkdir()
        (entry / "exe").symlink_to(exe)
        (entry / "stat").write_text(f"{pid} (a (b) c) S 1 " + "0 " * 17 + f"{started} 0 0\n")
        (entry / "environ").write_text(environ)

    def test_linux_stops_the_installed_programs_and_nothing_that_mentions_them(self):
        for shell in shells():
            with self.subTest(shell=shell):
                box = self.linux_box(shell)
                driver = box.put(".cua/host/bin/cua-spacesd", "driver\n", 0o755)
                appimage = box.home / ".local/bin/cua-spaces-app"
                appimage.write_bytes(b"\x7fELF\x02\x01\x01\x00AI\x02rest")
                deb = box.put_sys("opt/Cua Spaces/cua-spaces", "app\n", 0o755)
                running = []
                for exe, environ in (
                    (driver, ""),
                    (str(driver) + " (deleted)", ""),
                    (deb, ""),
                    ("/tmp/.mount_CuaXyz/cua-spaces", f"A=b\0APPIMAGE={appimage}\0C=d\0"),
                ):
                    running.append((exe, self.spawn("sleep", "120")))
                    self.proc(box, running[-1][1][0].pid, exe, environ)
                bystanders = []
                for exe, environ in (
                    ("/usr/bin/vim", f"APPIMAGE={appimage}\0"),
                    (str(driver) + "-notes", ""),
                    ("/tmp/.mount_Other/cua-spaces", "APPIMAGE=/opt/other/cua-spaces-app\0"),
                    ("/tmp/.mount_Other/cua-spaces", ""),
                ):
                    bystanders.append(self.bystander(str(driver.parent) + "/", str(deb)))
                    self.proc(box, bystanders[-1].pid, exe, environ)
                result = box.run("--yes")
                self.finish(box, result, bystanders)
                for exe, spawned in running:
                    self.assert_stopped(spawned, f"{exe} still runs")

    def test_processes_that_cannot_be_identified_are_left_alone(self):
        box = self.linux_box()
        driver = box.put(".cua/host/bin/cua-spacesd", "driver\n", 0o755)
        child = self.bystander(str(driver))
        (box.sys / "proc").rmdir()
        result = box.run("--yes")
        self.finish(box, result, [child])
        self.assertIn("cannot tell whether a program in", result.stderr)

    def test_a_signal_needs_the_same_process_and_never_goes_to_a_group(self):
        """signal_processes on its own, with a `kill` that only records."""
        box = self.linux_box()
        program = box.put("program", "x\n", 0o755)
        for pid in (1, 4000000):
            self.proc(box, pid, program)
        functions = SCRIPT.read_text().removesuffix('main "$@"\n')
        self.assertNotEqual(functions, SCRIPT.read_text())
        script = box.root / "functions.sh"
        script.write_text(functions + "\n".join((
            'kill() { printf "%s\\n" "$*" >>"$FAKE_CALLS"; }',
            "detect_platform",
            f"signal_processes TERM '{chr(10).join(f'{line}|{program}' for line in ('1|4242', '0|4242', '-1|4242', '|4242', 'x|4242', '4000000|1', '4000000|'))}'",
            f"signal_processes TERM '4000000|4242|{program}-other'",
            f"signal_processes TERM '4000000|4242|{program}'",
        )) + "\n")
        result = subprocess.run([box.shell, str(script)], env=box.env, text=True, capture_output=True, check=False)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(box.call_log(), ["-s TERM 4000000"])


class UninstallLinuxTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def installed(self, box):
        box.cli()
        box.put(".local/bin/cua-spaces", FAKE_CUA, 0o755)
        box.put(".local/bin/cua-spaces-app", "appimage\n", 0o755)
        box.put(".local/share/applications/cua-spaces.desktop", "[Desktop Entry]\nName=Cua Spaces\nExec=cua-spaces-app\n")
        box.put(".config/autostart/cua-spaces.desktop", "[Desktop Entry]\nName=Cua Spaces\nExec=cua-spaces-app --hidden\n")
        box.put(".config/autostart/other.desktop", "[Desktop Entry]\nName=Other\nExec=other\n")
        box.put(".config/systemd/user/cua-spacesd-host.service", "[Unit]\n")
        box.put(".config/Cua Spaces/settings.json", "{}\n")
        box.put(".local/share/cua-spaces/daemon/1/cua", "daemon\n", 0o755)
        box.put(".bashrc", PATH_BLOCK.format(home=box.home))
        box.put(".cua/host/config.json", "{}\n")
        box.put(".cua/credentials.json", "{}\n")
        box.put(".cua/sandboxes/a/disk", "disk\n")

    def test_removes_the_appimage_autostart_service_and_state(self):
        for shell in shells():
            with self.subTest(shell=shell):
                box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Linux", shell=shell)
                self.installed(box)
                result = box.run("--yes", "--prefix", str(box.home / "nowhere"))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                for gone in (".local/bin/cua", ".local/bin/cua-spaces", ".local/bin/cua-spaces-app",
                             ".local/share/applications/cua-spaces.desktop",
                             ".config/autostart/cua-spaces.desktop", ".config/systemd/user/cua-spacesd-host.service",
                             ".config/Cua Spaces", ".local/share/cua-spaces", ".cua/host", ".cua/credentials.json"):
                    self.assertFalse(box.exists(gone), gone)
                self.assertTrue(box.exists(".config/autostart/other.desktop"))
                self.assertTrue(box.exists(".cua/sandboxes/a/disk"))
                self.assertEqual((box.home / ".bashrc").read_text(), "")
                self.assertGreaterEqual(box.index("systemctl: --user disable --now cua-spacesd-host"), 0)
                self.assertGreaterEqual(box.index("host remove --force --uninstalling"), 0)

    def test_removes_legacy_appimage_at_cua_spaces(self):
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Linux")
        legacy = box.home / ".local/bin/cua-spaces"
        legacy.parent.mkdir(parents=True, exist_ok=True)
        legacy.write_bytes(b"\x7fELF\x02\x01\x01\x00AI\x02payload")
        legacy.chmod(0o755)
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Cua Spaces app:", result.stdout)
        self.assertNotIn("cua CLI:", result.stdout)
        self.assertFalse(legacy.exists())

    def test_unrelated_cua_spaces_is_not_executed_by_app_check_or_deleted(self):
        # Executable unrelated script: is_linux_app_bin must neither execute nor
        # match it, and uninstall.sh must leave it untouched without running teardown.
        box = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Linux")
        marker = box.root / "executed.marker"
        calls = box.root / "unrelated.calls"
        script_body = (
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >>{shlex.quote(str(calls))}\n'
            f'if [ "${{1:-}}" != --version ]; then : >{shlex.quote(str(marker))}; fi\n'
            'echo "unrelated-tool 2.0"\n'
        )
        unrelated = box.put(".local/bin/cua-spaces", script_body, 0o755)
        # Verify is_linux_app_bin directly does not invoke the script at all.
        helper = box.root / "check_app_bin.sh"
        src = SCRIPT.read_text(encoding="utf-8")
        lines = src.splitlines()
        extracted = []
        for fn in ("has()", "is_appimage()", "is_linux_app_bin()"):
            start = next(i for i, line in enumerate(lines) if line.startswith(fn))
            if "}" in lines[start]:
                extracted.append(lines[start])
                continue
            end = next(i for i in range(start + 1, len(lines)) if lines[i] == "}")
            extracted.extend(lines[start:end + 1])
        helper.write_text("\n".join(extracted) + "\n", encoding="utf-8")
        probe = subprocess.run(
            ["/bin/sh", "-c", f'. {shlex.quote(str(helper))}; is_linux_app_bin {shlex.quote(str(unrelated))}'],
            env=box.env, text=True, capture_output=True, check=False,
        )
        self.assertNotEqual(probe.returncode, 0)
        self.assertFalse(calls.exists(), "is_linux_app_bin must not execute cua-spaces")

        box.put(".cua/config.toml", "x\n")
        result = box.run("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(unrelated.exists())
        self.assertEqual(unrelated.read_text(), script_body)
        self.assertFalse(marker.exists())
        self.assertNotIn("Cua Spaces app:", result.stdout)
        self.assertFalse(box.exists(".cua/config.toml"))

        # Broken symlink and non-executable file at ~/.local/bin/cua-spaces are
        # neither executed nor deleted.
        for kind in ("broken_symlink", "non_executable"):
            with self.subTest(kind=kind):
                box2 = Sandbox(tempfile.mkdtemp(dir=self.tmp.name), "Linux")
                target = box2.home / ".local/bin/cua-spaces"
                target.parent.mkdir(parents=True, exist_ok=True)
                if kind == "broken_symlink":
                    target.symlink_to("/nonexistent/unrelated-tool")
                else:
                    target.write_text("#!/bin/sh\nexit 0\n")
                    target.chmod(0o644)
                box2.put(".cua/config.toml", "x\n")
                res = box2.run("--yes")
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertTrue(box2.exists(".local/bin/cua-spaces"))
                self.assertNotIn("Cua Spaces app:", res.stdout)

    def test_the_deb_is_removed_with_apt_as_root(self):
        box = Sandbox(self.tmp.name, "Linux")
        write_executable(box.bin / "dpkg-query", "#!/bin/sh\nprintf 'install ok installed'\n")
        result = box.run("--yes", env={"FAKE_UID": "0"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertGreaterEqual(box.index("apt-get: remove -y cua-spaces"), 0)

    def test_the_deb_without_privileges_says_what_to_run(self):
        box = Sandbox(self.tmp.name, "Linux")
        write_executable(box.bin / "dpkg-query", "#!/bin/sh\nprintf 'install ok installed'\n")
        write_executable(box.bin / "sudo", "#!/bin/sh\nexit 1\n")
        result = box.run("--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("sudo apt-get remove cua-spaces", result.stderr)


if __name__ == "__main__":
    unittest.main()
