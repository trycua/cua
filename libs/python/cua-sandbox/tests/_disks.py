"""Hand-made disk images and a fake QEMU host for tests: no ``qemu-img`` needed."""

from __future__ import annotations

import secrets
import struct
from pathlib import Path

BACKING_FORMAT = 0xE2792ACA
DATA_FILE = 0x44415441
CRYPTO = 0x0537BE77
FEATURE_NAMES = 0x6803F857


def extension(kind: int, data: bytes = b"") -> bytes:
    return struct.pack(">II", kind, len(data)) + data + b"\0" * (-len(data) % 8)


def qcow2(
    *,
    version: int = 3,
    backing: bytes = b"",
    backing_offset: int | None = None,
    backing_size: int | None = None,
    extensions: bytes = b"",
    crypt: int = 0,
    cluster_bits: int = 16,
    size: int = 1 << 30,
    incompatible: int = 0,
    autoclear: int = 0,
    header_length: int = 104,
    end: bytes = extension(0),
) -> bytes:
    """The first cluster (at least) of a qcow2 image."""
    fixed = 72 if version == 2 else max(104, header_length)
    tail = extensions + end
    if backing_offset is None:
        backing_offset = fixed + len(tail) if backing else 0
    if backing_size is None:
        backing_size = len(backing)
    header = struct.pack(
        ">4sIQIIQIIQQIIQ",
        b"QFI\xfb",
        version,
        backing_offset,
        backing_size,
        cluster_bits,
        size,
        crypt,
        1,
        0x30000,
        0x10000,
        1,
        0,
        0,
    )
    if version != 2:
        header += struct.pack(">QQQII", incompatible, 0, autoclear, 4, header_length)
    data = header.ljust(fixed, b"\0") + tail + backing
    return data.ljust(1 << min(max(cluster_bits, 9), 16), b"\0")


def overlay_of(backing: str | Path, fmt: str = "qcow2") -> bytes:
    return qcow2(backing=str(backing).encode(), extensions=extension(BACKING_FORMAT, fmt.encode()))


def fake_qemu_img_create(cmd: list[str]) -> None:
    """What ``qemu-img create`` leaves behind: an overlay with ``-b``, or an empty disk."""
    if "-b" in cmd:
        backing, fmt = cmd[cmd.index("-b") + 1], cmd[cmd.index("-F") + 1]
        Path(cmd[-1]).write_bytes(overlay_of(backing, fmt))
    else:
        Path(cmd[-2]).write_bytes(qcow2())


class FakeProcesses:
    """The QEMU processes "launched" by a fake ``subprocess.run``, on the host
    and inside a WSL whose home directory is ``wsl_home``."""

    def __init__(self, wsl_home: Path) -> None:
        self.wsl_home = wsl_home
        self.commands: dict[int, list[str]] = {}
        self.signalled: list[int] = []
        self._next = 40001

    def launch(self, cmd: list[str]) -> int:
        pid, self._next = self._next, self._next + 1
        self.commands[pid] = cmd
        Path(cmd[cmd.index("-pidfile") + 1]).write_text(f"{pid}\n")
        return pid

    def signal(self, pid: int) -> None:
        self.signalled.append(pid)
        self.commands.pop(pid, None)

    def wsl(self, args: list[str]) -> str:
        """Run ``args`` as the WSL side would. ``RuntimeError`` on failure."""
        if args[0] == "env":
            args = args[2:]
        program, last = args[0], args[-1]
        if args == ["printenv", "HOME"]:
            return str(self.wsl_home)
        if program == "mkdir":
            Path(last).mkdir(parents=True, exist_ok=True)
        elif program == "ls" and Path(last).is_dir():
            return "\n".join(p.name for p in Path(last).iterdir())
        elif program == "cat" and last.startswith("/proc/"):
            command = self.commands.get(int(last.split("/")[2]))
            if command is None:
                raise RuntimeError(f"cat: {last}: No such file or directory")
            return "\0".join(command) + "\0"
        elif program == "cat" and Path(last).is_file():
            return Path(last).read_text()
        elif program in ("ls", "cat"):
            raise RuntimeError(f"{program}: {last}: No such file or directory")
        elif program == "mktemp":
            # Like mktemp(1), only letters and digits; Python's own names may have a "_".
            made = Path(last.replace("X" * 8, secrets.token_hex(4)))
            made.mkdir(mode=0o700)
            return f"{made}\n"
        elif program == "rmdir":
            Path(last).rmdir()
        elif program == "rm":
            Path(last).unlink(missing_ok=True)
        elif program == "kill":
            self.signal(int(last))
        return ""
