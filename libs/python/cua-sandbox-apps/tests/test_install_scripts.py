"""The install scripts of the catalog run for real, with stubs for the programs they call."""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import pytest
from cua_sandbox_apps import schema

APPS = Path(schema.__file__).parent / "apps"

pytestmark = pytest.mark.skipif(
    os.name != "posix" or not shutil.which("bash"), reason="runs the POSIX install scripts"
)


class Host:
    """A ``PATH`` where every program is a stub that succeeds, unless told otherwise."""

    def __init__(self, root: Path):
        self.root, self.bin = root, root / "bin"
        self.bin.mkdir()
        (root / "home").mkdir()
        for tool in ("bash", "sed", "cut", "tail", "head", "grep", "mkdir", "od", "tr", "cat"):
            (self.bin / tool).symlink_to(shutil.which(tool))
        self.stub(
            "sudo", 'while [ "${1#-}" != "$1" ] || [ "${1#*=}" != "$1" ]; do shift; done\n"$@"'
        )
        for name in ("apt-get", "chmod", "curl", "git", "gpg", "npm", "install", "rm", "tee"):
            self.stub(name)
        for name in ("bundle", "docker", "dpkg", "gem", "ln", "mv", "systemctl", "which"):
            self.stub(name)

    def stub(self, name: str, body: str = "") -> None:
        log = f'echo "{name} $*" >>"{self.root}/calls"'
        path = self.bin / name
        path.write_text(f"#!/bin/bash\n{log}\n{body}\n")
        path.chmod(0o755)

    def run(self, script: str) -> subprocess.CompletedProcess:
        text = (APPS / script).read_text(encoding="utf-8")
        # What the script would take from the real system.
        text = text.replace("/opt/", f"{self.root}/opt/").replace("/etc/os-release", "/dev/null")
        return subprocess.run(
            ["bash", "-c", text],
            capture_output=True,
            text=True,
            cwd=self.root,
            env={"PATH": str(self.bin), "HOME": str(self.root / "home")},
        )

    def calls(self) -> str:
        return (self.root / "calls").read_text()


@pytest.fixture
def host(tmp_path):
    return Host(tmp_path)


def test_raneto_installs_node_when_there_is_none(host):
    host.run("raneto/linux/install.sh")
    assert "apt-get install -y nodejs" in host.calls()


def test_raneto_keeps_a_recent_node(host):
    host.stub("node", "echo v20.1.0")
    assert host.run("raneto/linux/install.sh").returncode == 0
    assert "apt-get" not in host.calls()


def test_the_session_secret_of_raneto_cannot_be_guessed(host):
    (host.root / "home/raneto").mkdir()
    host.stub("npm", 'echo "secret=$SESSION_SECRET"')
    host.stub("date", "echo 1700000000")
    secrets = {host.run("raneto/linux/launch.sh").stdout.split("secret=")[1] for _ in range(2)}
    assert len(secrets) == 2 and all(len(secret.strip()) == 64 for secret in secrets)


def test_a_failed_wazuh_install_is_not_a_success(host):
    assert host.run("wazuh/linux/install.sh").returncode == 0
    host.stub("apt-get", '[[ "$*" != *wazuh-agent* ]] || exit 100')
    done = host.run("wazuh/linux/install.sh")
    assert done.returncode != 0 and "installation complete" not in done.stdout


def test_wazuh_replaces_its_repository_when_it_is_installed_again(host):
    host.run("wazuh/linux/install.sh")
    assert "tee /etc/apt/sources.list.d/wazuh.list" in host.calls()


def test_a_failed_metasploit_bundle_is_not_a_success(host):
    host.stub("ruby", "echo ruby 3.1.4")
    (host.root / "opt/metasploit-framework/.git").mkdir(parents=True)
    done = host.run("metasploit/linux/install.sh")
    assert done.returncode == 0 and "Ruby 3.1 already installed" in done.stdout, done.stderr
    host.stub("bundle", "echo 'An error occurred while installing pg'; exit 5")
    done = host.run("metasploit/linux/install.sh")
    assert done.returncode != 0 and "installation complete" not in done.stdout


def test_docker_can_be_installed_again(host):
    # Without a terminal gpg does not overwrite a file, unless it is told to.
    host.stub("gpg", '[[ " $* " == *" --yes "* ]] || { echo "File exists" >&2; exit 2; }')
    done = host.run("docker/linux/install.sh")
    assert done.returncode == 0, done.stderr
