"""A registry image must be able to say it is Windows.

os_type selects the firmware: Windows guest disks are built UEFI-only, and the
local QEMU runtime reads os_type to decide. With from_registry hardcoding
"linux", a Windows containerDisk pulled from any registry was handed BIOS and
could not boot. The only escape was reaching past the constructor with
dataclasses.replace().
"""

from cua_sandbox import Image

REF = "ghcr.io/trycua/minecraft-workspace:1.20.1"


def test_defaults_to_linux_so_existing_callers_are_unaffected():
    image = Image.from_registry(REF)
    assert image.os_type == "linux"
    assert image.kind is None


def test_a_windows_container_disk_can_say_so():
    image = Image.from_registry(REF, os_type="windows", kind="vm")
    assert image.os_type == "windows"
    assert image.kind == "vm"
