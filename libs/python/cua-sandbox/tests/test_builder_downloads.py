"""What the builder downloads inside a guest is pinned, and nothing of it is
unpacked, installed or run before its SHA-256 matched the pin.

The scripts run for real, with only the network, the privileged commands and
the machine's name replaced by stubs.
"""

from __future__ import annotations

import base64
import hashlib
import io
import os
import re
import shlex
import shutil
import subprocess
import tarfile
import zipfile
from pathlib import Path

import pytest
from cua_sandbox.builder import _downloads, build, cache
from cua_sandbox.builder.executor import LayerExecutor
from cua_sandbox.image import Image

posix = pytest.mark.skipif(
    os.name != "posix" or not shutil.which("bash"), reason="runs the POSIX guest scripts"
)

UV_TARGETS = {
    ("Linux", "x86_64"): "x86_64-unknown-linux-musl",
    ("Linux", "aarch64"): "aarch64-unknown-linux-musl",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Darwin", "arm64"): "aarch64-apple-darwin",
}


def _targz(files: dict[str, str]) -> bytes:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as tar:
        for name, text in files.items():
            member = tarfile.TarInfo(name)
            member.size, member.mode = len(text), 0o755
            tar.addfile(member, io.BytesIO(text.encode()))
    return out.getvalue()


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class Guest:
    """A home, a temp directory, and stubs of ``curl``, ``uname`` and more that
    log how they were called."""

    def __init__(self, root: Path, *, system: str = "Linux", machine: str = "x86_64"):
        self.home, self.tmp, self.bin = root / "home", root / "tmp", root / "bin"
        for directory in (self.home, self.tmp, self.bin):
            directory.mkdir()
        self.log = root / "log"
        self.log.touch()
        self.payload = root / "payload"
        self.stub("uname", f'[ "$1" = -s ] && echo {system} || echo {machine}')
        self.stub(
            "curl",
            f'while [ $# -gt 1 ]; do [ "$1" = -o ] && out="$2"; shift; done; '
            f'cp {shlex.quote(str(self.payload))} "$out"',
        )
        # Like the real one, it looks programs up on a path of its own.
        self.stub("sudo", 'export AS_ROOT=1 PATH=/usr/bin:/bin\nexec "$@"')

    def stub(self, name: str, body: str) -> None:
        path = self.bin / name
        log = shlex.quote(str(self.log))
        path.write_text(f'#!/bin/sh\necho "{name} $*" >>{log}\n{body}\n')
        path.chmod(0o755)

    def run(self, script: str, shell: str = "bash", **env) -> subprocess.CompletedProcess:
        return subprocess.run(
            [shell, "-c", script],
            capture_output=True,
            text=True,
            env={
                "PATH": f"{self.bin}:/usr/bin:/bin:/usr/sbin:/sbin",
                "HOME": str(self.home),
                "TMPDIR": str(self.tmp),
                "USER": "cua",
                **env,
            },
        )

    def calls(self, name: str) -> list[str]:
        return [c for c in self.log.read_text().splitlines() if c.split()[0] == name]


# -- the pins ------------------------------------------------------------------


def test_every_download_is_pinned():
    assert set(_downloads.UV_SHA256) == set(UV_TARGETS.values())
    digests = [*_downloads.UV_SHA256.values(), *build.SPACESD_SHA256.values()]
    assert all(re.fullmatch(r"[0-9a-f]{64}", digest) for digest in digests)
    assert len(set(digests)) == len(digests)
    for script in (_downloads.INSTALL_UV_SH, build.SETUP_SPACESD_SH, build.SETUP_SPACESD_PS1):
        assert not re.search(r"__[A-Z0-9_]+__", script), "a placeholder was left in"
        assert not re.search(r"(curl|wget)[^|\n]*\|(?!\|)", script), "a download is piped"
        assert "install.sh" not in script


# -- uv ------------------------------------------------------------------------


async def _uv_command(os_type: str = "linux") -> str:
    commands = []

    class Recorder(LayerExecutor):
        async def run_command(self, command, timeout=None):
            commands.append(command)
            return {"success": True, "return_code": 0}

    await Recorder("http://guest", os_type=os_type).execute_layer(
        {"type": "uv_install", "packages": ["flask", "rich"]}
    )
    (command,) = commands
    return command


