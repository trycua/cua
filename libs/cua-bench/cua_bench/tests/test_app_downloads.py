"""App installers and the Dockerfile verify what they download before using it."""

import base64
import hashlib
import os
import re
import shlex
import shutil
import subprocess
import zipfile
from pathlib import Path

import pytest
from cua_bench.apps import _download, godot, unity
from cua_bench.apps.registry import AppRegistry

URL = "https://downloads.test/tool.zip"


class Session:
    """Records commands; ``run`` (optional) executes them."""

    def __init__(self, os_type, run=None, arch=""):
        self.os_type, self.run, self.arch, self.commands = os_type, run, arch, []

    async def run_command(self, command, *, check=True, timeout=None):
        self.commands.append(command)
        if self.run:
            return self.run(command)
        return {"stdout": self.arch, "stderr": "", "return_code": 0, "exit_code": 0}


def script(command):
    """The sh or PowerShell source of an install command."""
    if command.startswith("sh -c "):
        return shlex.split(command)[2]
    return base64.b64decode(command.split()[-1]).decode("utf-16-le")


@pytest.fixture
def machine(tmp_path):
    """Run commands with a private HOME and TMPDIR and a ``curl`` serving one file."""
    if os.name == "nt":
        pytest.skip("needs sh")
    served, home, tmp, tools = (tmp_path / n for n in ("served", "home", "tmp", "bin"))
    for directory in (home, tmp, tools):
        directory.mkdir()
    curl = tools / "curl"
    curl.write_text(
        "#!/bin/sh\n"
        'while [ $# -gt 0 ]; do [ "$1" = -o ] && out="$2"; shift; done\n'
        f'cat {shlex.quote(str(served))} > "$out"\n'
    )
    curl.chmod(0o755)
    env = {"HOME": str(home), "TMPDIR": str(tmp), "PATH": f"{tools}:{os.environ['PATH']}"}

    def run(command):
        done = subprocess.run(["sh", "-c", command], env=env, capture_output=True, text=True)
        # Non-strict sessions report return_code 0 whatever happened.
        return {
            "stdout": done.stdout,
            "stderr": done.stderr,
            "return_code": 0,
            "exit_code": done.returncode,
        }

    run.served, run.home, run.tmp = served, home, tmp
    return run


def test_posix_install_runs_only_verified_files(machine):
    machine.served.write_bytes(b"good")
    good = hashlib.sha256(b"good").hexdigest()
    command = _download.posix_install(URL, good, 'cp "$file" "$HOME/installed"')
    assert machine(command)["exit_code"] == 0
    assert (machine.home / "installed").read_bytes() == b"good"
    assert list(machine.tmp.iterdir()) == []

    (machine.home / "installed").unlink()
    machine.served.write_bytes(b"tampered")
    result = machine(command)
    assert result["exit_code"] == 1
    assert "sha256 mismatch" in result["stderr"]
    assert list(machine.home.iterdir()) == []
    assert list(machine.tmp.iterdir()) == []


@pytest.mark.skipif(not shutil.which("unzip"), reason="needs unzip")
async def test_godot_install_refuses_a_tampered_zip(machine):
    name = "Godot_v9.9-stable_linux.x86_64"
    with zipfile.ZipFile(machine.served, "w") as archive:
        archive.writestr(name, "binary")
    digest = hashlib.sha256(machine.served.read_bytes()).hexdigest()
    session = Session("linux", machine)
    await AppRegistry.install_app(session, "godot", version="9.9", sha256=digest)
    assert os.access(machine.home / "Desktop" / "Godot", os.X_OK)

    (machine.home / "Desktop" / name).unlink()
    session.commands.clear()
    with pytest.raises(RuntimeError, match="sha256 mismatch"):
        await AppRegistry.install_app(session, "godot", version="9.9", sha256="0" * 64)
    assert not (machine.home / "Desktop" / name).exists()
    assert len(session.commands) == 1  # no shortcut either


