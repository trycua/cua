"""Disk images are admitted by their headers before any QEMU tool opens them."""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import pytest
from cua_sandbox import disk_image
from cua_sandbox.builder import overlay
from cua_sandbox.disk_image import DiskImageRefused, admit, admit_iso
from cua_sandbox.image import Image
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime.qemu import (
    NativeQEMURuntime,
    QEMUBaremetalRuntime,
    QEMUWSL2Runtime,
)

from ._disks import (
    BACKING_FORMAT,
    CRYPTO,
    DATA_FILE,
    FEATURE_NAMES,
    extension,
    overlay_of,
    qcow2,
)

GUEST_DATA = b"\xeb\x63\x90" + b"\0" * 2045


def _write(path: Path, data: bytes) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


@pytest.mark.parametrize(
    "data",
    [
        qcow2(),
        qcow2(version=2),
        qcow2(cluster_bits=9),
        qcow2(cluster_bits=21),
        qcow2(header_length=112),
        qcow2(incompatible=0b11011),
        qcow2(extensions=extension(FEATURE_NAMES, b"x" * 13)),
        qcow2(extensions=extension(0x12345678, b"unknown")),
    ],
)
def test_a_self_contained_qcow2_is_admitted_by_content(tmp_path, data):
    disk = _write(tmp_path / "disk.img", data)  # the extension says nothing
    assert admit(disk) == disk_image.AdmittedDisk(disk.resolve(), "qcow2")


@pytest.mark.parametrize("data", [GUEST_DATA, b"x", b"# a comment\nnot a descriptor"])
def test_a_raw_disk_is_admitted(tmp_path, data):
    assert admit(_write(tmp_path / "disk.qcow2", data)).format == "raw"


@pytest.mark.parametrize(
    "data, why",
    [
        (overlay_of("/etc/passwd", "raw"), "backing file"),
        (overlay_of("../../secret.img", "raw"), "backing file"),
        (overlay_of('json:{"driver":"file","filename":"/etc/passwd"}'), "backing file"),
        (overlay_of("nbd://127.0.0.1:10809/x"), "backing file"),
        (qcow2(version=2, backing=b"/etc/passwd"), "backing file"),
        (qcow2(backing_offset=0, backing_size=4), "half a backing file"),
        (qcow2(backing_offset=200, backing_size=0), "half a backing file"),
        (qcow2(backing_offset=16, backing_size=4), "outside the header"),
        (qcow2(backing_offset=1 << 40, backing_size=4), "outside the header"),
        (qcow2(backing=b"/a", backing_size=1024), "too long"),
        (qcow2(backing=b"/a\0b"), "not text"),
        (qcow2(backing=b"/\xff"), "not text"),
        (qcow2(extensions=extension(BACKING_FORMAT, b"raw")), "names a backing format"),
        (qcow2(extensions=extension(BACKING_FORMAT, b"raw") * 2), "two backing formats"),
        (qcow2(incompatible=1 << 2), "external data file"),
        (qcow2(autoclear=1 << 1), "external data file"),
        (qcow2(extensions=extension(DATA_FILE, b"/etc/passwd")), "external data file"),
        (
            qcow2(extensions=extension(FEATURE_NAMES, b"x" * 48) + extension(DATA_FILE, b"/x")),
            "external data file",
        ),
        (qcow2(incompatible=1 << 5), "unknown incompatible"),
        (qcow2(incompatible=1 << 63), "unknown incompatible"),
        (qcow2(crypt=1), "encrypted"),
        (qcow2(crypt=2), "encrypted"),
        (qcow2(extensions=extension(CRYPTO, b"\0" * 16)), "encrypted"),
        (qcow2(cluster_bits=8), "cluster size"),
        (qcow2(cluster_bits=22), "cluster size"),
        (qcow2(cluster_bits=9, header_length=520), "header length"),
        (qcow2(header_length=72), "header length"),
        (qcow2(header_length=108), "header length"),
        (qcow2(size=0), "virtual size"),
        (qcow2(size=1 << 51), "virtual size"),
        (qcow2(version=1), "version 1"),
        (qcow2(version=4), "version"),
        (qcow2()[:60], "truncated"),
        (qcow2()[:104], "truncated"),
        (qcow2(end=FEATURE_NAMES.to_bytes(4, "big") + b"\xff\xff\xff\xf0"), "malformed"),
        # The value fits before the backing file name, its padding does not.
        (
            qcow2(
                backing=b"/x",
                backing_offset=117,
                end=FEATURE_NAMES.to_bytes(4, "big") + b"\0\0\0\x05" + b"xxxxx",
            ),
            "malformed",
        ),
        (qcow2(cluster_bits=9, extensions=extension(1, b"x" * 392), end=b""), None),
    ],
)
def test_other_qcow2_images_are_refused(tmp_path, data, why):
    disk = _write(tmp_path / "disk.qcow2", data)
    if why is None:  # extensions that end exactly with the cluster need no end marker
        assert admit(disk).format == "qcow2"
        return
    with pytest.raises(DiskImageRefused, match=why):
        admit(disk)


