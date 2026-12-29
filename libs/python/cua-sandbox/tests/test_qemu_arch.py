"""Unit tests for QEMU architecture normalization, probing, and Linux VM defaults.

Regression coverage for trycua/cua#3324: on arm64/Apple Silicon hosts, Linux
QEMU VMs previously probed ``qemu-system-arm64`` (which does not exist),
defaulted to ``x86_64``/TCG, and reported no hardware acceleration in
``check_local_support()``.
"""

from __future__ import annotations

import importlib
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_sandbox import Image, ImageInfo, Sandbox, sandbox_state
from cua_sandbox.runtime import compat, qemu, qemu_installer
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.qemu import (
    QEMUBaremetalRuntime,
    QEMUDockerRuntime,
    QEMUWSL2Runtime,
)
from cua_sandbox.sandbox import _auto_runtime

from ._disks import fake_qemu_img_create, qcow2

sandbox_module = importlib.import_module("cua_sandbox.sandbox")


class TestQemuArchNormalizationAndProbing:
    @pytest.mark.parametrize(
        "raw, expected",
        [
            ("arm64", "aarch64"),
            ("ARM64", "aarch64"),
            (" arm64e ", "aarch64"),
            ("aarch64", "aarch64"),
            ("amd64", "x86_64"),
            ("AMD64", "x86_64"),
            ("x86-64", "x86_64"),
            ("x64", "x86_64"),
            ("x86_64", "x86_64"),
            ("riscv64", "riscv64"),
        ],
    )
    def test_normalize_qemu_arch(self, raw, expected):
        assert qemu_installer.normalize_qemu_arch(raw) == expected

    @pytest.mark.parametrize(
        "bad",
        [
            None,
            64,
            b"arm64",
            "",
            "   ",
            "../../bin/sh",
            "x86_64;id",
            "aarch64$(id)",
            "x86_64 -S",
            "x86_64\nid",
            "i386-softmmu",
        ],
    )
    def test_invalid_arch_is_rejected_everywhere(self, bad):
        with pytest.raises(ValueError):
            qemu_installer.normalize_qemu_arch(bad)
        with pytest.raises(ValueError):
            qemu_installer.qemu_bin(bad)
        for runtime in (QEMUBaremetalRuntime, QEMUWSL2Runtime):
            with pytest.raises(ValueError):
                runtime(arch=bad)

    @pytest.mark.parametrize("runtime", [QEMUBaremetalRuntime, QEMUWSL2Runtime])
    def test_runtimes_normalize_arch(self, runtime):
        assert runtime(arch="arm64").arch == "aarch64"
        assert runtime(arch="AMD64").arch == "x86_64"

    @pytest.mark.parametrize(
        "requested, expected_bin",
        [
            ("arm64", "qemu-system-aarch64"),
            ("aarch64", "qemu-system-aarch64"),
            ("amd64", "qemu-system-x86_64"),
            ("x86_64", "qemu-system-x86_64"),
        ],
    )
    def test_qemu_bin_resolves_normalized_binary_on_path(
        self, monkeypatch, requested, expected_bin
    ):
        probed: list[str] = []

        def fake_which(name: str):
            probed.append(name)
            return name if name == expected_bin else None

        monkeypatch.setattr(qemu_installer.shutil, "which", fake_which)
        assert qemu_installer.qemu_bin(requested) == expected_bin
        assert probed == [expected_bin]

    def test_qemu_bin_missing_error_names_aarch64_not_arm64(self, monkeypatch, tmp_path):
        monkeypatch.setattr(qemu_installer.shutil, "which", lambda _name: None)
        monkeypatch.setattr(qemu_installer.platform, "system", lambda: "Darwin")
        monkeypatch.setattr(qemu_installer.os.path, "isfile", lambda _p: False)
        monkeypatch.setattr(qemu_installer, "QEMU_DIR", tmp_path / "missing")

        with pytest.raises(RuntimeError, match="qemu-system-aarch64 not found"):
            qemu_installer.qemu_bin("arm64")

    def test_has_qemu_finds_aarch64_on_arm64_host_without_x86_64(self, monkeypatch, tmp_path):
        probed_which: list[str] = []

        def fake_which(name: str):
            probed_which.append(name)
            return (
                "/opt/homebrew/bin/qemu-system-aarch64" if name == "qemu-system-aarch64" else None
            )

        monkeypatch.setattr(compat.platform, "machine", lambda: "arm64")
        monkeypatch.setattr(qemu_installer.platform, "system", lambda: "Darwin")
        monkeypatch.setattr(qemu_installer.shutil, "which", fake_which)
        monkeypatch.setattr(qemu_installer.os.path, "isfile", lambda _p: False)
        monkeypatch.setattr(qemu_installer, "QEMU_DIR", tmp_path / "missing")

        assert compat._has_qemu() is True
        assert probed_which == ["qemu-system-aarch64"]

    def test_has_qemu_passes_canonical_names_for_primary_and_fallback(self, monkeypatch):
        seen: list[str] = []

        def fake_qemu_bin(arch: str) -> str:
            seen.append(arch)
            raise RuntimeError("missing")

        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(qemu_installer, "qemu_bin", fake_qemu_bin)
        assert compat._has_qemu() is False
        assert seen == ["aarch64", "x86_64"]

        seen.clear()
        monkeypatch.setattr(compat, "_host_arch", lambda: "x86_64")
        assert compat._has_qemu() is False
        assert seen == ["x86_64", "aarch64"]

    def test_has_qemu_falls_back_to_aarch64_on_x86_64_host(self, monkeypatch):
        def fake_qemu_bin(arch: str) -> str:
            if arch == "aarch64":
                return "/usr/bin/qemu-system-aarch64"
            raise RuntimeError("missing")

        monkeypatch.setattr(compat, "_host_arch", lambda: "x86_64")
        monkeypatch.setattr(qemu_installer, "qemu_bin", fake_qemu_bin)
        assert compat._has_qemu() is True

    @pytest.mark.parametrize("installed, missing", [("x86_64", "arm64"), ("aarch64", "amd64")])
    def test_has_qemu_with_arch_checks_only_that_binary(self, monkeypatch, installed, missing):
        _install_only(monkeypatch, installed)
        assert compat._has_qemu(installed) is True
        assert compat._has_qemu(missing) is False
        assert compat._has_qemu() is True