# Programs as the release archives hold them.
MONO = {
    "linux": "Godot_v9.9-stable_mono_linux_x86_64/Godot_v9.9-stable_mono_linux.x86_64",
    "macos": "Godot_mono.app/Contents/MacOS/Godot",
}


@pytest.mark.skipif(not shutil.which("unzip"), reason="needs unzip")
@pytest.mark.parametrize("os_type", sorted(MONO))
async def test_godot_mono_installs_a_program_that_runs(machine, os_type):
    with zipfile.ZipFile(machine.served, "w") as archive:
        info = zipfile.ZipInfo(MONO[os_type])
        info.external_attr = (0o755 if os_type == "macos" else 0o644) << 16
        archive.writestr(info, "#!/bin/sh\necho mono\n")
    digest = hashlib.sha256(machine.served.read_bytes()).hexdigest()
    session = Session(os_type, machine)
    await AppRegistry.install_app(session, "godot", version="9.9", mono=True, sha256=digest)
    assert "_mono_" in re.search(r"/(Godot_v[\w.-]+\.zip)", script(session.commands[0]))[1]
    program = "Godot" if os_type == "linux" else "Godot.app/Contents/MacOS/Godot"
    assert machine(f"~/Desktop/{program}")["stdout"] == "mono\n"

    await AppRegistry.uninstall_app(session, "godot")
    assert list((machine.home / "Desktop").iterdir()) == []


async def test_godot_mono_on_windows_is_started_from_its_directory():
    session = Session("windows")
    await AppRegistry.install_app(session, "godot", mono=True)
    name = "Godot_v4.2.1-stable_mono_win64"
    source = script(session.commands[-1])
    assert f"Rename-Item \"$desktop\\{name}\\{name}.exe\" 'Godot.exe'" in source
    assert f"Rename-Item \"$desktop\\{name}\" 'Godot'" in source
    await AppRegistry.launch_app(session, "godot")
    desktop = "%USERPROFILE%\\Desktop"
    assert f'if exist "{desktop}\\Godot\\Godot.exe"' in session.commands[-1]


@pytest.mark.parametrize("mono", [False, True])
async def test_godot_on_windows_replaces_an_earlier_install(mono):
    """The names that launch looks for are taken; a rename would fail and start the old one."""
    session = Session("windows")
    await AppRegistry.install_app(session, "godot", mono=mono, with_shortcut=False)
    (command,) = session.commands
    source = script(command)
    for old in ("Godot", "Godot.exe"):
        remove = source.index(f'Remove-Item "$desktop\\{old}"')
        assert source.index("Expand-Archive") < remove < source.index("Rename-Item")


@pytest.mark.skipif(not shutil.which("unzip"), reason="needs unzip")
async def test_godot_without_a_shortcut_can_be_launched(machine, monkeypatch):
    async def no_sleep(seconds):
        return None

    monkeypatch.setattr("asyncio.sleep", no_sleep)
    with zipfile.ZipFile(machine.served, "w") as archive:
        archive.writestr("Godot_v9.9-stable_linux.x86_64", '#!/bin/sh\necho "$@" > ~/started\n')
    digest = hashlib.sha256(machine.served.read_bytes()).hexdigest()
    session = Session("linux", lambda command: machine(f"{command}\nwait"))
    await AppRegistry.install_app(
        session, "godot", version="9.9", sha256=digest, with_shortcut=False
    )
    await AppRegistry.launch_app(session, "godot")
    assert (machine.home / "started").read_text() == "--editor\n"