VMDK_TEXT = b'# Disk DescriptorFile\nversion=1\nRW 1 FLAT "/etc/passwd" 0\n'


@pytest.mark.parametrize(
    "data, what",
    [
        (b"KDMV\x01\0\0\0" + b"\0" * 504, "VMDK"),
        (b"COWD" + b"\0" * 508, "VMDK"),
        (VMDK_TEXT, "VMDK"),
        (b"\xef\xbb\xbf" + VMDK_TEXT, "VMDK"),
        (b"\n\t " + VMDK_TEXT.upper(), "VMDK"),
        (b"# other\r\r version = 1\r", "VMDK"),
        (b"conectix" + b"\0" * 504, "VHD"),
        (GUEST_DATA + b"conectix" + b"\0" * 504, "VHD"),
        (GUEST_DATA + b"conectix" + b"\0" * 503, "VHD"),
        (b"vhdxfile" + b"\0" * 504, "VHDX"),
        (b"QED\0" + b"\0" * 508, "QED"),
        (b"<<< Oracle VM VirtualBox Disk Image >>>\n", "VDI"),
        (b"\0" * 64 + b"\x7f\x10\xda\xbe" + b"\0" * 444, "VDI"),
        (b"QFI\xfb\0\0\0\x01" + b"\0" * 504, "version 1"),
        (b"Bochs Virtual HD Image" + b"\0" * 490, "Bochs"),
        (b"WithoutFreeSpace" + b"\0" * 496, "Parallels"),
        (b"WithouFreSpacExt" + b"\0" * 496, "Parallels"),
        (GUEST_DATA + b"koly" + b"\0" * 508, "DMG"),
        (b"#!/bin/sh\n#V2.0 Format\n" + b"\0" * 100, "cloop"),
        (b"LUKS\xba\xbe\0\x01" + b"\0" * 504, "LUKS"),
        (b'json:{"driver":"nbd"}', "block device"),
        (b"nbd:127.0.0.1:1", "block device"),
        (b"nbd+unix:///x", "block device"),
        (b"", "empty"),
    ],
)
def test_other_formats_are_refused(tmp_path, data, what):
    with pytest.raises(DiskImageRefused, match=what):
        admit(_write(tmp_path / "disk.raw", data))


def test_only_regular_files_are_opened(tmp_path):
    with pytest.raises(DiskImageRefused, match="regular file"):
        admit(tmp_path)
    fifo = tmp_path / "fifo"
    os.mkfifo(fifo)
    with pytest.raises(DiskImageRefused, match="regular file"):
        admit(fifo)  # and does not wait for a writer
    with pytest.raises(DiskImageRefused, match="regular file"):
        admit("/dev/null")
    with pytest.raises(FileNotFoundError):
        admit(tmp_path / "missing")
    link = tmp_path / "link"
    link.symlink_to(_write(tmp_path / "disk", GUEST_DATA))
    assert admit(link).path == (tmp_path / "disk").resolve()


def test_an_iso_is_only_ever_raw(tmp_path):
    assert admit_iso(_write(tmp_path / "a.iso", GUEST_DATA)).format == "raw"
    with pytest.raises(DiskImageRefused, match="ISO"):
        admit_iso(_write(tmp_path / "b.iso", qcow2()))


@pytest.fixture
def opened(monkeypatch):
    """The paths opened through ``os.open`` by the validator."""
    paths: list[str] = []
    real = os.open
    monkeypatch.setattr(
        disk_image.os, "open", lambda p, *a, **k: paths.append(str(p)) or real(p, *a, **k)
    )
    return paths