#: The Python of a distribution or of Homebrew is "externally managed" (PEP 668).
UV_INSTALL = "uv pip install --system --break-system-packages flask rich"


def _uv_release(target: str, body: str = "") -> bytes:
    uv = f'#!/bin/sh\necho "uv $*" >>"$HOME/uv-calls"\n{body}\n'
    return _targz({f"uv-{target}/uv": uv, f"uv-{target}/uvx": uv})


@posix
@pytest.mark.parametrize("shell", ["bash", "sh", "dash", "zsh"])
@pytest.mark.parametrize("machine", UV_TARGETS, ids="-".join)
async def test_uv_is_installed_from_the_pinned_release(tmp_path, machine, shell):
    if not shutil.which(shell):
        pytest.skip(f"needs {shell}")
    target = UV_TARGETS[machine]
    guest = Guest(tmp_path, system=machine[0], machine=machine[1])
    guest.payload.write_bytes(_uv_release(target))
    command = await _uv_command()
    assert command.count(_downloads.UV_SHA256[target]) == 1
    command = command.replace(_downloads.UV_SHA256[target], _sha256(guest.payload.read_bytes()))

    done = guest.run(command, shell)
    assert done.returncode == 0, done.stderr
    (curl,) = guest.calls("curl")
    assert curl.endswith(
        "https://github.com/astral-sh/uv/releases/download/"
        f"{_downloads.UV_VERSION}/uv-{target}.tar.gz"
    )
    assert (guest.home / "uv-calls").read_text() == f"{UV_INSTALL}\n"
    assert {p.name for p in (guest.home / ".local/bin").iterdir()} == {"uv", "uvx"}
    assert list(guest.tmp.iterdir()) == []

    # The next layer finds it, and downloads nothing.
    assert guest.run(command, shell).returncode == 0
    assert len(guest.calls("curl")) == 1


@posix
async def test_uv_with_another_digest_is_not_unpacked(tmp_path):
    guest = Guest(tmp_path)
    guest.payload.write_bytes(_uv_release("x86_64-unknown-linux-musl"))
    guest.stub("tar", "")
    done = guest.run(await _uv_command())
    assert done.returncode != 0
    assert _downloads.UV_SHA256["x86_64-unknown-linux-musl"] in done.stderr
    assert guest.calls("tar") == []
    assert list(guest.home.iterdir()) == []
    assert list(guest.tmp.iterdir()) == []


@posix
async def test_a_failed_uv_download_installs_nothing(tmp_path):
    guest = Guest(tmp_path)
    guest.stub("curl", "exit 22")
    assert (guest.run(await _uv_command())).returncode != 0
    assert list(guest.home.iterdir()) == []


@posix
@pytest.mark.parametrize("machine", [("Linux", "riscv64"), ("FreeBSD", "x86_64")], ids="-".join)
async def test_uv_is_refused_on_an_unpinned_machine(tmp_path, machine):
    guest = Guest(tmp_path, system=machine[0], machine=machine[1])
    done = guest.run(await _uv_command())
    assert done.returncode != 0
    assert f"no uv is pinned for {machine[0]} {machine[1]}" in done.stderr
    assert guest.calls("curl") == []


@posix
async def test_an_installed_uv_is_used(tmp_path):
    guest = Guest(tmp_path, machine="riscv64")
    guest.stub("uv", "exit 7")
    # The exit code is the one of `uv pip install`.
    assert guest.run(await _uv_command()).returncode == 7
    assert guest.calls("uv") == [UV_INSTALL]
    assert guest.calls("curl") == []


