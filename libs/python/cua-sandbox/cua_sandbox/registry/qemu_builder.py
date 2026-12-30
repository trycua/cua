"""Build QEMU Windows VM images and push/pull as OCI artifacts.

Workflow:
  1. Download Windows ISO from Microsoft (or use a provided path)
  2. Download virtio-win.iso from Fedora
  3. Create qcow2 disk + unattended install ISO
  4. Run unattended Windows install via QEMU
  5. Package the resulting qcow2 as an OCI image and push to registry

Usage:
  python -m cua_sandbox.registry.qemu_builder build \\
      --ref ghcr.io/trycua/cua-qemu-windows-vm:latest \\
      --windows-version 11 \\
      --disk-size 64

  python -m cua_sandbox.registry.qemu_builder push \\
      --ref ghcr.io/trycua/cua-qemu-windows-vm:latest \\
      --disk /path/to/disk.qcow2
"""

from __future__ import annotations

import gzip
import hashlib
import inspect
import json
import logging
import os
import platform as _plat
import re
import secrets
import shutil
import subprocess
import tempfile
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from dataclasses import asdict, dataclass, field
from functools import partial
from pathlib import Path
from typing import BinaryIO, Optional

from cua_sandbox import _qmp
from cua_sandbox._atomic import atomic_file, publish, sha256_file, staging_dir
from cua_sandbox._paths import cua_home
from cua_sandbox._qemu_args import NO_MONITOR, opt_value, vnc_args
from cua_sandbox._qemu_args import win_to_wsl as _win_to_wsl
from cua_sandbox.builder.windows_unattend import (
    create_unattend_iso,
    download_file,
    download_windows_iso,
)
from cua_sandbox.disk_image import QCOW2, admit, admit_iso
from cua_sandbox.runtime._qemu_process import wsl_home

logger = logging.getLogger(__name__)

WORK_DIR = cua_home() / "cua-sandbox" / "qemu-builder"
# One virtio-win release by its versioned URL, checked against its SHA-256 (the
# "stable" URL moves). Keep in step with libs/cua/crates/cua-image/src/windows/build.rs.
VIRTIO_ISO_URL = "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win.iso"
VIRTIO_ISO_SHA256 = "303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d"
CHUNK_SIZE = 500 * 1024 * 1024  # 500 MB chunks for OCI layers
_IO_SIZE = 1024 * 1024
#: The largest manifest or config that is read; registries refuse larger manifests.
_MAX_JSON_SIZE = 4 * 1024 * 1024
#: Times a blob is requested when the connection breaks.
_BLOB_ATTEMPTS = 3


@dataclass
class QEMUImageConfig:
    """VM configuration stored as the OCI config blob."""

    guest_os: str = "windows"
    version: str = "11"  # "11", "10", "server-2022", "server-2025"
    cpu: int = 4
    ram_mb: int = 8192
    disk_size_gb: int = 64
    disk_format: str = "qcow2"
    tpm: bool = True
    architecture: str = "x86_64"
    qemu_bin: Optional[str] = (
        None  # Custom QEMU binary path (e.g. /opt/incus/bin/qemu-system-x86_64)
    )
    display: dict = field(default_factory=lambda: {"width": 1920, "height": 1080})


def _config_from(data: dict) -> QEMUImageConfig:
    """The config in the blob of an image. Not its ``qemu_bin``: that is a program
    on the computer that built it, and would be run on this one."""
    known = QEMUImageConfig.__dataclass_fields__.keys() - {"qemu_bin"}
    return QEMUImageConfig(**{k: v for k, v in data.items() if k in known})


# ── Download helpers ────────────────────────────────────────────────────────


def download_virtio_iso(work_dir: Optional[Path] = None) -> Path:
    """Download virtio-win.iso from Fedora; replace or refuse one that is not the pinned release."""
    dest = (work_dir or WORK_DIR) / "virtio-win.iso"
    if dest.is_file() and sha256_file(dest) != VIRTIO_ISO_SHA256:
        dest.unlink()
    return download_file(VIRTIO_ISO_URL, dest, "virtio-win.iso", sha256=VIRTIO_ISO_SHA256)


# ── Disk creation ───────────────────────────────────────────────────────────


def _qemu_img(*args: str) -> None:
    """Run the system's qemu-img, or the one of the portable QEMU."""
    try:
        subprocess.run(["qemu-img", *args], check=True, capture_output=True)
    except FileNotFoundError:
        from cua_sandbox.runtime.qemu_installer import qemu_bin

        portable = Path(qemu_bin("x86_64")).parent / "qemu-img"
        if not portable.exists():
            portable = portable.with_name("qemu-img.exe")
        subprocess.run([str(portable), *args], check=True, capture_output=True)


def create_qcow2(path: Path, size_gb: int) -> Path:
    """Create a qcow2 disk image."""
    path.parent.mkdir(parents=True, exist_ok=True)
    options = "lazy_refcounts=on,preallocation=off"
    _qemu_img("create", "-q", "-f", "qcow2", "-o", options, str(path.absolute()), f"{size_gb}G")
    logger.info(f"Created {size_gb}G qcow2 disk: {path}")
    return path


def _check_installed_disk(path: Path) -> None:
    """Refuse a disk that is not a sound, self-contained qcow2."""
    if admit(path).format != QCOW2:
        raise RuntimeError(f"The install left no qcow2 disk at {path}")
    try:
        _qemu_img("check", "-q", "-f", "qcow2", str(path.absolute()))
    except subprocess.CalledProcessError as exc:
        if exc.returncode != 3:  # 3: leaked clusters, which only waste space
            detail = (exc.stderr or b"").decode(errors="replace").strip()
            raise RuntimeError(f"The installed disk {path} is damaged: {detail}") from exc


