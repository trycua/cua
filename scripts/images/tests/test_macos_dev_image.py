"""Recipe lint and drift guards for the macOS Space with developer tools (the
xcode tier of libs/images/macos): its pins and claims agree, every script
parses, the tier is published like the others, and what carries Xcode says
whose software it is and where it may run."""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
MACOS = os.path.join(ROOT, "libs", "images", "macos")
CATALOG = os.path.join(ROOT, "libs", "images", "sandbox-images.json")
WORKFLOW = os.path.join(ROOT, ".github", "workflows", "cd-image-macos.yml")
SCRIPTS = [
    "build.sh",
    "derive-local.sh",
    "release-tier.sh",
    "push.sh",
    "tiers.sh",
    "files/tier-xcode.sh",
    "files/tier-full.sh",
    "files/fetch.sh",
    "files/xcode-source.sh",
    "annotate.sh",
    "dev-image-gate.sh",
    "files/dev-image-gate-guest.sh",
    "files/sanitize-guest.sh",
]
# The xcode tier's tools: image.json claim -> versions.env key.
XCODE_TOOLS = {
    "xcodebuild": "XCODE_VERSION",
    "sccache": "SCCACHE_VERSION",
    "xcodegen": "XCODEGEN_VERSION",
    "pod": "COCOAPODS_VERSION",
}
MACOS_REPO = "ghcr.io/trycua/" + "macos"  # not a catalog ref: a repository


def versions() -> dict[str, str]:
    env = {}
    for line in open(os.path.join(MACOS, "versions.env")).read().splitlines():
        if line and not line.startswith("#") and "=" in line:
            k, v = line.split("=", 1)
            env[k] = v.strip('"')
    return env


def run(args, **kw):
    return subprocess.run(args, capture_output=True, text=True, **kw)


class Recipe(unittest.TestCase):
    def test_scripts_parse(self):
        for s in SCRIPTS:
            r = run(["bash", "-n", os.path.join(MACOS, s)])
            self.assertEqual(r.returncode, 0, f"{s}: {r.stderr}")

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck not installed")
    def test_new_scripts_pass_shellcheck(self):
        for s in ["derive-local.sh", "files/tier-xcode.sh", "files/fetch.sh", "files/xcode-source.sh", "files/sanitize-guest.sh"]:
            r = run(["shellcheck", "-x", "-S", "warning", os.path.join(MACOS, s)])
            self.assertEqual(r.returncode, 0, f"{s}: {r.stdout}")

    def test_pins_are_complete_and_checksummed(self):
        env = versions()
        for name in ("SCCACHE", "XCODEGEN"):
            self.assertIn(f"{name}_VERSION", env)
            self.assertTrue(env[f"{name}_URL"].startswith("https://"), name)
            self.assertIn(env[f"{name}_VERSION"], env[f"{name}_URL"], name)
            self.assertRegex(env[f"{name}_SHA256"], r"^[0-9a-f]{64}$", name)
        self.assertRegex(env["COCOAPODS_VERSION"], r"^\d+\.\d+\.\d+$")
        self.assertTrue(env["RUST_IOS_TARGETS"].split())
        for t in env["RUST_IOS_TARGETS"].split():
            self.assertTrue(t.endswith("-ios") or t.endswith("-ios-sim"), t)

    def test_xcode_claims_name_the_pinned_versions(self):
        env = versions()
        claims = json.load(open(os.path.join(MACOS, "image.json")))["tiers"]["xcode"]["claims"]
        for tool, key in XCODE_TOOLS.items():
            expect = claims["tools"][tool]["expect"]
            version = env[key]
            self.assertTrue(
                re.search(expect, version) or re.escape(version) in expect,
                f"{tool}: {expect!r} does not name {key}={version}",
            )
        self.assertEqual(claims["simulator_runtimes"], ["iOS " + env["XCODE_IOS_RUNTIME"]])

    def test_lume_wrapper_never_calls_itself(self):
        # A `lume` shell function defaulting to the program named lume would
        # recurse until bash crashes: the default must be a resolved path.
        for s in ("derive-local.sh", "dev-image-gate.sh"):
            text = open(os.path.join(MACOS, s)).read()
            self.assertIn("type -P lume", text, s)
            self.assertNotIn("command lume", text, s)