def _install_only(monkeypatch, *arches: str) -> None:
    def fake_qemu_bin(arch: str) -> str:
        if arch in arches:
            return f"/usr/bin/qemu-system-{arch}"
        raise RuntimeError("missing")

    monkeypatch.setattr(qemu_installer, "qemu_bin", fake_qemu_bin)


class TestAutoRuntimeArchSelection:
    def _mock_host(self, monkeypatch, *, system: str, machine: str, has_qemu: bool = True):
        monkeypatch.setattr("platform.system", lambda: system)
        monkeypatch.setattr("platform.machine", lambda: machine)
        monkeypatch.setattr(compat, "_has_qemu", lambda: has_qemu)

    def test_linux_vm_defaults_to_aarch64_on_apple_silicon(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        rt = _auto_runtime(Image.linux(kind="vm"))
        assert isinstance(rt, QEMUBaremetalRuntime)
        assert rt.arch == "aarch64"

    def test_linux_vm_defaults_to_x86_64_on_x86_64_host(self, monkeypatch):
        self._mock_host(monkeypatch, system="Linux", machine="x86_64")
        rt = _auto_runtime(Image.linux(kind="vm"))
        assert isinstance(rt, QEMUBaremetalRuntime)
        assert rt.arch == "x86_64"

    def test_linux_vm_with_explicit_qemu_engine_matches_host(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        rt = _auto_runtime(Image.linux(kind="vm"), engine="qemu")
        assert isinstance(rt, QEMUBaremetalRuntime)
        assert rt.arch == "aarch64"

        self._mock_host(monkeypatch, system="Linux", machine="x86_64")
        rt_x86 = _auto_runtime(Image.linux(kind="vm"), engine="qemu")
        assert isinstance(rt_x86, QEMUBaremetalRuntime)
        assert rt_x86.arch == "x86_64"

    def test_explicit_arch_override_is_respected_and_normalized(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        assert _auto_runtime(Image.linux(kind="vm"), arch="x86_64").arch == "x86_64"
        assert _auto_runtime(Image.linux(kind="vm"), arch="amd64").arch == "x86_64"

        self._mock_host(monkeypatch, system="Linux", machine="x86_64")
        assert _auto_runtime(Image.linux(kind="vm"), arch="arm64").arch == "aarch64"

    def test_explicit_image_arch_attribute_is_honored(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        img = SimpleNamespace(
            os_type="linux",
            distro="ubuntu",
            version="24.04",
            kind="vm",
            arch="amd64",
            _disk_path=None,
            _registry=None,
            _agent_type=None,
            _resolved=None,
        )
        assert _auto_runtime(img).arch == "x86_64"

    def test_x86_only_linux_images_stay_x86_64_on_arm64(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")

        osworld = Image.from_file("/tmp/Ubuntu.qcow2", os_type="linux", agent_type="osworld")
        assert _auto_runtime(osworld).arch == "x86_64"

        omarchy_distro = Image(os_type="linux", distro="omarchy", version="edge", kind="vm")
        assert _auto_runtime(omarchy_distro).arch == "x86_64"

        omarchy_ref = Image.from_registry("ghcr.io/trycua/omarchy:edge", kind="vm")
        assert _auto_runtime(omarchy_ref).arch == "x86_64"

        amd64_disk = Image.from_file("/tmp/ubuntu-24.04-amd64.qcow2", os_type="linux")
        assert _auto_runtime(amd64_disk).arch == "x86_64"

        x86_ref = Image.from_registry("ghcr.io/example/linux:24.04-x86_64", kind="vm")
        assert _auto_runtime(x86_ref).arch == "x86_64"

    @pytest.mark.parametrize(
        "ref, expected",
        [
            ("registry.example.com/x86-labs/ubuntu:24.04", "aarch64"),
            ("x86-labs/ubuntu:24.04", "aarch64"),
            ("localhost:5000/amd64/ubuntu", "aarch64"),
            ("registry.example.com/x86-labs/ubuntu-amd64:24.04", "x86_64"),
            ("localhost:5000/ubuntu:24.04-amd64", "x86_64"),
            ("registry.example.com/arm64/ubuntu:x86_64@sha256:" + "0" * 64, "x86_64"),
        ],
    )
    def test_registry_hint_ignores_host_and_namespace(self, monkeypatch, ref, expected):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        assert _auto_runtime(Image.from_registry(ref, kind="vm")).arch == expected

    def test_blank_arch_is_unset_and_invalid_arch_is_rejected(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        image = Image.linux(kind="vm")
        assert _auto_runtime(image, arch="   ").arch == "aarch64"
        assert _auto_runtime(Image.windows(), arch=" \t", engine="qemu").arch == "x86_64"
        assert compat.default_qemu_arch(SimpleNamespace(os_type="linux", arch="  ")) == "aarch64"
        with pytest.raises(ValueError):
            _auto_runtime(image, arch="x86_64;id")
        with pytest.raises(ValueError):
            compat.default_qemu_arch(SimpleNamespace(os_type="linux", arch="../sh"))

    def test_linux_vm_needs_qemu_for_the_guest_arch(self, monkeypatch):
        monkeypatch.setattr("platform.system", lambda: "Linux")
        monkeypatch.setattr("platform.machine", lambda: "aarch64")
        _install_only(monkeypatch, "x86_64")
        with pytest.raises(RuntimeError, match="qemu-system-aarch64"):
            _auto_runtime(Image.linux(kind="vm"))
        assert _auto_runtime(Image.linux(kind="vm"), arch="x86_64").arch == "x86_64"

    def test_disk_path_only_inspects_basename(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        disk = Image.from_file("/var/amd64-builds/ubuntu.qcow2", os_type="linux")
        assert _auto_runtime(disk).arch == "aarch64"

    def test_arm64_disk_hint_on_x86_64_host_selects_aarch64(self, monkeypatch):
        self._mock_host(monkeypatch, system="Linux", machine="x86_64")
        disk = Image.from_file("/tmp/ubuntu-24.04-arm64.qcow2", os_type="linux")
        assert _auto_runtime(disk).arch == "aarch64"

    def test_resolved_image_arch_is_honored(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        info = ImageInfo(
            reference="ghcr.io/example/linux:latest",
            pinned_ref="ghcr.io/example/linux@sha256:" + "0" * 64,
            digest="sha256:" + "0" * 64,
            variant="containerdisk",
            arch="amd64",
            os="linux",
            emulated=True,
        )
        img = Image.from_registry("ghcr.io/example/linux:latest", kind="vm")._with(_resolved=info)
        assert _auto_runtime(img).arch == "x86_64"

        self._mock_host(monkeypatch, system="Linux", machine="x86_64")
        arm_info = ImageInfo(**{**info.__dict__, "arch": "arm64"})
        arm_img = img._with(_resolved=arm_info)
        assert _auto_runtime(arm_img).arch == "aarch64"

    def test_non_linux_os_defaults_are_preserved_on_arm64(self, monkeypatch):
        self._mock_host(monkeypatch, system="Darwin", machine="arm64")
        monkeypatch.setattr("cua_sandbox.runtime.docker._has_docker", lambda: False)

        win_bm = _auto_runtime(Image.windows())
        assert isinstance(win_bm, QEMUBaremetalRuntime)
        assert win_bm.arch == "x86_64"

        win_disk = _auto_runtime(Image.from_file("/tmp/win11.qcow2", os_type="windows"))
        assert isinstance(win_disk, QEMUBaremetalRuntime)
        assert win_disk.arch == "x86_64"

        win_engine = _auto_runtime(Image.windows(), engine="qemu")
        assert isinstance(win_engine, QEMUBaremetalRuntime)
        assert win_engine.arch == "x86_64"

        android_engine = _auto_runtime(Image.android(), engine="qemu")
        assert isinstance(android_engine, QEMUBaremetalRuntime)
        assert android_engine.arch == "x86_64"

        monkeypatch.setattr("cua_sandbox.runtime.docker._has_docker", lambda: True)
        win_docker = _auto_runtime(Image.windows())
        assert isinstance(win_docker, QEMUDockerRuntime)

    def test_missing_qemu_error_suggests_arm_packages_on_arm64(self, monkeypatch):
        self._mock_host(monkeypatch, system="Linux", machine="aarch64", has_qemu=False)
        with pytest.raises(RuntimeError, match="qemu-system-arm"):
            _auto_runtime(Image.linux(kind="vm"))


class TestCheckLocalSupport:
    def test_linux_vm_on_apple_silicon_reports_hvf_and_qemu(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "darwin")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_qemu", lambda: True)
        monkeypatch.setattr(compat, "_has_docker", lambda: False)

        support = compat.check_local_support(Image.linux(kind="vm"))
        assert support.supported is True
        assert support.runtime_installed is True
        assert support.runtime_name == "qemu"
        assert support.hw_accel is True
        assert "HVF" in support.reason
        assert "aarch64" in support.reason

    def test_linux_vm_requires_qemu_even_when_docker_is_running(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "darwin")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_qemu", lambda: False)
        monkeypatch.setattr(compat, "_has_docker", lambda: True)

        support = compat.check_local_support(Image.linux(kind="vm"))
        assert support.supported is False
        assert support.runtime_installed is False
        assert support.runtime_name == "qemu"
        assert "qemu-system-aarch64" in support.reason

    @pytest.mark.parametrize("has_kvm", [True, False])
    def test_linux_vm_on_linux_arm64_uses_kvm(self, monkeypatch, has_kvm):
        monkeypatch.setattr(compat, "_host_os", lambda: "linux")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_qemu", lambda: True)
        monkeypatch.setattr(compat, "_has_kvm", lambda: has_kvm)

        support = compat.check_local_support(Image.linux(kind="vm"))
        assert support.supported is True
        assert support.hw_accel is has_kvm
        assert support.runtime_name == "qemu"

    def test_x86_only_linux_vm_on_apple_silicon_has_no_hw_accel(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "darwin")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_qemu", lambda: True)

        osworld = Image.from_file("/tmp/Ubuntu.qcow2", os_type="linux", agent_type="osworld")
        support = compat.check_local_support(osworld)
        assert support.supported is True
        assert support.hw_accel is False
        assert "TCG" in support.reason

    def test_x86_only_linux_vm_on_linux_arm64_does_not_claim_kvm(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "linux")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_qemu", lambda: True)
        monkeypatch.setattr(compat, "_has_kvm", lambda: True)

        osworld = Image.from_file("/tmp/Ubuntu.qcow2", os_type="linux", agent_type="osworld")
        support = compat.check_local_support(osworld)
        assert support.hw_accel is False

    def test_linux_default_kind_checks_docker_container(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "darwin")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_docker", lambda: True)
        monkeypatch.setattr(compat, "_has_qemu", lambda: False)

        support = compat.check_local_support(Image.linux())
        assert support.supported is True
        assert support.runtime_name == "docker"
        assert support.hw_accel is True

    def test_arm64_linux_vm_on_intel_mac_has_no_hw_accel(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "darwin")
        monkeypatch.setattr(compat, "_host_arch", lambda: "x86_64")
        monkeypatch.setattr(compat, "_has_qemu", lambda: True)

        arm_disk = Image.from_file("/tmp/ubuntu-arm64.qcow2", os_type="linux")
        support = compat.check_local_support(arm_disk)
        assert support.supported is True
        assert support.hw_accel is False
        assert "TCG" in support.reason

    def test_windows_vm_on_apple_silicon_remains_software_emulated(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "darwin")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_docker", lambda: False)
        monkeypatch.setattr(compat, "_has_qemu", lambda: True)

        support = compat.check_local_support(Image.windows())
        assert support.supported is True
        assert support.hw_accel is False
        assert "TCG" in support.reason

    def test_support_requires_qemu_for_the_guest_arch(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "linux")
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")
        monkeypatch.setattr(compat, "_has_docker", lambda: False)

        _install_only(monkeypatch, "x86_64")
        assert compat.check_local_support(Image.linux(kind="vm")).supported is False
        assert compat.check_local_support(Image.windows()).supported is True

        _install_only(monkeypatch, "aarch64")
        assert compat.check_local_support(Image.linux(kind="vm")).supported is True
        assert compat.check_local_support(Image.windows()).supported is False

    def test_other_guest_arch_never_claims_hw_accel(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "linux")
        monkeypatch.setattr(compat, "_host_arch", lambda: "x86_64")
        monkeypatch.setattr(compat, "_has_kvm", lambda: True)
        monkeypatch.setattr(compat, "_has_qemu", lambda: True)
        image = SimpleNamespace(os_type="linux", kind="vm", arch="riscv64")
        support = compat.check_local_support(image)
        assert support.hw_accel is False
        assert "software emulation" in support.reason

    def test_kvm_must_be_accessible_not_just_present(self, monkeypatch):
        monkeypatch.setattr(compat, "_host_os", lambda: "linux")
        monkeypatch.setattr(compat.os, "access", lambda path, mode: False)
        assert compat._has_kvm() is False
        monkeypatch.setattr(compat.os, "access", lambda path, mode: path == "/dev/kvm")
        assert compat._has_kvm() is True


CPU_X86 = "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt"
HVF, KVM, TCG = ["-accel", "hvf"], ["-enable-kvm"], ["-accel", "tcg"]


class TestBaremetalArgv:
    """The argv the legacy launcher builds, on every host/guest combination."""

    @pytest.fixture
    def argv(self, monkeypatch, tmp_path):
        """Launch (start or resume) on a fake host and return the QEMU argv."""
        prefix = tmp_path / "prefix"
        share = prefix / "share" / "qemu"
        share.mkdir(parents=True)
        (share / "edk2-aarch64-code.fd").write_bytes(b"code")
        (share / "edk2-arm-vars.fd").write_bytes(b"vars")
        self.share = share
        states: dict[str, dict] = {}
        launched: list[list[str]] = []
        self.converted: list[list[str]] = []

        def run(cmd, *_a, **_k):
            if "convert" in cmd:
                self.converted.append(cmd)
                Path(cmd[-1]).write_bytes(qcow2())
            elif "create" in cmd:
                fake_qemu_img_create(cmd)
            elif "-daemonize" in cmd:
                launched.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, "", "")

        monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
        monkeypatch.setattr(qemu.subprocess, "run", run)
        monkeypatch.setattr("cua_sandbox.builder.overlay._qemu_img", lambda: "qemu-img")
        monkeypatch.setattr(qemu, "QEMU_STORAGE_ROOT", tmp_path / "storage")
        # Only this fake QEMU prefix: never the firmware of the test host.
        monkeypatch.setattr(
            qemu,
            "_AARCH64_UEFI_FIRMWARE_CANDIDATES",
            [c for c in qemu._AARCH64_UEFI_FIRMWARE_CANDIDATES if not c[0].startswith("/")],
        )
        monkeypatch.setattr(qemu, "_UEFI_FIRMWARE_CANDIDATES", [])
        monkeypatch.setattr(
            QEMUBaremetalRuntime,
            "_qemu_bin",
            lambda self: str(prefix / "bin" / f"qemu-system-{self.arch}"),
        )
        monkeypatch.setattr(sandbox_state, "save", lambda name, **kw: states.update({name: kw}))
        monkeypatch.setattr(sandbox_state, "load", lambda name: states.get(name))
        monkeypatch.setattr(sandbox_state, "update", lambda name, **kw: states[name].update(kw))
        self.states = states

        async def loaded(*_args):
            return None

        def spawn(cmd):
            launched.append(cmd)
            return SimpleNamespace(poll=lambda: None)

        monkeypatch.setattr(qemu, "_spawn", spawn)
        monkeypatch.setattr(qemu, "_wait_until_started", loaded)
        monkeypatch.setattr(QEMUBaremetalRuntime, "_restore_snapshot", loaded)
        monkeypatch.setattr(QEMUBaremetalRuntime, "_drop_snapshot", loaded)

        async def launch(
            action, system, machine, arch, *, kvm=True, suffix=".qcow2", os_type="linux", **opts
        ):
            monkeypatch.setattr("platform.system", lambda: system)
            monkeypatch.setattr("platform.machine", lambda: machine)
            monkeypatch.setattr(compat, "_has_kvm", lambda: kvm)
            disk = tmp_path / f"disk{suffix}"
            disk.write_bytes(qcow2() if suffix == ".qcow2" else b"disk")
            image = Image.from_file(str(disk), os_type=os_type)
            rt = QEMUBaremetalRuntime(arch=arch)
            await rt.start(image, "vm", ephemeral=False, **opts)
            if action == "resume":
                assert states["vm"]["arch"] == rt.arch
                states["vm"]["status"] = "suspended"
                await rt.resume(image, "vm")
                # Paused until its snapshot is loaded; -loadvm refuses raw pflash.
                assert launched[-1][-1] == "-S" and "-loadvm" not in launched[-1]
            # On macOS a forked QEMU crashes when its state is saved.
            assert ("-daemonize" in launched[-1]) == (system == "Linux")
            return launched[-1]

        return launch

    @staticmethod
    def _value(cmd, flag):
        assert cmd.count(flag) == 1, cmd
        return cmd[cmd.index(flag) + 1]

    @staticmethod
    def _accel(cmd):
        flags = [["-enable-kvm"]] if "-enable-kvm" in cmd else []
        return flags + [cmd[i : i + 2] for i, arg in enumerate(cmd) if arg == "-accel"]

    @pytest.mark.parametrize("action", ["start", "resume"])
    @pytest.mark.parametrize(
        "system, machine, kvm, cpu, accel",
        [
            ("Darwin", "arm64", False, "host", HVF),
            ("Linux", "aarch64", True, "host", KVM),
            ("Linux", "aarch64", False, "max", TCG),
            ("Darwin", "x86_64", False, "max", TCG),
            ("Linux", "x86_64", True, "max", TCG),
        ],
    )
    async def test_aarch64(self, argv, action, system, machine, kvm, cpu, accel):
        cmd = await argv(action, system, machine, "arm64", kvm=kvm)
        assert cmd[0].endswith("qemu-system-aarch64")
        assert self._value(cmd, "-machine") == "virt"
        assert self._value(cmd, "-cpu") == cpu
        assert self._accel(cmd) == [accel]
        devices = [cmd[i + 1] for i, arg in enumerate(cmd) if arg == "-device"]
        for device in (
            "virtio-blk-pci,drive=disk0,bootindex=1",
            "virtio-gpu-pci",
            "qemu-xhci,id=xhci",
            "usb-kbd",
            "usb-tablet",
        ):
            assert device in devices
        drives = [cmd[i + 1] for i, arg in enumerate(cmd) if arg == "-drive"]
        code = self.share / "edk2-aarch64-code.fd"
        assert f"if=pflash,format=raw,unit=0,readonly=on,file={code}" in drives
        # A writable raw pflash would make savevm (suspend) fail.
        [efivars] = [d for d in drives if d.startswith("if=pflash,format=qcow2,unit=1,file=")]
        assert "/sessions/vm-" in efivars and efivars.endswith(".efivars.fd")
        assert len(self.converted) == 1
        assert "-cdrom" not in cmd

    @pytest.mark.parametrize("action", ["start", "resume"])
    async def test_aarch64_iso_boots_from_scsi_cd(self, argv, action):
        cmd = await argv(action, "Darwin", "arm64", "aarch64", suffix=".iso")
        assert "-cdrom" not in cmd and "-boot" not in cmd
        assert "virtio-scsi-pci,id=scsi0" in cmd
        assert "scsi-cd,drive=cd0,bootindex=0" in cmd
        [cd] = [arg for arg in cmd if "id=cd0" in arg and arg.startswith("file=")]
        assert "disk.iso," in cd and "readonly=on" in cd and "media=cdrom" in cd

    @pytest.mark.parametrize("action", ["start", "resume"])
    async def test_aarch64_windows_uses_inbox_drivers(self, argv, action):
        cmd = await argv(action, "Darwin", "arm64", "aarch64", os_type="windows", suffix=".iso")
        assert "nvme,drive=disk0,serial=cua-disk0,bootindex=1" in cmd
        assert "ramfb" in cmd
        assert "usb-storage,drive=cd0,bus=xhci.0,bootindex=0" in cmd
        assert not any(arg.startswith(("virtio-gpu", "virtio-blk", "virtio-scsi")) for arg in cmd)

    @pytest.mark.parametrize("action", ["start", "resume"])
    async def test_aarch64_firmware_without_varstore_uses_bios(self, argv, action):
        (self.share / "edk2-arm-vars.fd").unlink()
        cmd = await argv(action, "Linux", "aarch64", "aarch64")
        assert self._value(cmd, "-bios") == str(self.share / "edk2-aarch64-code.fd")
        assert not any("pflash" in arg for arg in cmd)
        assert self.converted == []

    async def test_aarch64_without_firmware_is_an_actionable_error(self, argv):
        (self.share / "edk2-aarch64-code.fd").unlink()
        with pytest.raises(RuntimeError, match="qemu-efi-aarch64"):
            await argv("start", "Linux", "aarch64", "aarch64")

    async def test_resume_without_varstore_names_the_missing_file(self, argv, tmp_path):
        await argv("start", "Linux", "aarch64", "aarch64")
        self.states["vm"]["status"] = "suspended"
        Path(self.states["vm"]["disk_path"]).with_suffix(".efivars.fd").unlink()
        image = Image.from_file(str(tmp_path / "disk.qcow2"), os_type="linux")
        with pytest.raises(RuntimeError, match="efivars.fd is missing"):
            await QEMUBaremetalRuntime(arch="aarch64").resume(image, "vm")

    async def test_kvm_opt_out_uses_tcg_cpu(self, argv):
        cmd = await argv("start", "Linux", "aarch64", "aarch64", enable_kvm=False)
        assert self._value(cmd, "-cpu") == "max"
        assert self._accel(cmd) == [TCG]

    @pytest.mark.parametrize("action", ["start", "resume"])
    @pytest.mark.parametrize("arch", ["x86_64", "amd64"])
    @pytest.mark.parametrize(
        "system, machine, accel",
        [
            ("Darwin", "arm64", TCG),
            ("Darwin", "x86_64", HVF),
            ("Linux", "x86_64", KVM),
            ("Linux", "aarch64", TCG),
        ],
    )
    async def test_x86_64(self, argv, action, arch, system, machine, accel):
        cmd = await argv(action, system, machine, arch)
        assert cmd[0].endswith("qemu-system-x86_64")
        assert self._value(cmd, "-machine") == "q35,smm=off"
        assert self._value(cmd, "-cpu") == CPU_X86
        assert self._accel(cmd) == [accel]
        [drive] = [arg for arg in cmd if arg.endswith(",format=qcow2,if=virtio")]
        assert "/sessions/vm-" in drive  # never the disk of the caller
        assert not any("pflash" in arg or "virtio-gpu" in arg for arg in cmd)

    async def test_x86_64_iso_is_a_raw_cdrom(self, argv):
        cmd = await argv("start", "Linux", "x86_64", "x86_64", suffix=".iso")
        # -cdrom would let QEMU guess the format.
        assert "-cdrom" not in cmd
        [cd] = [arg for arg in cmd if "media=cdrom" in arg]
        assert "disk.iso," in cd and "format=raw" in cd and "readonly=on" in cd
        assert self._value(cmd, "-boot") == "d"

    @pytest.mark.parametrize(
        "machine, enable, cpu, accel",
        [
            ("x86_64", True, "host", KVM),
            ("x86_64", False, CPU_X86, TCG),
            ("aarch64", True, CPU_X86, TCG),
        ],
    )
    def test_android_accel_matches_host(self, monkeypatch, machine, enable, cpu, accel):
        monkeypatch.setattr("platform.system", lambda: "Linux")
        monkeypatch.setattr("platform.machine", lambda: machine)
        monkeypatch.setattr(compat, "_has_kvm", lambda: True)
        rt = QEMUBaremetalRuntime()
        monkeypatch.setattr(rt, "_qemu_bin", lambda: "qemu-system-x86_64")
        cmd = rt._build_android_cmd("a", "/d.qcow2", "qcow2", 2048, 2, 4000, 1, enable, 4444)
        assert self._value(cmd, "-cpu") == cpu
        assert self._accel(cmd) == [accel]

    async def test_guests_without_a_machine_definition_are_refused(self, argv):
        with pytest.raises(ValueError, match="riscv64"):
            await argv("start", "Linux", "x86_64", "riscv64")
        with pytest.raises(ValueError, match="android"):
            await argv("start", "Linux", "aarch64", "aarch64", os_type="android")

    async def test_wsl2_refuses_non_x86_64_guests(self, argv, tmp_path):
        image = Image.from_file(str(tmp_path / "disk.qcow2"), os_type="linux")
        with pytest.raises(ValueError, match="x86_64 guests only"):
            await QEMUWSL2Runtime(arch="arm64").start(image, "vm")


class TestSandboxStateAndResumeArch:
    @pytest.mark.asyncio
    async def test_resume_local_uses_saved_arch_or_legacy_x86_64(self, monkeypatch):
        created_arches: list[str] = []

        class FakeBaremetal:
            def __init__(self, **kwargs):
                created_arches.append(kwargs["arch"])

            async def resume(self, _image, name):
                return RuntimeInfo(host="localhost", api_port=8000, name=name)

        class FakeTransport:
            async def connect(self):
                return None

        monkeypatch.setattr("cua_sandbox.runtime.qemu.QEMUBaremetalRuntime", FakeBaremetal)
        monkeypatch.setattr(sandbox_module, "_env_transport", lambda *_a, **_k: FakeTransport())
        monkeypatch.setattr(compat, "_host_arch", lambda: "arm64")

        base_state = {
            "runtime_type": "qemu-baremetal",
            "image": Image.linux(kind="vm").to_dict(),
            "os_type": "linux",
        }

        monkeypatch.setattr(sandbox_state, "load", lambda _n: {**base_state, "arch": None})
        await Sandbox._resume_local("vm-default")

        monkeypatch.setattr(sandbox_state, "load", lambda _n: {**base_state, "arch": "x86_64"})
        await Sandbox._resume_local("vm-x86")

        monkeypatch.setattr(sandbox_state, "load", lambda _n: {**base_state, "arch": "arm64"})
        await Sandbox._resume_local("vm-arm64")

        monkeypatch.setattr(
            sandbox_state,
            "load",
            lambda _n: {
                "runtime_type": "qemu-baremetal",
                "image": Image.windows().to_dict(),
                "os_type": "windows",
                "arch": None,
            },
        )
        await Sandbox._resume_local("vm-win")

        monkeypatch.setattr(
            sandbox_state,
            "load",
            lambda _n: {**base_state, "disk_path": "/tmp/ubuntu-arm64.qcow2"},
        )
        await Sandbox._resume_local("vm-no-arch-key")

        assert created_arches == ["x86_64", "x86_64", "aarch64", "x86_64", "x86_64"]

    @pytest.mark.asyncio
    async def test_create_preserves_runtime_arch_in_state_file(self, monkeypatch):
        saved: list[dict] = []

        class FakeRuntime:
            arch = "aarch64"

            async def start(self, _image, name, **_opts):
                return RuntimeInfo(host="localhost", api_port=8000, name=name, native=None)

        class FakeTransport:
            async def connect(self):
                return None

        monkeypatch.setattr(sandbox_module, "_env_transport", lambda *_a, **_k: FakeTransport())
        monkeypatch.setattr(sandbox_module, "_TELEMETRY_AVAILABLE", False)
        monkeypatch.setattr(
            sandbox_state, "save", lambda name, **kwargs: saved.append({"name": name, **kwargs})
        )

        await Sandbox._create(
            image=Image.linux(kind="vm"),
            name="persist-arm64",
            local=True,
            ephemeral=False,
            runtime=FakeRuntime(),
            telemetry_enabled=False,
        )
        assert len(saved) == 1
        assert saved[0]["arch"] == "aarch64"