def test_a_named_backing_file_is_never_opened(tmp_path, opened):
    secret = _write(tmp_path / "secret", b"secret")
    for i, data in enumerate((overlay_of(secret, "raw"), VMDK_TEXT)):
        disk = _write(tmp_path / f"{i}.qcow2", data)
        with pytest.raises(DiskImageRefused):
            overlay.admit_boot_disk(disk)
        with pytest.raises(DiskImageRefused):
            admit(disk)
    assert str(secret.resolve()) not in opened and len(opened) == 4


@pytest.fixture
def images(monkeypatch, tmp_path):
    root = (tmp_path / "home" / "cua-sandbox" / "images").resolve()
    root.mkdir(parents=True)
    monkeypatch.setenv("CUA_HOME", str(tmp_path / "home"))
    return root


class TestManagedChain:
    def test_an_overlay_chain_in_the_storage_is_admitted(self, images):
        base = _write(images / "linux-1-base" / "disk.qcow2", qcow2())
        user = _write(images / "linux-1-abc" / "disk.qcow2", overlay_of(base))
        session = _write(images / "sessions" / "vm.qcow2", overlay_of(user))
        assert overlay.admit_boot_disk(session).path == session

    def test_a_disk_the_sdk_pulled_may_back_an_overlay(self, images, tmp_path):
        pulled = _write((tmp_path / "home/images/disks/ab/disk.img").resolve(), GUEST_DATA)
        session = _write(images / "sessions" / "vm.qcow2", overlay_of(pulled, "raw"))
        assert overlay.admit_boot_disk(session).format == "qcow2"

    @pytest.mark.parametrize(
        "backing", ["/etc/passwd", "../x", "json:{}", "nbd://h/x", "{root}/../../secret", "{link}"]
    )
    def test_a_backing_file_elsewhere_is_refused_unopened(self, images, tmp_path, opened, backing):
        secret = _write(tmp_path / "home" / "secret", GUEST_DATA)
        (images / "link").symlink_to(secret)
        name = (
            backing.format(root=images, link=images / "link") if "json" not in backing else backing
        )
        session = _write(images / "sessions" / "vm.qcow2", overlay_of(name, "raw"))
        with pytest.raises(DiskImageRefused, match="outside cua's image storage"):
            overlay.admit_boot_disk(session)
        assert opened == [str(session)]

    @pytest.mark.parametrize("where", ["ghcr.io/org/name/tag/disk.qcow2", "imported/k/disk.qcow2"])
    def test_a_pulled_or_imported_image_may_not_have_a_backing_file(self, images, where):
        base = _write(images / "linux-1-base" / "disk.qcow2", qcow2())
        with pytest.raises(DiskImageRefused, match="cua did not create it"):
            overlay.admit_boot_disk(_write(images / where, overlay_of(base)))

    def test_format_mismatch_loops_and_external_data_are_refused(self, images):
        base = _write(images / "linux-1-base" / "disk.qcow2", qcow2())
        session = images / "sessions" / "vm.qcow2"
        _write(session, overlay_of(base, "raw"))
        with pytest.raises(DiskImageRefused, match="records raw"):
            overlay.admit_boot_disk(session)
        _write(session, qcow2(backing=str(base).encode()))
        with pytest.raises(DiskImageRefused, match="records no format"):
            overlay.admit_boot_disk(session)
        _write(session, overlay_of(session))
        with pytest.raises(DiskImageRefused, match="loop"):
            overlay.admit_boot_disk(session)
        _write(base, qcow2(incompatible=1 << 2))
        _write(session, overlay_of(base))
        with pytest.raises(DiskImageRefused, match="external data file"):
            overlay.admit_boot_disk(session)

    def test_a_chain_has_a_bounded_length(self, images):
        previous = _write(images / "linux-1-base" / "disk.qcow2", qcow2())
        for i in range(17):
            previous = _write(images / "sessions" / f"{i}.qcow2", overlay_of(previous))
        with pytest.raises(DiskImageRefused, match="too long"):
            overlay.admit_boot_disk(previous)