class Published(unittest.TestCase):
    def test_ci_needs_no_apple_credentials(self):
        # The pinned Xcode comes from the runner (an installed Xcode.app or a
        # cached .xip), never from a download with an Apple ID.
        for secret in ("XCODES_USERNAME", "XCODES_PASSWORD", "APPLE_ID", "xcodes download", "xcodes install"):
            for name in ("build.sh", "files/tier-xcode.sh", "derive-local.sh", "files/xcode-source.sh"):
                self.assertNotIn(secret, open(os.path.join(MACOS, name)).read(), (secret, name))
        self.assertNotIn("XCODES_", open(WORKFLOW).read())

    def test_the_tier_says_it_is_apple_software_for_apple_hardware(self):
        image = json.load(open(os.path.join(MACOS, "image.json")))
        desc = image["tiers"]["xcode"]["description"]
        self.assertIn("Apple software", desc)
        self.assertIn("Apple-branded hardware", desc)
        annotate = open(os.path.join(MACOS, "annotate.sh")).read()
        self.assertIn("ai.cua.image.notice", annotate)
        self.assertIn("Apple-branded hardware", annotate)

    def test_tag_safety_lets_the_xcode_tier_float(self):
        tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, tmp, True)
        crane = os.path.join(tmp, "crane")
        with open(crane, "w") as f:
            f.write("#!/bin/sh\necho 'MANIFEST_UNKNOWN' >&2\nexit 1\n")
        os.chmod(crane, 0o755)
        guard = os.path.join(ROOT, "scripts", "images", "check-tag-safety.sh")
        r = run([guard, f"{MACOS_REPO}:26-xcode-20261101-abcdef1"], env=dict(os.environ, CRANE=crane))
        self.assertEqual(r.returncode, 0, r.stderr)


@unittest.skipUnless(sys.platform == "darwin", "derive-local.sh reads Xcode bundles (macOS)")
class DeriveLocal(unittest.TestCase):
    script = os.path.join(MACOS, "derive-local.sh")

    def fake_xcode(self, tmp: str) -> str:
        app = os.path.join(tmp, "Xcode.app", "Contents")
        os.makedirs(app)
        with open(os.path.join(app, "Info.plist"), "w") as f:
            f.write('<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>'
                    "<key>CFBundleShortVersionString</key><string>26.6</string>"
                    "<key>LSMinimumSystemVersion</key><string>26.2</string></dict></plist>")
        return os.path.dirname(app)

    def test_needs_a_base_vm(self):
        r = run([self.script])
        self.assertEqual(r.returncode, 2)
        self.assertIn("--base-vm", r.stderr)

    def test_refuses_early_when_the_disk_is_short(self):
        tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, tmp, True)
        env = dict(os.environ, CUA_DEV_IMAGE_FLOOR_GB="100000000", CUA_LUME_STORAGE=os.path.join(tmp, "lume"))
        r = run([self.script, "--base-vm", "x", "--xcode", self.fake_xcode(tmp), "--out", os.path.join(tmp, "out")], env=env)
        self.assertEqual(r.returncode, 4, r.stderr)
        self.assertIn("Make room", r.stderr)
        self.assertIn("Not enough free disk", r.stderr)
        self.assertEqual(os.listdir(os.path.join(tmp, "out")), [], "nothing is staged before the disk check")

    def test_says_what_is_needed_when_there_is_no_xcode(self):
        if (shutil.which("xcode-select") and "Xcode" in run(["xcode-select", "-p"]).stdout) or any(
            n.startswith("Xcode") for n in os.listdir("/Applications")
        ):
            self.skipTest("this Mac has an Xcode")
        env = dict(os.environ, HOME=tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, env["HOME"], True)
        r = run([self.script, "--base-vm", "x"], env=env)
        self.assertEqual(r.returncode, 3, r.stderr)
        self.assertIn("App Store", r.stderr)
        self.assertIn("developer.apple.com", r.stderr)