@posix
@pytest.mark.parametrize("installed", [True, False], ids=["uv in the guest", "uv downloaded"])
@pytest.mark.parametrize("os_type", ["linux", "macos"])
async def test_uv_installs_into_the_system_python(tmp_path, os_type, installed):
    """Linux keeps its packages in directories of root. Those of Homebrew belong to
    the user, and would be damaged by files of root."""
    linux = os_type == "linux"
    machine = ("Linux", "x86_64") if linux else ("Darwin", "arm64")
    guest = Guest(tmp_path, system=machine[0], machine=machine[1])
    body = f"""case " $* " in
*" --break-system-packages "*) ;;
*) echo "error: The interpreter is externally managed" >&2; exit 2 ;;
esac
[ "${{AS_ROOT:-0}}" = {int(linux)} ] || {{ echo "error: Permission denied" >&2; exit 2; }}"""
    command = await _uv_command(os_type)
    if installed:
        guest.stub("uv", body)
    else:
        target = UV_TARGETS[machine]
        guest.payload.write_bytes(_uv_release(target, body))
        digest = _sha256(guest.payload.read_bytes())
        command = command.replace(_downloads.UV_SHA256[target], digest)
    done = guest.run(command)
    assert done.returncode == 0, done.stderr


async def test_windows_downloads_no_uv():
    encoded = (await _uv_command("windows")).rpartition(" ")[2]
    script = base64.b64decode(encoded).decode("utf-16-le")
    assert "& 'uv' 'add' " in script and "http" not in script


def test_the_uv_pin_is_part_of_the_cache_key(tmp_path, monkeypatch):
    base = tmp_path / "base.qcow2"
    base.write_text("base")

    def key(image):
        return cache.cache_key(cache.cache_inputs(image, base, disk_format="qcow2", arch="x86_64"))

    images = [
        Image.linux().uv_install("flask"),
        Image.linux().pip_install("flask"),
        Image.windows().uv_install("flask"),
    ]
    before = [key(image) for image in images]
    monkeypatch.setattr(cache, "INSTALL_UV_SH", "another pin")
    # Only a disk that has the downloaded uv on it is built again.
    changed = [key(image) != old for image, old in zip(images, before)]
    assert changed == [True, False, False]


# -- cua-spacesd on Linux ------------------------------------------------------


@pytest.fixture
def spacesd_guest(tmp_path):
    def make(machine: str) -> Guest:
        guest = Guest(tmp_path, machine=machine)
        guest.payload.write_bytes(_targz({"cua-spacesd": "the daemon", "LICENSE": "x"}))
        # Keeps what would be installed, and swallows what is piped to `sudo tee`.
        guest.stub(
            "sudo",
            f'case "$1 $*" in "install "*/cua-spacesd) '
            f'for a; do case "$a" in {shlex.quote(str(guest.tmp))}/*) cp "$a" '
            f"{shlex.quote(str(tmp_path / 'installed'))};; esac; done;; "
            f'"tee "*) cat >/dev/null;; esac',
        )
        return guest

    return make


@posix
@pytest.mark.parametrize("arch", ["x86_64", "aarch64"])
def test_spacesd_is_installed_once_its_digest_matched(spacesd_guest, tmp_path, arch):
    guest = spacesd_guest(arch)
    pin = build.SPACESD_SHA256[f"{arch}-unknown-linux-gnu"]
    assert build.SETUP_SPACESD_SH.count(pin) == 1
    script = build.SETUP_SPACESD_SH.replace(pin, _sha256(guest.payload.read_bytes()))
    done = guest.run(script)
    assert done.returncode == 0, done.stderr
    (curl,) = guest.calls("curl")
    assert curl.endswith(
        f"/cua-spacesd-v{build.SPACESD_VERSION}/cua-spacesd-{arch}-unknown-linux-gnu.tar.gz"
    )
    assert (tmp_path / "installed").read_text() == "the daemon"
    assert guest.calls("sudo")[0].endswith("/cua-spacesd /usr/local/bin/cua-spacesd")
    assert list(guest.tmp.glob("*")) == []


@posix
@pytest.mark.parametrize("arch", ["x86_64", "aarch64"])
def test_spacesd_with_another_digest_changes_nothing(spacesd_guest, arch):
    guest = spacesd_guest(arch)
    guest.stub("tar", "")
    done = guest.run(build.SETUP_SPACESD_SH)
    assert done.returncode != 0
    assert build.SPACESD_SHA256[f"{arch}-unknown-linux-gnu"] in done.stderr
    assert guest.calls("tar") == guest.calls("sudo") == []