@pytest.mark.skipif(not shutil.which("unzip"), reason="needs unzip")
async def test_a_second_macos_install_leaves_the_app_as_it_was(machine):
    """`ln -sf app alias` puts a link inside the app once the alias is there."""
    with zipfile.ZipFile(machine.served, "w") as archive:
        archive.writestr("Godot.app/Contents/MacOS/Godot", "binary")
    digest = hashlib.sha256(machine.served.read_bytes()).hexdigest()
    session = Session("macos", machine)
    for _ in range(2):
        await AppRegistry.install_app(session, "godot", version="9.9", sha256=digest)
    desktop = machine.home / "Desktop"
    assert [path.name for path in (desktop / "Godot.app").iterdir()] == ["Contents"]
    assert (desktop / "Godot").is_symlink()

    unity_session = Session("macos")
    await AppRegistry.install_app(unity_session, "unity")
    assert unity_session.commands[-1].startswith("ln -sfn ")


async def test_godot_refuses_an_unpinned_version():
    session = Session("linux")
    with pytest.raises(ValueError, match="no pinned SHA-256"):
        await AppRegistry.install_app(session, "godot", version="4.3")
    with pytest.raises(ValueError, match="invalid Godot version"):
        await AppRegistry.install_app(session, "godot", version="4;id", sha256="0" * 64)
    assert session.commands == []


@pytest.mark.parametrize("mono", [False, True])
@pytest.mark.parametrize("os_type", ["linux", "windows", "macos"])
async def test_godot_default_version_is_pinned(os_type, mono):
    session = Session(os_type)
    await AppRegistry.install_app(session, "godot", mono=mono)
    source = script(session.commands[0])
    name = re.search(r"/(Godot_v4\.2\.1-stable_[\w.]+\.zip)", source)[1]
    assert godot._SHA256[name] in source


@pytest.mark.parametrize(
    ("os_type", "arch", "expected"),
    [
        ("linux", "", (unity._APT_KEY_URL, unity._APT_KEY_SHA256)),
        ("windows", "AMD64", unity._HUB_WINDOWS["x64"]),
        ("windows", "ARM64", unity._HUB_WINDOWS["arm64"]),
        ("macos", "x86_64", unity._HUB_MACOS["x64"]),
        ("macos", "arm64", unity._HUB_MACOS["arm64"]),
    ],
)
async def test_unity_download_is_pinned(os_type, arch, expected):
    session = Session(os_type, arch=arch)
    await AppRegistry.install_app(session, "unity", with_shortcut=False)
    source = script(session.commands[-1])
    assert all(value in source for value in expected)


async def test_unity_install_failure_is_raised():
    failed = {"stdout": "", "stderr": "E: no", "return_code": 0, "exit_code": 100}
    with pytest.raises(RuntimeError, match="Unity Hub install failed: E: no"):
        await AppRegistry.install_app(Session("linux", lambda command: failed), "unity")


def test_windows_install_verifies_before_running():
    source = script(_download.windows_install(URL, "a" * 64, "  RUN-IT"))
    order = [source.index(s) for s in ("Invoke-WebRequest", "Get-FileHash", "throw", "RUN-IT")]
    assert order == sorted(order)
    assert "a" * 64 in source


@pytest.mark.parametrize(
    ("url", "sha256"),
    [(URL, "abc"), ("http://downloads.test/tool.zip", "a" * 64), ("https://x.test/a;b", "a" * 64)],
)
def test_malformed_pins_are_rejected(url, sha256):
    for build in (_download.posix_install, _download.windows_install):
        with pytest.raises(ValueError):
            build(url, sha256, ":")


def test_dockerfile_pipes_no_download_into_a_shell():
    dockerfile = Path(__file__).resolve().parents[2] / "Dockerfile"
    source = dockerfile.read_text().replace("\\\n", " ")
    assert not re.search(r"(curl|wget)[^\n;&]*\|\s*(sudo\s+)?(ba)?sh\b", source)
    assert "npm install" not in source
    assert source.count("curl -f") == source.count("sha256sum -c") == 1
    assert len(re.findall(r"^ARG \w+_SHA256_\w+=[0-9a-f]{64}$", source, re.M)) == 4