# A lume whose VMs are files ($LUME_STATE/vms/NAME holds the status). It logs
# each call, and FAKE_* make a step go wrong.
FAKE_LUME = r"""#!/bin/bash
echo "$*" >>"$LUME_STATE/calls"
sub="$1"; shift
args=()
while [ $# -gt 0 ]; do
    case "$1" in
        --format|--memory|-t|--display|--shared-dir|--log-file) shift 2 ;;
        --*) shift ;;
        *) args+=("$1"); shift ;;
    esac
done
vm="$LUME_STATE/vms/${args[0]}"
case "$sub" in
    clone)
        [ -z "${FAKE_CLONE_WAIT:-}" ] || { : >"$LUME_STATE/cloning"; /bin/sleep "$FAKE_CLONE_WAIT"; }
        [ -z "${FAKE_TAKEN_MEANWHILE:-}" ] || echo running >"$LUME_STATE/vms/${args[1]}"
        [ ! -e "$LUME_STATE/vms/${args[1]}" ] || { echo "Directory already exists" >&2; exit 1; }
        echo stopped >"$LUME_STATE/vms/${args[1]}" ;;
    get)
        [ -e "$vm" ] || { echo "Virtual machine not found" >&2; exit 1; }
        echo "{\"name\": \"${args[0]}\", \"status\": \"$(cat "$vm")\", \"memorySize\": 4294967296, \"diskSize\": {\"allocated\": 1, \"total\": 2}}" ;;
    run)
        echo running >"$vm"
        /bin/sleep 60 </dev/null >/dev/null 2>&1 &
        echo $! >"$LUME_STATE/run-pid"
        echo "Started '${args[0]}' in the background (PID $!)."
        echo "Log: x" ;;
    ssh)
        case "${args[1]}" in
            "echo up") echo up ;;
            sw_vers*) echo 26.5 ;;
            *tier-xcode.sh*) exit "${FAKE_TIER_EXIT:-0}" ;;
            *shutdown*) [ -n "${FAKE_NO_SHUTDOWN:-}" ] || echo stopped >"$vm" ;;
        esac ;;
    stop)
        [ -z "${FAKE_STOP_DEAD:-}" ] || exit 1
        echo stopped >"$vm"
        exit "${FAKE_STOP_EXIT:-0}" ;;
    delete) rm "$vm" ;;
esac
"""