# ── WSL2 build helper ──────────────────────────────────────────────────────


def _wsl(args: list[str]) -> str:
    """Run a program inside WSL2, without a shell, and return its stdout."""
    result = subprocess.run(
        ["wsl", "--exec", *args], check=True, capture_output=True, text=True, encoding="utf-8"
    )
    return result.stdout


def _wsl_qmp(path: str, command: str, arguments: Optional[dict] = None) -> None:
    """Run one QMP command on a UNIX socket inside WSL, which Windows cannot open."""
    client = f"""\
import json, socket, sys

{inspect.getsource(_qmp.check_greeting)}
{inspect.getsource(_qmp.exchange)}
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(3)
sock.connect(sys.argv[1])
exchange(sock, json.loads(sys.argv[2]))
"""
    request: dict[str, object] = {"execute": command}
    if arguments:
        request["arguments"] = arguments
    subprocess.run(
        ["wsl", "--exec", "python3", "-", path, json.dumps(request)],
        input=client,
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=30,
    )


@contextmanager
def _wsl_qmp_socket() -> Iterator[str]:
    """A path for a QMP socket inside WSL, in a new directory only this user can open."""
    # The QEMU in WSL has user-mode networking too: its guest reaches WSL's loopback.
    directory = _wsl(["mktemp", "-d", "/tmp/cua-qmp-XXXXXXXX"]).strip()
    path = f"{directory}/qmp.sock"
    # Both go to `rm` and `rmdir`: nothing but what mktemp makes of the template.
    if (
        not re.fullmatch(r"/tmp/cua-qmp-[A-Za-z0-9]{8}", directory)
        or len(os.fsencode(path)) >= 108  # sun_path on Linux
    ):
        raise RuntimeError(
            f"Could not create a directory for the QEMU control socket in WSL: {directory!r}"
        )
    try:
        yield path
    finally:
        try:
            _wsl(["rm", "-f", "--", path])
            _wsl(["rmdir", "--", directory])
        except (OSError, subprocess.SubprocessError) as exc:
            logger.warning(f"Could not remove {directory} in WSL: {exc}")


def _qmp_sent(send: Callable[..., object], command: str, arguments: Optional[dict] = None) -> bool:
    """``send(command, arguments)``; False when QEMU does not answer (yet, or any more)."""
    try:
        send(command, arguments)
        return True
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        logger.debug(f"QMP {command} failed: {exc}")
        return False


#: ``send-key`` arguments for Enter.
_ENTER = {"keys": [{"type": "qcode", "data": "ret"}]}


def _guest_daemon_answers(port: int) -> bool:
    """True once anything answers HTTP on the forwarded guest daemon port.

    Any status counts (cua-spacesd answers 401 without a token): the build
    only needs to know the base-layer setup finished and the daemon is up.
    Never through a proxy: its error page would pass for the daemon's answer.
    """
    import urllib.error
    import urllib.request

    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(f"http://127.0.0.1:{port}/health", timeout=5):
            return True
    except urllib.error.HTTPError as error:
        error.close()
        return True
    except Exception:
        return False


def _windows_install_cmd(
    qemu: str,
    config: QEMUImageConfig,
    *,
    ovmf_code: str | Path,
    efivars: str | Path,
    disk: str | Path,
    windows_iso: str | Path,
    unattend_iso: str | Path,
    virtio_iso: str | Path,
    cpu: str = "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt",
) -> list[str]:
    """The QEMU command of the unattended install. The paths are as the QEMU
    that runs it (on this host or inside WSL) sees them, and the disks have
    been admitted: a qcow2 and raw ISOs. The caller adds QMP, on a socket that
    lives as long as the install."""

    def cdrom(path: str | Path, index: int) -> str:
        return f"file={opt_value(path)},if=none,media=cdrom,readonly=on,format=raw,id=cd{index}"

    return [
        qemu,
        "-name",
        "windows-install",
        "-machine",
        "q35,smm=off",
        "-m",
        str(config.ram_mb),
        "-smp",
        str(config.cpu),
        "-cpu",
        cpu,
        # UEFI firmware
        "-drive",
        f"if=pflash,format=raw,readonly=on,file={opt_value(ovmf_code)}",
        "-drive",
        f"if=pflash,format=raw,file={opt_value(efivars)}",
        # Main disk: virtio-blk (bootindex=1: the install media is tried first; its "press any key" prompt times out on
        # later boots, which then fall through to the disk)
        "-drive",
        f"file={opt_value(disk)},id=disk0,format=qcow2,if=none",
        "-device",
        "virtio-blk-pci,drive=disk0,bootindex=1",
        # AHCI controller for all CDROMs (Q35 built-in IDE only supports 1 unit)
        "-device",
        "ich9-ahci,id=sata",
        # Windows ISO: bootindex=0 so OVMF boots from it first
        "-drive",
        cdrom(windows_iso, 0),
        "-device",
        "ide-cd,drive=cd0,bus=sata.0,bootindex=0",
        # Unattend ISO (data-only: Autounattend.xml + setup script + startup.nsh)
        "-drive",
        cdrom(unattend_iso, 1),
        "-device",
        "ide-cd,drive=cd1,bus=sata.1",
        # VirtIO drivers ISO
        "-drive",
        cdrom(virtio_iso, 2),
        "-device",
        "ide-cd,drive=cd2,bus=sata.2",
        *vnc_args(0),
        *NO_MONITOR,
        # Network (localhost only, no firewall prompt)
        "-netdev",
        "user,id=net0,hostfwd=tcp:127.0.0.1:18000-:3211",
        "-device",
        "virtio-net-pci,netdev=net0,mac=52:55:00:d1:55:01",
        # Disable S3/S4 (avoids ACPI sleep issues during install), same as dockur
        "-global",
        "ICH9-LPC.disable_s3=1",
        "-global",
        "ICH9-LPC.disable_s4=1",
        # RTC base localtime for Windows
        "-rtc",
        "base=localtime",
    ]