@posix
def test_spacesd_is_refused_on_an_unpinned_machine(spacesd_guest):
    guest = spacesd_guest("riscv64")
    done = guest.run(build.SETUP_SPACESD_SH)
    assert done.returncode != 0
    assert "unsupported architecture riscv64" in done.stderr
    assert guest.calls("curl") == guest.calls("sudo") == []


@posix
def test_another_spacesd_version_needs_its_own_digest(spacesd_guest):
    guest = spacesd_guest("x86_64")
    done = guest.run(build.SETUP_SPACESD_SH, CUA_SPACESD_VERSION="9.9.9")
    assert done.returncode != 0
    assert "CUA_SPACESD_SHA256" in done.stderr
    assert guest.calls("curl") == guest.calls("sudo") == []

    digest = _sha256(guest.payload.read_bytes())
    env = {"CUA_SPACESD_VERSION": "9.9.9", "CUA_SPACESD_SHA256": digest}
    done = guest.run(build.SETUP_SPACESD_SH, **env)
    assert done.returncode == 0, done.stderr
    assert "/cua-spacesd-v9.9.9/" in guest.calls("curl")[0]


# -- cua-spacesd on Windows ----------------------------------------------------


def test_the_windows_script_checks_before_it_unpacks():
    script = build.SETUP_SPACESD_PS1
    assert f"$Sha256 = '{build.SPACESD_SHA256['x86_64-pc-windows-msvc']}'" in script
    steps = ["Invoke-WebRequest", "Get-FileHash", "-ne $Sha256", "Expand-Archive", "was not inst"]
    positions = [script.index(step) for step in steps]
    assert positions == sorted(positions)
    assert all(script.count(step) == 1 for step in steps)
    # Nothing is opened or started unless it was installed.
    assert positions[-1] < script.index("netsh ") < script.index("Register-ScheduledTask")


@pytest.mark.skipif(not shutil.which("pwsh"), reason="needs PowerShell")
@pytest.mark.parametrize("case", ["match", "mismatch", "arm64"])
def test_the_windows_script_installs_only_the_pinned_zip(tmp_path, case):
    """The real download part of the script, on a copy of its directories."""
    payload, temp, installed = tmp_path / "payload.zip", tmp_path / "temp", tmp_path / "bin"
    temp.mkdir()
    with zipfile.ZipFile(payload, "w") as archive:
        archive.writestr("cua-spacesd.exe", "the daemon")
    script = build.SETUP_SPACESD_PS1.split("$Exe = ")[0]
    script = script.replace(r"C:\Program Files\cua-spacesd", str(installed))
    script = script.replace(r"C:\ProgramData\cua", str(tmp_path / "data"))
    if case == "match":
        pin = build.SPACESD_SHA256["x86_64-pc-windows-msvc"]
        script = script.replace(pin, _sha256(payload.read_bytes()))
    stubs = f"""
function Invoke-WebRequest {{
    [CmdletBinding()] param($Uri, $OutFile, [switch]$UseBasicParsing)
    Copy-Item -LiteralPath '{payload}' -Destination $OutFile
    Write-Output "download"
}}
function Start-Sleep {{ param($Seconds) }}
"""
    arch = "ARM64" if case == "arm64" else "AMD64"
    done = subprocess.run(
        ["pwsh", "-NoProfile", "-Command", f"{stubs}{script}\nWrite-Output 'went on'"],
        capture_output=True,
        text=True,
        env={**os.environ, "TEMP": str(temp), "PROCESSOR_ARCHITECTURE": arch},
    )
    downloads = done.stdout.count("download\n")
    if case == "match":
        assert done.returncode == 0, done.stderr
        assert "went on" in done.stdout
        assert downloads == 1
        assert (installed / "cua-spacesd.exe").read_text() == "the daemon"
    else:
        assert done.returncode != 0
        assert "went on" not in done.stdout
        assert downloads == (5 if case == "mismatch" else 0)
        assert not installed.exists() or list(installed.iterdir()) == []
    assert list(temp.iterdir()) == []
