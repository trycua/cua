"""The WSL2-hosted QEMU runtime has to translate Windows paths for the Linux QEMU."""

import pytest
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime.qemu import QEMUWSL2Runtime

from ._disks import overlay_of, qcow2

WINDOWS_BACKING = r"C:\Users\demo\.cua\cua-sandbox\images\container-disks\abc\disk.qcow2"
WSL_BACKING = "/mnt/c/Users/demo/.cua/cua-sandbox/images/container-disks/abc/disk.qcow2"


@pytest.fixture
def rebase(monkeypatch, tmp_path):
    """Rebase an overlay with the given content; returns the commands run in WSL."""

    def run(content: bytes) -> list[list[str]]:
        commands: list[list[str]] = []
        monkeypatch.setattr(
            QEMUWSL2Runtime,
            "_wsl",
            staticmethod(lambda args, timeout=30: commands.append(args) or ""),
        )
        overlay = tmp_path / "it's $(id).qcow2"
        overlay.write_bytes(content)
        QEMUWSL2Runtime()._rebase_backing_file(overlay)
        return commands

    return run


@pytest.mark.parametrize("fmt", ["qcow2", "raw"])
def test_a_windows_backing_path_is_rewritten_for_qemu_inside_wsl(rebase, tmp_path, fmt):
    """Otherwise QEMU reads the drive letter as a URI scheme: Unknown protocol 'C'."""
    [command] = rebase(overlay_of(WINDOWS_BACKING, fmt))
    assert command == [
        *["qemu-img", "rebase", "-u", "-f", "qcow2", "-F", fmt, "-b", WSL_BACKING],
        str(tmp_path / "it's $(id).qcow2"),
    ]


def test_a_backing_path_already_in_wsl_form_is_left_alone(rebase):
    assert rebase(overlay_of(WSL_BACKING)) == []


def test_a_disk_with_no_backing_file_is_left_alone(rebase):
    assert rebase(qcow2()) == []


def test_wsl_commands_never_go_through_a_shell(monkeypatch):
    seen = []

    def run(cmd, **_):
        seen.append(cmd)
        return qemu.subprocess.CompletedProcess(cmd, 0, "", "")

    monkeypatch.setattr(qemu.subprocess, "run", run)
    assert QEMUWSL2Runtime()._wsl_file_exists("/x/$(touch pwned)'; id")
    assert QEMUWSL2Runtime.available()
    assert seen[0] == ["wsl", "--exec", "test", "-f", "/x/$(touch pwned)'; id"]
    assert all(cmd[:2] == ["wsl", "--exec"] and "-c" not in cmd for cmd in seen)
