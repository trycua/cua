"""Policy: workflows install apt packages through ./.github/actions/apt-install.

Raw `apt-get install` on a hosted runner hangs for the whole job timeout when
the Ubuntu mirror serves packages slowly, with no message saying why. The
apt-install action caches the .debs, caps each attempt at 5 minutes, retries
3 times and prints why it failed. Use it instead of raw apt-get.

A file may keep raw apt only if it is listed in ALLOWED with the reason. The
count is a ceiling: lowering it is welcome, raising it needs a real reason.
"""

import re
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[3]
APT = re.compile(r"\bapt(?:-get)?\b(?: +(?:-o +\S+|-\S+|\$\w+))* +install\b|\bapt_retry +apt-get\b")

ALLOWED = {
    ".github/workflows/bench-streaming.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/cd-bench-images.yml": (4, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/cd-cua-sdk.yml": (3, "debian:11 containers; own bounded retry with snapshot fallback"),
    ".github/workflows/cd-image-linux.yml": (3, "package name computed in shell ($fw)"),
    ".github/workflows/cd-image-runtime-gvisor.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/cd-image-windows.yml": (2, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/cd-rust-cua-driver.yml": (3, "own bounded retry (apt_retry)"),
    ".github/workflows/cd-swift-lume.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/ci-cua-driver-preflight.yml": (1, "runs inside a container"),
    ".github/workflows/ci-cua-sandbox-doctor.yml": (1, "runs inside a sandbox"),
    ".github/workflows/ci-cua-spaces-desktop-install-smoke.yml": (1, "installs a local .deb"),
    ".github/workflows/ci-distro-compat-cua-driver.yml": (3, "runs inside distro containers"),
    ".github/workflows/ci-hyprland-plugin-kit.yml": (1, "kernel-version package, best effort"),
    ".github/workflows/ci-installers.yml": (2, "runs inside distro containers"),
    ".github/workflows/ci-vm-density.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/e2b-core-nightly.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/e2e-cua-sdk.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/nightly-build.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/nightly-e2b-rollouts.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/nightly-hyprland-plugin-requalify.yml": (1, "kernel-version package, best effort"),
    ".github/workflows/nightly-qemu-fork.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/nightly-qemu-ready.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/nightly-qemu-vmm.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/perf-cua-channel.yml": (1, "step also runs other commands; split the step and use the action (follow-up)"),
    ".github/workflows/release-rollout.yml": (1, "installed only when xmllint is missing"),
    ".github/workflows/space-egress-nightly.yml": (2, "step also runs other commands; split the step and use the action (follow-up)"),
}


def raw_apt_counts():
    counts = {}
    files = list((ROOT / ".github/workflows").glob("*.y*ml"))
    files += (ROOT / ".github/actions").glob("*/action.y*ml")
    for path in files:
        rel = path.relative_to(ROOT).as_posix()
        if rel == ".github/actions/apt-install/action.yml":
            continue
        n = sum(
            1
            for line in path.read_text().splitlines()
            if not line.lstrip().startswith("#") and APT.search(line)
        )
        if n:
            counts[rel] = n
    return counts


class AptPolicy(unittest.TestCase):
    def test_raw_install_with_options_before_the_command(self):
        self.assertRegex("timeout 300s sudo apt-get $apt_opts install -y $packages", APT)
        self.assertRegex("sudo apt-get -o Acquire::Retries=3 -o Acquire::http::Timeout=15 install -y xvfb", APT)
        self.assertNotRegex("sudo apt-get -o Acquire::Retries=3 update", APT)

    def test_desktop_contracts_keep_their_packages_and_platform_guards(self):
        linux = "runner.os == 'Linux'"
        clients = "ci-cua-driver-contract-clients"
        build = (
            "clang pkg-config libdbus-1-dev libpipewire-0.3-dev libspa-0.2-dev "
            "libei-dev libxkbcommon-dev libx11-dev libxi-dev libxtst-dev libxext-dev"
        )
        runtime = "libx11-6 libxi6 libxtst6 libxext6 libwayland-client0 libxkbcommon0"
        bench = (
            "xvfb dbus-x11 at-spi2-core openbox picom python3-gi gir1.2-gtk-3.0 gir1.2-atspi-2.0 "
            "xdotool x11-utils libxss1 ffmpeg lsof libglib2.0-bin python3-pytest"
        )
        for name, job, condition, packages in (
            ("ci-cua-driver-bench", "linux-desktop", None, bench),
            (clients, "mcp-client-discovery", linux, build),
            (clients, "runtime-parity", linux, build),
            (clients, "verify", None, build),
            ("ci-cua-driver-valgrind", "memcheck", None, f"valgrind xvfb xauth dbus-x11 {build}"),
            ("ci-cua-spaces-web", "parity", "matrix.host == 'electron'", "xvfb libnss3 libgbm1 libasound2t64"),
            ("ci-hyprland-plugin", "unit", None, "clang-18 ninja-build python3-venv libxkbcommon-dev xkb-data"),
            ("ci-cua-driver-installer-compat", "install", linux, runtime),
            ("monitor-branded-installers", "canary", linux, runtime),
            ("cd-cua-perception", "input", f"needs.resolve.outputs.publish != 'true' && {linux}", runtime),
            ("cd-cua-perception", "verify", linux, runtime),
        ):
            with self.subTest(workflow=name, job=job):
                workflow = yaml.safe_load((ROOT / f".github/workflows/{name}.yml").read_text())
                steps = workflow["jobs"][job]["steps"]
                install = next(s for s in steps if s.get("uses") == "./.github/actions/apt-install")
                self.assertEqual(install.get("if"), condition)
                self.assertCountEqual(packages.split(), install["with"]["packages"].split())
                checkout = next(s for s in steps if s.get("uses", "").startswith("actions/checkout@"))
                sparse = checkout.get("with", {}).get("sparse-checkout")
                if sparse:
                    self.assertIn(".github/actions/apt-install", sparse.split())

    def test_no_new_raw_apt_install(self):
        counts = raw_apt_counts()
        bad = []
        for rel, n in sorted(counts.items()):
            allowed = ALLOWED.get(rel, (0, ""))[0]
            if n > allowed:
                bad.append(f"{rel}: {n} raw apt install line(s), {allowed} allowed")
        self.assertFalse(
            bad,
            "Use ./.github/actions/apt-install (cached, 5 minute attempts, 3 retries, "
            "clear error) instead of raw apt-get install, or add an ALLOWED entry "
            "with the reason:\n" + "\n".join(bad),
        )

    def test_allowlist_has_no_stale_entries(self):
        counts = raw_apt_counts()
        stale = [r for r, (n, _) in ALLOWED.items() if counts.get(r, 0) < n]
        self.assertFalse(stale, f"lower or remove these ALLOWED entries: {stale}")

    def test_local_apt_action_has_a_checkout_before_it(self):
        """A job that uses a local action must check the repo out first."""
        bad = []
        for path in sorted((ROOT / ".github/workflows").glob("*.y*ml")):
            job = None
            checked_out = False
            in_jobs = False
            for line in path.read_text().splitlines():
                if re.match(r"jobs:\s*$", line):
                    in_jobs = True
                    continue
                if in_jobs and re.match(r"  [\w-]+:\s*$", line):
                    job, checked_out = line.strip().rstrip(":"), False
                    continue
                if re.match(r"\s*-?\s*uses:\s*actions/checkout@", line):
                    checked_out = True
                if (
                    job
                    and not checked_out
                    and re.match(r"\s*-?\s*uses:\s*\./\.github/actions/apt-install\b", line)
                ):
                    bad.append(f"{path.name}: job {job}")
        self.assertFalse(
            bad,
            "Add actions/checkout (sparse-checkout: .github/actions) before "
            "the local apt-install action in:\n" + "\n".join(bad),
        )


if __name__ == "__main__":
    unittest.main()
