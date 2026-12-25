"""QEMURuntime() validates mode and mode-specific options at the factory boundary.

``QEMURuntime`` defaults to ``mode="docker"``, which boots through the native
SDK (``SandboxCreateOptions``) and does not accept raw QEMU flags such as
``extra_args``. Passing ``extra_args`` without ``mode="bare-metal"`` or
``mode="wsl2"`` used to leak ``TypeError: QEMUDockerRuntime.__init__() got an
unexpected keyword argument 'extra_args'``, naming a backend class the caller
never requested.
"""

from __future__ import annotations

import inspect

import pytest
from cua_sandbox.image import Image
from cua_sandbox.runtime import qemu as qemu_module
from cua_sandbox.runtime.qemu import (
    QEMUBaremetalRuntime,
    QEMUDockerRuntime,
    QEMURuntime,
    QEMUWSL2Runtime,
    _native_eligible,
)

_BACKEND_CLASSES = ("QEMUDockerRuntime", "QEMUBaremetalRuntime", "QEMUWSL2Runtime")


def _assert_no_backend_class_leaked(message: str) -> None:
    for cls_name in _BACKEND_CLASSES:
        assert cls_name not in message, f"error leaked backend class {cls_name!r}: {message}"


def test_default_mode_is_docker_and_forwards_valid_kwargs(tmp_path):
    default_rt = QEMURuntime()
    assert isinstance(default_rt, QEMUDockerRuntime)
    assert (default_rt.memory_mb, default_rt.cpus) == (8192, 4)

    explicit_rt = QEMURuntime(
        mode="docker",
        api_port=18001,
        vnc_port=18006,
        ephemeral=False,
        storage_dir=tmp_path,
        memory_mb=4096,
        cpu_count=2,
    )
    assert isinstance(explicit_rt, QEMUDockerRuntime)
    assert explicit_rt.api_port == 18001
    assert explicit_rt.vnc_port == 18006
    assert explicit_rt.ephemeral is False
    assert explicit_rt._storage_dir == tmp_path
    assert (explicit_rt.memory_mb, explicit_rt.cpus) == (4096, 2)


@pytest.mark.parametrize(
    "mode, expected_cls",
    [
        ("bare-metal", QEMUBaremetalRuntime),
        ("wsl2", QEMUWSL2Runtime),
    ],
)
@pytest.mark.parametrize(
    "extra_args, expected_args",
    [
        (["-cpu", "host"], ["-cpu", "host"]),
        ([], []),
        (None, []),
    ],
)
def test_extra_args_accepted_by_bare_metal_and_wsl2(mode, expected_cls, extra_args, expected_args):
    rt = QEMURuntime(mode=mode, extra_args=extra_args)
    assert isinstance(rt, expected_cls)
    assert rt.extra_args == expected_args


def test_bare_metal_and_wsl2_forward_mode_specific_kwargs():
    bm = QEMURuntime(
        mode="bare-metal",
        api_port=18002,
        vnc_display=3,
        memory_mb=6144,
        cpu_count=4,
        arch="aarch64",
        qmp_port=4455,
        use_qmp_transport=True,
        extra_args=["-cpu", "host"],
        use_sdk=False,
    )
    assert isinstance(bm, QEMUBaremetalRuntime)
    assert (bm.api_port, bm.vnc_display, bm.memory_mb, bm.cpu_count) == (18002, 3, 6144, 4)
    assert (bm.arch, bm.qmp_port, bm.use_qmp_transport, bm.use_sdk) == (
        "aarch64",
        4455,
        True,
        False,
    )
    assert bm.extra_args == ["-cpu", "host"]

    wsl = QEMURuntime(
        mode="wsl2",
        api_port=18003,
        vnc_display=2,
        memory_mb=8192,
        cpu_count=6,
        arch="x86_64",
        extra_args=["-cpu", "host"],
    )
    assert isinstance(wsl, QEMUWSL2Runtime)
    assert (wsl.api_port, wsl.vnc_display, wsl.memory_mb, wsl.cpu_count) == (18003, 2, 8192, 6)
    assert wsl.arch == "x86_64"
    assert wsl.extra_args == ["-cpu", "host"]


@pytest.mark.parametrize("extra_args", [["-cpu", "host"], [], None])
@pytest.mark.parametrize("call_kwargs", [{}, {"mode": "docker"}])
def test_extra_args_rejected_on_default_and_docker_mode(call_kwargs, extra_args):
    with pytest.raises(ValueError) as exc_info:
        QEMURuntime(**call_kwargs, extra_args=extra_args)

    msg = str(exc_info.value)
    _assert_no_backend_class_leaked(msg)
    assert "QEMURuntime(mode='docker') (the default)" in msg
    assert "'extra_args'" in msg
    assert "mode='bare-metal'" in msg
    assert "mode='wsl2'" in msg
    assert "QEMURuntime(mode='bare-metal', extra_args=...)" in msg


@pytest.mark.parametrize(
    "mode, kwargs, expected_modes",
    [
        ("docker", {"arch": "aarch64"}, ["mode='bare-metal'", "mode='wsl2'"]),
        ("docker", {"vnc_display": 1}, ["mode='bare-metal'", "mode='wsl2'"]),
        ("docker", {"qmp_port": 4445}, ["mode='bare-metal'"]),
        ("docker", {"use_qmp_transport": True}, ["mode='bare-metal'"]),
        ("docker", {"use_sdk": False}, ["mode='bare-metal'"]),
        ("docker", {"extra_args": ["-cpu", "host"], "qmp_port": 4445}, ["mode='bare-metal'"]),
        ("bare-metal", {"vnc_port": 8006}, ["mode='docker'"]),
        ("bare-metal", {"ephemeral": False}, ["mode='docker'"]),
        ("bare-metal", {"storage_dir": "disks"}, ["mode='docker'"]),
        ("wsl2", {"qmp_port": 4445}, ["mode='bare-metal'"]),
        ("wsl2", {"vnc_port": 8006}, ["mode='docker'"]),
    ],
)
def test_mismatched_mode_kwargs_point_to_supporting_modes(mode, kwargs, expected_modes):
    with pytest.raises(ValueError) as exc_info:
        QEMURuntime(mode=mode, **kwargs)

    msg = str(exc_info.value)
    _assert_no_backend_class_leaked(msg)
    assert f"QEMURuntime(mode={mode!r})" in msg
    if mode != "docker":
        assert "(the default)" not in msg
    for key in kwargs:
        assert repr(key) in msg
    for expected in expected_modes:
        assert expected in msg