def _stop_proc(proc: subprocess.Popen, *, timeout: float = 10) -> None:
    """Terminate ``proc`` and wait for it, escalating to kill on timeout."""
    if proc.poll() is None:
        try:
            proc.terminate()
        except OSError:
            pass
    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            proc.kill()
        except OSError:
            pass
        proc.wait()


def _run_install(
    cmd: list[str],
    send: Callable[..., object],
    port: int,
    *,
    boot_keys: int,
    key_interval: float,
    daemon_minutes: int,
) -> None:
    """Run the install QEMU until it exits: get it past the boot prompt, and shut
    the guest down once its daemon answers on ``port``.

    ``send`` runs one QMP command. Raises unless the setup finished in the guest
    and the guest then shut down by itself: QEMU also exits with 0 when it is
    closed or terminated halfway.
    """
    import threading
    import time

    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    logger.info(f"QEMU install running as PID {proc.pid}. Monitor via VNC on port 5900.")
    # Why the disk is not usable; None once it is.
    failure: list[Optional[str]] = ["QEMU exited before the guest setup finished"]
    stop = threading.Event()

    def _force_stop() -> None:
        # "quit" also reaches a QEMU inside WSL, which outlives its launcher.
        _qmp_sent(send, "quit")
        _stop_proc(proc, timeout=10)

    def _sleep(seconds: float) -> bool:
        remaining = seconds
        while remaining > 0:
            if stop.is_set() or proc.poll() is not None:
                return True
            step = min(1.0, remaining)
            time.sleep(step)
            remaining -= step
        return stop.is_set() or proc.poll() is not None

    def _boot_and_monitor() -> None:
        # Phase 1: boot keypresses, for "Press any key to boot from CD".
        for i in range(boot_keys):
            if stop.is_set() or proc.poll() is not None:
                return
            if _qmp_sent(send, "send-key", _ENTER) and i % 20 == 0:
                logger.info(f"Sent boot keypress ({i + 1}/{boot_keys})")
            if _sleep(key_interval):
                return

        # Phase 2: wait for the daemon, which the last step of the setup starts.
        logger.info(f"Waiting for cua-spacesd on port {port}...")
        for i in range(daemon_minutes * 6):
            if _sleep(10):
                return
            if _guest_daemon_answers(port):
                logger.info("cua-spacesd is running! Sending ACPI shutdown...")
                failure[0] = None
                break
            if i % 6 == 0:
                logger.info(f"Still waiting... ({i * 10 // 60} min elapsed)")
        else:
            failure[0] = f"cua-spacesd did not answer within {daemon_minutes} minutes"
            logger.warning(f"{failure[0]}. Shutting down.")

        # Phase 3: ACPI shutdown
        if _sleep(5):
            return
        _qmp_sent(send, "system_powerdown")
        for _ in range(12):
            if _sleep(10):
                return
            _qmp_sent(send, "system_powerdown")
        if stop.is_set() or proc.poll() is not None:
            return
        logger.warning("ACPI shutdown did not work, stopping QEMU.")
        failure[0] = failure[0] or "Windows did not shut down after the setup"
        _force_stop()

    monitor = threading.Thread(target=_boot_and_monitor, daemon=True)
    monitor.start()

    logger.info(f"Waiting for QEMU to exit (up to {daemon_minutes} minutes)...")
    try:
        _, stderr = proc.communicate()
    except BaseException:
        # Interrupted: no QEMU may keep writing to a disk that is about to go.
        stop.set()
        _force_stop()
        raise
    finally:
        stop.set()
        monitor.join(timeout=15)
    if proc.returncode != 0:
        detail = (stderr or b"").decode(errors="replace")
        raise RuntimeError(f"QEMU install failed with exit code {proc.returncode}: {detail}")
    if failure[0]:
        raise RuntimeError(f"Windows install failed: {failure[0]}")