class TestOverlayCommands:
    @pytest.fixture
    def commands(self, monkeypatch):
        seen: list[list[str]] = []

        def run(cmd, **_):
            seen.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, "", "")

        monkeypatch.setattr(overlay.subprocess, "run", run)
        monkeypatch.setattr(overlay, "_qemu_img", lambda: "qemu-img")
        return seen

    @pytest.mark.parametrize("data, fmt", [(qcow2(), "qcow2"), (GUEST_DATA, "raw")])
    def test_a_base_from_outside_is_imported(self, images, tmp_path, commands, data, fmt):
        base = _write(tmp_path / "a,file=b.qcow2", data)
        session = overlay.session_overlay_path("vm")
        overlay.create_overlay(base, session)
        [cmd] = commands
        backing = Path(cmd[cmd.index("-b") + 1])
        assert backing.is_relative_to(images) and backing.read_bytes() == data
        assert cmd[cmd.index("-F") + 1] == fmt and cmd[-1] == str(session.resolve())
        overlay.create_overlay(base, session)
        assert commands[1] == cmd  # reused
        assert [p.name for p in backing.parent.iterdir()] == [backing.name]

    def test_a_base_on_another_filesystem_is_copied(self, images, tmp_path, commands, monkeypatch):
        monkeypatch.setattr(
            overlay.os, "link", lambda *_: (_ for _ in ()).throw(OSError("cross-device"))
        )
        overlay.create_overlay(
            _write(tmp_path / "b.qcow2", qcow2()), overlay.session_overlay_path("vm")
        )
        assert Path(commands[0][commands[0].index("-b") + 1]).read_bytes() == qcow2()

    def test_a_refused_image_reaches_no_command(self, images, tmp_path, commands):
        bad = _write(tmp_path / "bad.qcow2", overlay_of("/etc/passwd", "raw"))
        with pytest.raises(DiskImageRefused):
            overlay.create_overlay(bad, overlay.session_overlay_path("vm"))
        with pytest.raises(DiskImageRefused):
            overlay.commit_overlay(bad)
        vmdk = _write(tmp_path / "bad.vmdk", VMDK_TEXT)
        with pytest.raises(DiskImageRefused):
            overlay.rebase_standalone(vmdk)
        assert commands == []

    def test_commit_and_rebase_name_the_format(self, images, commands):
        base = _write(images / "linux-1-base" / "disk.qcow2", qcow2())
        session = _write(images / "sessions" / "vm.qcow2", overlay_of(base))
        overlay.commit_overlay(session)
        overlay.rebase_standalone(session)
        assert all(cmd[cmd.index("-f") + 1] == "qcow2" for cmd in commands)

    def test_an_overlay_outside_the_storage_is_refused(self, images, tmp_path, commands):
        with pytest.raises(ValueError, match="not in cua's image storage"):
            overlay.create_overlay(_write(tmp_path / "b", qcow2()), tmp_path / "o.qcow2")
        assert commands == []


@pytest.mark.skipif(not shutil.which("qemu-img"), reason="needs qemu-img")
def test_what_qemu_img_really_writes_is_admitted(images, tmp_path):
    raw = _write(tmp_path / "b,a=se.img", b"\0" * (1 << 20))
    session = overlay.create_overlay(raw, overlay.session_overlay_path("one"))
    second = overlay.create_overlay(session, overlay.session_overlay_path("two"))
    assert overlay.admit_boot_disk(second).format == "qcow2"
    overlay.commit_overlay(second)
    overlay.rebase_standalone(second)
    assert admit(second).format == "qcow2"


@pytest.mark.parametrize(
    "runtime", [NativeQEMURuntime, QEMUBaremetalRuntime, QEMUWSL2Runtime], ids=lambda r: r.__name__
)
async def test_a_refused_disk_never_reaches_a_runtime(monkeypatch, tmp_path, runtime):
    if runtime is not NativeQEMURuntime:
        monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
        monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_bin", lambda self: "qemu-system-x86_64")

    def no_process(*args, **kwargs):
        raise AssertionError(f"started {args}")

    monkeypatch.setattr(qemu.subprocess, "run", no_process)
    monkeypatch.setattr(qemu.subprocess, "Popen", no_process)
    disk = _write(tmp_path / "disk.qcow2", overlay_of("/etc/passwd", "raw"))
    with pytest.raises(DiskImageRefused, match="backing file"):
        await runtime().start(Image.from_file(str(disk), os_type="linux"), "vm")