def test_disjoint_mismatched_kwargs_report_each_supporting_mode():
    with pytest.raises(ValueError) as exc_info:
        QEMURuntime(mode="wsl2", qmp_port=4445, vnc_port=8006)

    msg = str(exc_info.value)
    _assert_no_backend_class_leaked(msg)
    assert "QEMURuntime(mode='wsl2')" in msg
    assert "'qmp_port' (supported by mode='bare-metal')" in msg
    assert "'vnc_port' (supported by mode='docker')" in msg
    assert "No single mode accepts all of those options together." in msg


def test_mismatched_kwarg_with_shared_and_conflicting_accepted_kwargs():
    with pytest.raises(ValueError) as shared_exc:
        QEMURuntime(memory_mb=4096, extra_args=["-cpu", "host"])
    shared_msg = str(shared_exc.value)
    _assert_no_backend_class_leaked(shared_msg)
    assert "QEMURuntime(mode='bare-metal', extra_args=...)" in shared_msg

    with pytest.raises(ValueError) as conflict_exc:
        QEMURuntime(ephemeral=False, extra_args=["-cpu", "host"])
    conflict_msg = str(conflict_exc.value)
    _assert_no_backend_class_leaked(conflict_msg)
    assert "'extra_args' (supported by mode='bare-metal' or mode='wsl2')" in conflict_msg
    assert "No single mode accepts those together with 'ephemeral'." in conflict_msg


@pytest.mark.parametrize("mode", ["docker", "bare-metal", "wsl2"])
def test_unknown_single_kwarg_raises_type_error_without_leaking_backend(mode):
    with pytest.raises(TypeError) as exc_info:
        QEMURuntime(mode=mode, nonexistent=1)

    msg = str(exc_info.value)
    _assert_no_backend_class_leaked(msg)
    assert f"QEMURuntime(mode={mode!r}) got an unexpected keyword argument 'nonexistent'." in msg
    assert f"Accepted options for mode={mode!r}:" in msg


def test_unknown_multiple_kwargs_and_default_mode():
    with pytest.raises(TypeError) as exc_info:
        QEMURuntime(zebra=1, alpha=2)

    msg = str(exc_info.value)
    _assert_no_backend_class_leaked(msg)
    assert "QEMURuntime(mode='docker') got unexpected keyword arguments 'alpha', 'zebra'." in msg
    assert "Accepted options for mode='docker':" in msg


def test_mixed_unknown_and_mismatched_kwargs_reports_unknown_as_type_error():
    with pytest.raises(TypeError) as exc_info:
        QEMURuntime(extra_args=["-cpu", "host"], bogus=True)

    msg = str(exc_info.value)
    _assert_no_backend_class_leaked(msg)
    assert "'bogus'" in msg
    assert "mode='docker'" in msg


@pytest.mark.parametrize("bad_mode", ["kvm", "baremetal", "", None, 123, ["docker"]])
def test_invalid_mode_raises_value_error(bad_mode):
    with pytest.raises(ValueError) as exc_info:
        QEMURuntime(mode=bad_mode)  # type: ignore[arg-type]

    msg = str(exc_info.value)
    _assert_no_backend_class_leaked(msg)
    assert "QEMURuntime() mode must be one of 'docker', 'bare-metal', 'wsl2'" in msg
    assert repr(bad_mode) in msg


def test_every_cross_mode_parameter_is_validated_from_live_signatures():
    """Keep validation in sync with the three backend __init__ signatures."""
    classes = {
        "docker": QEMUDockerRuntime,
        "bare-metal": QEMUBaremetalRuntime,
        "wsl2": QEMUWSL2Runtime,
    }
    params = {mode: set(inspect.signature(cls).parameters) for mode, cls in classes.items()}
    all_params = set().union(*params.values())

    for mode, allowed in params.items():
        for key in sorted(all_params - allowed):
            with pytest.raises(ValueError) as exc_info:
                QEMURuntime(mode=mode, **{key: None})
            msg = str(exc_info.value)
            _assert_no_backend_class_leaked(msg)
            assert f"QEMURuntime(mode={mode!r})" in msg
            assert repr(key) in msg


def test_var_keyword_test_double_does_not_claim_unknown_kwargs(monkeypatch):
    seen: list[dict] = []

    def stub(**kwargs):
        seen.append(kwargs)
        return "stub"

    monkeypatch.setattr(qemu_module, "QEMUDockerRuntime", stub)

    assert QEMURuntime(custom_flag=True) == "stub"
    assert seen == [{"custom_flag": True}]

    with pytest.raises(TypeError, match="nonexistent"):
        QEMURuntime(mode="bare-metal", nonexistent=1)


@pytest.mark.parametrize("extra, expected", [(False, True), (True, False)])
def test_extra_args_bypasses_native_sdk_launcher(extra, expected):
    assert _native_eligible(Image.linux(), {}, extra=extra) is expected
    assert _native_eligible(Image.windows(), {}, extra=extra) is expected