def _build_image_wsl2(
    config: QEMUImageConfig,
    disk_path: Path,
    work_dir: Path,
    *,
    windows_iso: Path,
    unattend_iso: Path,
    virtio_iso: Path,
    proc_port: int = 18000,
) -> None:
    """Install onto ``disk_path`` with a QEMU inside WSL2, with KVM acceleration.

    Uses the WSL2 qemu-system-x86_64 and OVMF with -enable-kvm and -cpu host.
    QEMU listens on WSL's loopback, which Windows reaches as its own localhost.
    """
    # Files on /mnt/<drive> go through 9p, which stalls the firmware and the installer. Stage everything
    # QEMU opens on the WSL ext4 disk, and copy the disk image back when the install is done.
    stage = f"{wsl_home(_wsl)}/cua-build/{work_dir.name}"
    _wsl(["mkdir", "-p", "-m", "700", "--", stage])
    token = secrets.token_hex(8)
    created: list[str] = []

    def own(src: str, name: str) -> str:
        """A copy for this build only."""
        dst = f"{stage}/{token}-{name}"
        created.append(dst)
        _wsl(["cp", "--", src, dst])
        return dst

    def cached(path: Path, name: str) -> str:
        """A copy later builds use too. It gets its name when it is complete."""
        src = _win_to_wsl(path)
        # The source is part of the name, so that this is never another file's copy.
        dst = f"{stage}/{hashlib.sha256(src.encode()).hexdigest()[:12]}-{name}"
        try:
            _wsl(["test", dst, "-nt", src])
        except subprocess.CalledProcessError:
            _wsl(["mv", "-f", "--", own(src, f"{name}.partial"), dst])
        return dst

    # QMP listens inside WSL, on a socket only this user can open; its client runs there too.
    try:
        _wsl(["python3", "--version"])
    except (OSError, subprocess.SubprocessError) as exc:
        raise RuntimeError("The WSL distribution needs python3 to control the install") from exc

    disk = _win_to_wsl(disk_path)
    try:
        staged_disk = own(disk, "disk.qcow2")
        wsl_cmd = _windows_install_cmd(
            "qemu-system-x86_64",
            config,
            ovmf_code="/usr/share/OVMF/OVMF_CODE_4M.fd",
            # WSL's own template: it has to match the size of OVMF_CODE_4M.
            efivars=own("/usr/share/OVMF/OVMF_VARS_4M.fd", "efivars.fd"),
            disk=staged_disk,
            windows_iso=cached(windows_iso, "windows.iso"),
            unattend_iso=own(_win_to_wsl(unattend_iso), "unattend.iso"),
            virtio_iso=cached(virtio_iso, "virtio.iso"),
            cpu="host",
        )
        wsl_cmd.append("-enable-kvm")
        with _wsl_qmp_socket() as qmp_socket:
            wsl_cmd += _qmp.qmp_args(qmp_socket)
            logger.info(f"WSL2 QEMU command: {' '.join(wsl_cmd)}")
            # The boot prompt stays up for only a few seconds, and when it is missed the firmware falls
            # into the EFI shell (the disk is blank). Press Enter every half second from the start, for a
            # minute; the installer's own window needs far longer than that to appear, so nothing here can
            # reach its buttons.
            _run_install(
                ["wsl", "--exec", *wsl_cmd],
                partial(_wsl_qmp, qmp_socket),
                proc_port,
                boot_keys=120,
                key_interval=0.5,
                daemon_minutes=30,
            )
        _wsl(["cp", "--", staged_disk, disk])
    finally:
        try:
            _wsl(["rm", "-f", "--", *created])
        except (OSError, subprocess.SubprocessError) as exc:
            logger.warning(f"Could not remove the build files in {stage} in WSL: {exc}")


# ── Full build ──────────────────────────────────────────────────────────────