@unittest.skipUnless(sys.platform == "darwin", "derive-local.sh reads Xcode bundles (macOS)")
class DeriveLocalBuild(unittest.TestCase):
    """A whole build with a fake lume: what it makes, and what it leaves alone."""

    fake_xcode = DeriveLocal.fake_xcode

    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.out, self.state = os.path.join(self.tmp, "out"), os.path.join(self.tmp, "state")
        os.makedirs(os.path.join(self.state, "vms"))
        bin_dir = os.path.join(self.tmp, "bin")
        os.makedirs(bin_dir)
        env = versions()
        for name, body in {
            "lume": FAKE_LUME,
            "sleep": "#!/bin/sh\n",
            "curl": '#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\necho x >"$2"\n',
            "shasum": f"#!/bin/sh\ncase \"$3\" in *sccache*) echo {env['SCCACHE_SHA256']} ;; "
            f"*) echo {env['XCODEGEN_SHA256']} ;; esac\n",
        }.items():
            with open(os.path.join(bin_dir, name), "w") as f:
                f.write(body)
            os.chmod(os.path.join(bin_dir, name), 0o755)
        self.lume_bin = os.path.join(bin_dir, "lume")
        # Unique, as the script before looked for it in every process here.
        self.vm = f"cua-e2e-derive-{os.path.basename(self.tmp)}"
        self.set_vm("base", "stopped")
        self.args = [DeriveLocal.script, "--base-vm", "base", "--name", self.vm,
                     "--xcode", self.fake_xcode(self.tmp), "--out", self.out]
        self.env = {
            "PATH": f"{bin_dir}:/usr/bin:/bin:/usr/sbin:/sbin", "HOME": self.tmp,
            "LUME_STATE": self.state, "CUA_DEV_IMAGE_FLOOR_GB": "0", "CUA_DEV_IMAGE_EXTRA_GB": "0",
        }

    def set_vm(self, name: str, status: str):
        with open(os.path.join(self.state, "vms", name), "w") as f:
            f.write(status + "\n")

    def vms(self) -> list[str]:
        return sorted(os.listdir(os.path.join(self.state, "vms")))

    def calls(self) -> str:
        with open(os.path.join(self.state, "calls")) as f:
            return f.read()

    def derive(self, **env):
        return run(self.args, env={**self.env, **env}, timeout=60)

    def assert_nothing_staged(self):
        self.assertEqual([n for n in os.listdir(self.out) if n.startswith(("run.", "setup"))], [])

    def assert_run_ended(self):
        pid = open(os.path.join(self.state, "run-pid")).read().strip()
        for _ in range(50):
            if run(["ps", "-o", "stat=", "-p", pid]).stdout.strip()[:1] in ("", "Z"):
                return
            time.sleep(0.1)
        self.fail("the `lume run` this build started is still there")

    def test_a_build_keeps_its_vm(self):
        r = self.derive()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.vms(), ["base", self.vm])
        self.assertIn(f"set --memory 4096MB {self.vm}", self.calls())
        self.assert_nothing_staged()

    def test_a_taken_name_is_refused_before_anything_is_staged(self):
        self.set_vm(self.vm, "running")
        r = self.derive()
        self.assertEqual(self.vms(), ["base", self.vm], "the VM that was there is gone")
        self.assertEqual(r.returncode, 2, r.stderr)
        self.assertIn("already exists", r.stderr)
        self.assertNotRegex(self.calls(), r"(?m)^(clone|stop|delete)")

    def test_a_clone_that_fails_leaves_the_vm_of_that_name_alone(self):
        # Somebody makes the VM after the check.
        r = self.derive(FAKE_TAKEN_MEANWHILE="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(self.vms(), ["base", self.vm], "the VM that was there is gone")
        self.assertNotRegex(self.calls(), r"(?m)^(stop|delete)")
        self.assert_nothing_staged()

    def test_a_failed_build_removes_what_it_made(self):
        r = self.derive(FAKE_TIER_EXIT="7")
        self.assertEqual(r.returncode, 7, r.stderr)
        self.assertEqual(self.vms(), ["base"])
        self.assert_nothing_staged()

    def test_only_its_own_lume_run_is_ended(self):
        # Another VM whose name starts with this one's, while lume cannot stop
        # anything (no `lume serve`).
        other = subprocess.Popen(
            ["bash", "-c", "read -r _", "lume run --display none " + self.vm + "-2"], stdin=subprocess.PIPE
        )
        self.addCleanup(other.wait)
        self.addCleanup(other.stdin.close)
        r = self.derive(FAKE_TIER_EXIT="7", FAKE_STOP_DEAD="1")
        self.assertEqual(r.returncode, 7, r.stderr)
        self.assertIsNone(other.poll(), "the process of another VM was killed")
        self.assert_run_ended()

    def test_a_signal_during_the_clone_leaves_no_vm(self):
        p = subprocess.Popen(self.args, env={**self.env, "FAKE_CLONE_WAIT": "1"},
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        cloning = os.path.join(self.state, "cloning")
        for _ in range(300):
            if os.path.exists(cloning):
                break
            time.sleep(0.05)
        p.send_signal(signal.SIGTERM)
        self.assertNotEqual(p.wait(timeout=30), 0)
        time.sleep(1.5)  # a clone nobody waited for would be done by now
        self.assertEqual(self.vms(), ["base"])
        self.assert_nothing_staged()

    def test_a_stop_error_at_the_end_does_not_throw_the_build_away(self):
        r = self.derive(FAKE_NO_SHUTDOWN="1", FAKE_STOP_EXIT="1")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.vms(), ["base", self.vm])

    def test_two_builds_do_not_share_their_staging(self):
        theirs = os.path.join(self.out, "setup", "xcode")
        os.makedirs(theirs)
        r = self.derive()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue(os.path.isdir(theirs), "the files of another build are gone")

    def test_an_option_without_its_value_is_a_usage_error(self):
        r = run([DeriveLocal.script, "--base-vm"])
        self.assertEqual(r.returncode, 2, r.stderr)
        self.assertIn("--base-vm needs a value", r.stderr)


class Sanitize(unittest.TestCase):
    """sanitize-guest.sh with the guest's paths moved into a temp directory,
    and a cua-spacesd LaunchAgent that writes its token again (KeepAlive)
    whenever the script runs `security`, for as long as it is loaded."""

    def sanitize(self, bootout_works: bool):
        tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, tmp, True)
        for d in ("bin", "home/.cua/spacesd", "home/Library/Keychains", "tmp", "etc", "var"):
            os.makedirs(os.path.join(tmp, d))
        text = open(os.path.join(MACOS, "files", "sanitize-guest.sh")).read()
        text = re.sub(r"(?<![\w}])/(tmp|etc|var)/", lambda m: f"{tmp}/{m[1]}/", text)
        script = os.path.join(tmp, "sanitize-guest.sh")
        with open(script, "w") as f:
            f.write(text)
        self.loaded, self.token = os.path.join(tmp, "loaded"), os.path.join(tmp, "home/.cua/spacesd/token")
        for p in (self.loaded, self.token):
            open(p, "w").close()
        bootout = f"rm -f '{self.loaded}'" if bootout_works else "exit 5"
        for name, body in {
            # sudo -S -p '' CMD...: only launchctl matters here.
            "sudo": 'shift 3; [ "$1" != launchctl ] || exec "$@"',
            "launchctl": f"case \"$1\" in bootout) {bootout} ;; print) [ -e '{self.loaded}' ] ;; esac",
            "security": f"[ ! -e '{self.loaded}' ] || echo secret >'{self.token}'",
            "sleep": ":",
        }.items():
            path = os.path.join(tmp, "bin", name)
            with open(path, "w") as f:
                f.write(f"#!/bin/bash\n{body}\n")
            os.chmod(path, 0o755)
        return run(["bash", script], timeout=60, env={
            "PATH": f"{tmp}/bin:/usr/bin:/bin:/usr/sbin:/sbin", "HOME": os.path.join(tmp, "home")})

    def test_the_agent_cannot_write_the_token_again(self):
        r = self.sanitize(bootout_works=True)
        self.assertFalse(os.path.exists(self.loaded), "cua-spacesd still runs when the image is taken")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse(os.path.exists(self.token))
        self.assertIn("sanitized", r.stdout)

    def test_an_agent_that_stays_fails_the_build(self):
        r = self.sanitize(bootout_works=False)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("com.trycua.spacesd is still loaded", r.stderr)
        self.assertNotIn("sanitized", r.stdout)


class CuaVmmRecipeCopies(unittest.TestCase):
    """cua-vmm embeds committed copies of the recipe (so the Rust build reads
    only libs/cua); they must equal libs/images/macos."""

    COPIES = {
        "derive-local.sh": "macos-derive-local.sh",
        "versions.env": "macos-versions.env",
        "files/tier-xcode.sh": "macos-tier-xcode.sh",
        "files/fetch.sh": "macos-fetch.sh",
        "files/xcode-source.sh": "macos-xcode-source.sh",
    }

    def test_the_copies_match_the_recipe(self):
        recipe = os.path.join(ROOT, "libs", "cua", "crates", "cua-vmm", "recipe")
        for source, name in self.COPIES.items():
            with open(os.path.join(MACOS, source), "rb") as a, open(os.path.join(recipe, name), "rb") as b:
                self.assertEqual(
                    a.read(), b.read(), f"{name} is behind {source}: run scripts/images/sync-cua-vmm-recipe.sh"
                )

if __name__ == "__main__":
    unittest.main()