def wsl2_kvm_available() -> bool:
    """True when a WSL2 distribution on this Windows host can open /dev/kvm (nested virtualization)."""
    if _plat.system() != "Windows" or not shutil.which("wsl"):
        return False
    try:
        r = subprocess.run(
            ["wsl", "--exec", "test", "-r", "/dev/kvm", "-a", "-w", "/dev/kvm"],
            capture_output=True,
            timeout=60,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return r.returncode == 0


def apply_windows_accel(cmd: list, environ) -> list:
    """Add the accelerator to a QEMU command for a Windows host and return the new command.

    There is no default: a Windows install under software emulation takes hours, so it is never chosen
    silently. CUA_QEMU_ACCEL picks one explicitly: "whpx,kernel-irqchip=off" for hardware acceleration
    (OVMF's pflash drives hang under WHPX on current QEMU, so this suits legacy BIOS guests), or "tcg"
    to accept software emulation, which needs the `max` CPU model for Windows 11 25H2 and later
    (the qemu64 model lacks PrefetchW). build_image prefers WSL2 with KVM, which needs none of this.
    """
    accel = environ.get("CUA_QEMU_ACCEL")
    if not accel:
        raise RuntimeError(
            "No hardware acceleration for a Windows image build on this Windows host. Enable WSL2 with "
            "/dev/kvm (nested virtualization), or set CUA_QEMU_ACCEL=whpx,kernel-irqchip=off for a legacy "
            "BIOS guest, or CUA_QEMU_ACCEL=tcg to accept hours of software emulation."
        )
    out = list(cmd) + ["-accel", accel]
    if "-cpu" in out:
        out[out.index("-cpu") + 1] = "host" if accel.startswith("whpx") else "max"
    return out


def build_image(
    config: Optional[QEMUImageConfig] = None,
    *,
    windows_iso: Optional[str] = None,
    work_dir: Optional[Path] = None,
    product_key: Optional[str] = None,
    use_wsl2: bool = False,
) -> Path:
    """Build a Windows qcow2 image via unattended QEMU install.

    Returns the path to the completed qcow2 disk. Everything is built in a
    private directory next to it: the disk gets its name after the install
    finished and the disk was checked, and a build that fails or is interrupted
    changes no existing disk.

    This is a long-running operation (30-60 minutes for Windows install).
    """
    config = config or QEMUImageConfig()
    work_dir = work_dir or WORK_DIR / f"windows-{config.version}"
    work_dir.mkdir(parents=True, exist_ok=True)

    disk_path = work_dir / "disk.qcow2"
    config_path = work_dir / "config.json"  # written last: it marks a complete disk
    if disk_path.exists() and config_path.exists():
        logger.info(f"Disk already exists: {disk_path}")
        return disk_path
    if disk_path.exists():
        logger.warning(f"{disk_path} is from a build that did not finish; building it again")

    with staging_dir(work_dir, "build-") as staging:
        built = _install_windows(config, work_dir, staging, windows_iso, product_key, use_wsl2)
        _check_installed_disk(built)
        publish(built, disk_path)
    with atomic_file(config_path) as config_file:
        config_file.write_text(json.dumps(asdict(config), indent=2))
    logger.info(f"Windows install complete. Disk image: {disk_path}")
    return disk_path


def _install_windows(
    config: QEMUImageConfig,
    work_dir: Path,
    staging: Path,
    windows_iso: Optional[str],
    product_key: Optional[str],
    use_wsl2: bool,
) -> Path:
    """Install Windows onto a new disk in ``staging`` and return the disk. Only
    the downloaded ISOs are kept in ``work_dir``."""
    disk_path = staging / "disk.qcow2"

    # Step 1: Get ISOs
    win_iso = download_windows_iso(config.version, work_dir, windows_iso)
    virtio_iso = download_virtio_iso(work_dir)
    # Create a small data-only ISO with Autounattend.xml + setup script.
    # Windows Setup searches all drives for Autounattend.xml automatically,
    # so we keep the original Windows ISO unchanged (it's UEFI-bootable).
    unattend_iso = create_unattend_iso(staging, product_key, version=config.version)

    # QEMU opens exactly the files checked here, as the format they have.
    win_iso, virtio_iso, unattend_iso = (
        admit_iso(iso).path for iso in (win_iso, virtio_iso, unattend_iso)
    )

    # Step 2: Create disk
    create_qcow2(disk_path, config.disk_size_gb)
    install_disk = admit(disk_path)
    if install_disk.format != QCOW2:
        raise RuntimeError(f"qemu-img did not create a qcow2 disk at {disk_path}")

    # Step 3: Run QEMU install
    logger.info("Starting unattended Windows install via QEMU...")
    logger.info("This will take 30-60 minutes. Monitor via VNC on port 5900.")

    if config.qemu_bin:
        qemu = config.qemu_bin
    else:
        from cua_sandbox.runtime.qemu_installer import qemu_bin

        qemu = qemu_bin(config.architecture)
    qemu_dir = Path(qemu).parent

    # Locate OVMF UEFI firmware (required for Windows 10/11)
    ovmf_code = None
    for candidate in [
        qemu_dir / "share" / "edk2-x86_64-code.fd",
        qemu_dir.parent / "share" / "qemu" / "edk2-x86_64-code.fd",  # Homebrew: bin/../share/qemu/
        Path("/usr/share/OVMF/OVMF_CODE.fd"),
        Path("/usr/share/ovmf/OVMF_CODE.fd"),
        Path("/usr/share/qemu/edk2-x86_64-code.fd"),
    ]:
        if candidate.exists():
            ovmf_code = candidate
            break

    if not ovmf_code:
        raise RuntimeError(
            "OVMF UEFI firmware not found. Windows 11 requires UEFI boot. "
            "Expected edk2-x86_64-code.fd in QEMU share directory."
        )

    # Create EFI vars file (writable copy for this install)
    efivars = staging / "efivars.fd"
    vars_template = qemu_dir / "share" / "edk2-i386-vars.fd"
    if not vars_template.exists():
        vars_template = qemu_dir.parent / "share" / "qemu" / "edk2-i386-vars.fd"
    if vars_template.exists():
        shutil.copyfile(vars_template, efivars)
    else:
        efivars.write_bytes(b"\x00" * (256 * 1024))

    cmd = _windows_install_cmd(
        qemu,
        config,
        ovmf_code=ovmf_code,
        efivars=efivars.absolute(),
        disk=install_disk.path,
        windows_iso=win_iso,
        unattend_iso=unattend_iso,
        virtio_iso=virtio_iso,
    )

    # Hardware acceleration: on a Windows host prefer WSL2 with KVM (15 to 30 minutes) over anything else
    if (
        not use_wsl2
        and _plat.system() == "Windows"
        and "CUA_QEMU_ACCEL" not in os.environ
        and wsl2_kvm_available()
    ):
        logger.info("Using WSL2 with KVM for the install")
        use_wsl2 = True
    if use_wsl2:
        _build_image_wsl2(
            config,
            install_disk.path,
            work_dir,
            windows_iso=win_iso,
            unattend_iso=unattend_iso,
            virtio_iso=virtio_iso,
        )
        return disk_path

    if _plat.system() == "Windows":
        cmd = apply_windows_accel(cmd, os.environ)
    elif shutil.which("kvm-ok"):
        r = subprocess.run(["kvm-ok"], capture_output=True)
        if r.returncode == 0:
            cmd.append("-enable-kvm")
    elif Path("/dev/kvm").exists():
        cmd.append("-enable-kvm")

    # TPM (requires swtpm - not available on Windows)
    swtpm_proc: Optional[subprocess.Popen] = None
    tpm_dir: Optional[Path] = None
    try:
        if config.tpm and shutil.which("swtpm") and _plat.system() != "Windows":
            tpm_dir = (staging / "tpm").absolute()
            tpm_dir.mkdir(exist_ok=True)
            cmd += [
                "-chardev",
                f"socket,id=chrtpm,path={opt_value(tpm_dir / 'swtpm-sock')}",
                "-tpmdev",
                "emulator,id=tpm0,chardev=chrtpm",
                "-device",
                "tpm-tis,tpmdev=tpm0",
            ]
            # Relative paths: swtpm options are comma-separated too, without an escape.
            swtpm_proc = subprocess.Popen(
                [
                    "swtpm",
                    "socket",
                    "--tpmstate",
                    "dir=.",
                    "--ctrl",
                    "type=unixio,path=swtpm-sock",
                    "--tpm2",
                    "--terminate",
                    "--log",
                    "file=swtpm.log",
                ],
                cwd=tpm_dir,
            )

        # Run QEMU install
        with _qmp.private_socket() as qmp_socket:
            cmd += _qmp.qmp_args(qmp_socket)
            logger.info(f"QEMU command: {' '.join(cmd)}")
            accelerated = "-enable-kvm" in cmd or any(arg.startswith("whpx") for arg in cmd)
            _run_install(
                cmd,
                partial(_qmp.execute, qmp_socket),
                18000,
                boot_keys=15,
                key_interval=2,
                daemon_minutes=90 if accelerated else 480,
            )
    finally:
        if swtpm_proc is not None:
            _stop_proc(swtpm_proc, timeout=10)
        if tpm_dir is not None:
            shutil.rmtree(tpm_dir, ignore_errors=True)
    return disk_path


# ── OCI push/pull ───────────────────────────────────────────────────────────


def push_image(
    disk_path: str | Path,
    ref: str,
    config: Optional[QEMUImageConfig] = None,
) -> None:
    """Push a qcow2 disk image to an OCI registry.

    Chunks the disk into gzip-compressed ~500MB layers with part annotations.
    """
    import oras.provider
    from cua_sandbox.registry.media_types import QEMU_CONFIG, QEMU_DISK_GZIP
    from cua_sandbox.registry.ref import format_ref, is_digest, parse_ref

    disk_path = Path(disk_path)
    if not disk_path.exists():
        raise FileNotFoundError(f"Disk image not found: {disk_path}")

    config = config or QEMUImageConfig()
    registry, org, name, tag = parse_ref(ref)
    if is_digest(tag):
        raise ValueError(f"Push to a tag, not to a digest: {ref}")

    r = oras.provider.Registry()
    target = r.get_container(format_ref(registry, org, name, tag))
    r.auth.load_configs(target)

    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = Path(tmp)

        # Create config blob
        published = asdict(config)
        del published["qemu_bin"]  # a path on this computer
        config_data = json.dumps(published).encode()
        config_digest = f"sha256:{hashlib.sha256(config_data).hexdigest()}"
        config_path = tmp_dir / "config.json"
        config_path.write_bytes(config_data)

        # Chunk the disk into gzip-compressed parts
        disk_size = disk_path.stat().st_size
        part_total = (disk_size + CHUNK_SIZE - 1) // CHUNK_SIZE
        layers = []

        logger.info(f"Chunking {disk_size / 1024 / 1024:.0f} MB disk into {part_total} parts...")

        with open(disk_path, "rb") as f:
            for part_num in range(1, part_total + 1):
                chunk_data = f.read(CHUNK_SIZE)
                if not chunk_data:
                    break

                # Gzip compress
                compressed = gzip.compress(chunk_data, compresslevel=6)
                chunk_path = tmp_dir / f"disk.part.{part_num:04d}.gz"
                chunk_path.write_bytes(compressed)

                chunk_digest = f"sha256:{hashlib.sha256(compressed).hexdigest()}"

                layers.append(
                    {
                        "mediaType": QEMU_DISK_GZIP,
                        "digest": chunk_digest,
                        "size": len(compressed),
                        "annotations": {
                            "org.trycua.qemu.part.number": str(part_num),
                            "org.trycua.qemu.part.total": str(part_total),
                            "org.trycua.qemu.uncompressed-size": str(len(chunk_data)),
                            "org.opencontainers.image.title": f"disk.qcow2.part.{part_num:04d}",
                        },
                    }
                )

                logger.info(
                    f"  part {part_num}/{part_total}: {len(compressed) / 1024 / 1024:.1f} MB compressed"
                )

                # Push blob
                r.upload_blob(str(chunk_path), target, layers[-1]).raise_for_status()
                chunk_path.unlink()  # or the whole disk would be in the temporary directory

        # Push config blob
        config_blob = {
            "mediaType": QEMU_CONFIG,
            "digest": config_digest,
            "size": len(config_data),
        }
        r.upload_blob(str(config_path), target, config_blob).raise_for_status()

        # Create and push manifest
        manifest = {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": config_blob,
            "layers": layers,
            "annotations": {
                "org.trycua.qemu.guest-os": config.guest_os,
                "org.trycua.qemu.version": config.version,
                "org.trycua.qemu.disk-format": config.disk_format,
                "org.trycua.qemu.uncompressed-disk-size": str(disk_size),
            },
        }

        r.upload_manifest(manifest, target).raise_for_status()
        logger.info(f"Pushed {ref} ({part_total} layers, {disk_size / 1024 / 1024:.0f} MB)")


def _body(response, what: str, limit: int) -> Iterator[bytes]:
    """The body of ``response`` in chunks. Raises past ``limit`` bytes, whatever
    the registry announced."""
    with response:
        response.raise_for_status()
        received = 0
        for chunk in response.iter_content(_IO_SIZE):
            received += len(chunk)
            if received > limit:
                raise RuntimeError(f"{what} is larger than {limit} bytes")
            yield chunk


def _size_of(value: object, what: str) -> int:
    """A size that a manifest states, as an int."""
    if not re.fullmatch(r"[0-9]{1,18}", str(value)):
        raise RuntimeError(f"{what} has no valid size: {value!r}")
    return int(str(value))


def _save_blob(registry, repo: str, layer: dict, dest: Path) -> None:
    """Download the blob of ``layer`` to ``dest``, checked against its digest and size."""
    import requests

    digest = layer["digest"]
    what = f"A blob of {repo}"
    size = _size_of(layer.get("size"), what)
    for attempts_left in reversed(range(_BLOB_ATTEMPTS)):
        hasher = hashlib.sha256()
        try:
            with open(dest, "wb") as out:
                for chunk in _body(registry.get_blob(repo, digest, stream=True), what, size):
                    hasher.update(chunk)
                    out.write(chunk)
            break
        except (requests.ConnectionError, requests.exceptions.ChunkedEncodingError):
            if not attempts_left:
                raise
    got = f"sha256:{hasher.hexdigest()}"
    if got != digest:
        raise RuntimeError(f"{what} is damaged: expected {digest}, got {got}")


def _disk_parts(manifest: dict, ref: str) -> list[tuple[dict, int]]:
    """The disk layers of ``manifest`` in order, each with its size on the disk.

    Raises when a part is missing or there twice: the header of such a disk is
    fine, so nothing after this would notice.
    """
    from cua_sandbox.registry.media_types import QEMU_DISK, QEMU_DISK_GZIP

    parts: dict[int, tuple[dict, int]] = {}
    totals = set()
    count = 0
    for layer in manifest.get("layers", []):
        media_type = layer.get("mediaType", "")
        if media_type not in (QEMU_DISK, QEMU_DISK_GZIP):
            continue
        count += 1
        notes = layer.get("annotations") or {}
        number = int(notes.get("org.trycua.qemu.part.number", 1))
        if "org.trycua.qemu.part.total" in notes:
            totals.add(int(notes["org.trycua.qemu.part.total"]))
        size = (
            notes.get("org.trycua.qemu.uncompressed-size")
            if media_type == QEMU_DISK_GZIP
            else layer.get("size")
        )
        parts[number] = (layer, _size_of(size, f"Disk part {number} of {ref}"))
    if not count:
        raise RuntimeError(f"No QEMU disk layers found in manifest for {ref}")
    if sorted(parts) != list(range(1, count + 1)) or totals - {count}:
        raise RuntimeError(f"The disk of {ref} is incomplete: its parts are not 1 to {count}")
    return [parts[number] for number in sorted(parts)]


def _append_part(blob: Path, layer: dict, size: int, disk: BinaryIO) -> None:
    """Append the content of ``blob`` to ``disk``: ``size`` bytes, never more."""
    from cua_sandbox.registry.media_types import QEMU_DISK_GZIP

    opener = gzip.open if layer["mediaType"] == QEMU_DISK_GZIP else open
    written = 0
    with opener(blob, "rb") as content:
        # One byte more than is left shows that there is too much.
        while chunk := content.read(min(_IO_SIZE, size - written + 1)):
            written += len(chunk)
            if written > size:
                break
            disk.write(chunk)
    if written != size:
        raise RuntimeError(f"Disk part {layer['digest']} does not have the {size} bytes it states")


def _get_manifest(registry, ref: str, reference: str) -> dict:
    """The manifest of ``ref``, checked against ``reference`` if that is a digest."""
    import oras.defaults
    from cua_sandbox.registry.ref import is_digest

    container = registry.get_container(ref)
    registry.auth.load_configs(container)
    # Not registry.get_manifest(): it drops the bytes that the digest is of.
    response = registry.do_request(
        f"{registry.prefix}://{container.manifest_url()}",
        "GET",
        headers={"Accept": oras.defaults.default_manifest_media_type},
        stream=True,
    )
    data = b"".join(_body(response, f"The manifest of {ref}", _MAX_JSON_SIZE))
    if is_digest(reference):
        algorithm = reference.partition(":")[0]
        got = f"{algorithm}:{hashlib.new(algorithm, data).hexdigest()}"
        if got != reference:
            raise RuntimeError(f"The manifest of {ref} is damaged: got {got}")
    return json.loads(data)


def pull_qemu_image(ref: str, dest_dir: Optional[Path] = None) -> tuple[QEMUImageConfig, Path]:
    """Pull a QEMU VM image from an OCI registry.

    Downloads gzip-compressed disk chunks, decompresses, and reassembles
    into a qcow2 disk image.

    Returns (config, disk_path).
    """
    import oras.provider
    from cua_sandbox.registry.cache import ImageCache
    from cua_sandbox.registry.ref import format_ref, parse_ref

    registry, org, name, tag = parse_ref(ref)
    full_repo = f"{registry}/{org}/{name}"

    cache = ImageCache()
    cache_dir = cache.image_dir(registry, org, name, tag)
    dest_dir = dest_dir or cache_dir
    dest_dir.mkdir(parents=True, exist_ok=True)

    disk_path = dest_dir / "disk.qcow2"
    config_path = dest_dir / "config.json"

    # Check cache
    if disk_path.exists() and config_path.exists():
        admit(disk_path)
        logger.info(f"Using cached QEMU image: {dest_dir}")
        data = json.loads(config_path.read_text())
        return _config_from(data), disk_path

    r = oras.provider.Registry()
    manifest = _get_manifest(r, format_ref(registry, org, name, tag), tag)

    # Download config
    config_blob = manifest.get("config", {})
    if config_blob.get("digest"):
        digest = config_blob["digest"]
        what = f"The config of {ref}"
        raw_config = b"".join(
            _body(r.get_blob(full_repo, digest, stream=True), what, _MAX_JSON_SIZE)
        )
        if f"sha256:{hashlib.sha256(raw_config).hexdigest()}" != digest:
            raise RuntimeError(f"{what} is damaged")
        config_data = json.loads(raw_config)
    else:
        raw_config = None
        config_data = {}

    config = _config_from(config_data)

    # Download and reassemble disk parts
    disk_parts = _disk_parts(manifest, ref)
    total = len(disk_parts)
    needed = sum(size for _, size in disk_parts)
    free = shutil.disk_usage(dest_dir).free
    if needed > free:
        raise RuntimeError(f"The disk of {ref} needs {needed} bytes, but {dest_dir} has {free}")
    logger.info(f"Downloading {total} disk parts for {ref}...")

    with (
        atomic_file(disk_path) as assembled,
        staging_dir(dest_dir, ".parts-") as staging,
        open(assembled, "wb") as f,
    ):
        blob = staging / "part"
        for part_num, (layer, size) in enumerate(disk_parts, 1):
            logger.info(f"  part {part_num}/{total}: {size / 1024 / 1024:.1f} MB")
            _save_blob(r, full_repo, layer, blob)
            _append_part(blob, layer, size, f)
        f.flush()
        # Checked before it gets the name anything opens.
        admit(assembled)
    if raw_config is not None:
        # Last: the two files together are what makes a cached image.
        with atomic_file(config_path) as config_file:
            config_file.write_bytes(raw_config)

    logger.info(f"Assembled disk: {disk_path} ({disk_path.stat().st_size / 1024 / 1024:.0f} MB)")

    if dest_dir == cache_dir:  # elsewhere, the cache would list an image it does not have
        cache.save_manifest(registry, org, name, tag, manifest)

    return config, disk_path


# ── CLI entry point ─────────────────────────────────────────────────────────


def main():
    import argparse

    logging.basicConfig(level=logging.INFO, format="%(message)s")

    parser = argparse.ArgumentParser(description="Build and push QEMU VM images as OCI artifacts")
    sub = parser.add_subparsers(dest="command")

    # build
    build_p = sub.add_parser("build", help="Build a Windows VM image")
    build_p.add_argument(
        "--windows-version", default="11", help="Windows version (10, 11, server-2022, server-2025)"
    )
    build_p.add_argument("--iso-path", help="Path to Windows ISO (skip download)")
    build_p.add_argument("--disk-size", type=int, default=64, help="Disk size in GB")
    build_p.add_argument("--ram", type=int, default=8192, help="RAM in MB")
    build_p.add_argument("--cpu", type=int, default=4, help="CPU cores")
    build_p.add_argument("--no-tpm", action="store_true", help="Disable TPM")
    build_p.add_argument("--work-dir", type=Path, help="Working directory")
    build_p.add_argument("--product-key", help="Windows product key")
    build_p.add_argument(
        "--wsl2", action="store_true", help="Run QEMU inside WSL2 with KVM acceleration"
    )
    build_p.add_argument(
        "--qemu-bin", help="Custom QEMU binary path (e.g. /opt/incus/bin/qemu-system-x86_64)"
    )

    # push
    push_p = sub.add_parser("push", help="Push a qcow2 disk as OCI image")
    push_p.add_argument(
        "--ref", required=True, help="OCI reference (e.g. ghcr.io/trycua/win11:latest)"
    )
    push_p.add_argument("--disk", required=True, help="Path to qcow2 disk")
    push_p.add_argument("--guest-os", default="windows")
    push_p.add_argument("--version", default="11")
    push_p.add_argument("--disk-size", type=int, default=64)
    push_p.add_argument("--ram", type=int, default=8192)
    push_p.add_argument("--cpu", type=int, default=4)
    push_p.add_argument("--no-tpm", action="store_true")

    # pull
    pull_p = sub.add_parser("pull", help="Pull a QEMU VM image from registry")
    pull_p.add_argument("--ref", required=True, help="OCI reference")
    pull_p.add_argument("--dest", type=Path, help="Destination directory")

    # build-and-push
    bp_p = sub.add_parser("build-and-push", help="Build then push")
    bp_p.add_argument("--ref", required=True)
    bp_p.add_argument("--windows-version", default="11")
    bp_p.add_argument("--iso-path", help="Path to Windows ISO")
    bp_p.add_argument("--disk-size", type=int, default=64)
    bp_p.add_argument("--ram", type=int, default=8192)
    bp_p.add_argument("--cpu", type=int, default=4)
    bp_p.add_argument("--no-tpm", action="store_true")
    bp_p.add_argument("--product-key")
    bp_p.add_argument("--wsl2", action="store_true")

    args = parser.parse_args()

    if args.command == "build":
        cfg = QEMUImageConfig(
            guest_os="windows",
            version=args.windows_version,
            cpu=args.cpu,
            ram_mb=args.ram,
            disk_size_gb=args.disk_size,
            tpm=not args.no_tpm,
            qemu_bin=getattr(args, "qemu_bin", None),
        )
        disk = build_image(
            cfg,
            windows_iso=args.iso_path,
            work_dir=args.work_dir,
            product_key=args.product_key,
            use_wsl2=args.wsl2,
        )
        print(f"Built: {disk}")

    elif args.command == "push":
        cfg = QEMUImageConfig(
            guest_os=args.guest_os,
            version=args.version,
            cpu=args.cpu,
            ram_mb=args.ram,
            disk_size_gb=args.disk_size,
            tpm=not args.no_tpm,
        )
        push_image(args.disk, args.ref, cfg)

    elif args.command == "pull":
        cfg, disk = pull_qemu_image(args.ref, args.dest)
        print(f"Pulled: {disk}")
        print(f"Config: {json.dumps(asdict(cfg), indent=2)}")

    elif args.command == "build-and-push":
        cfg = QEMUImageConfig(
            guest_os="windows",
            version=args.windows_version,
            cpu=args.cpu,
            ram_mb=args.ram,
            disk_size_gb=args.disk_size,
            tpm=not args.no_tpm,
        )
        disk = build_image(
            cfg, windows_iso=args.iso_path, product_key=args.product_key, use_wsl2=args.wsl2
        )
        push_image(disk, args.ref, cfg)

    else:
        parser.print_help()


if __name__ == "__main__":
    main()
