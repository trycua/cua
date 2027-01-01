"""The `cua` console command: runs the CLI from the `cua-cli` wheel, hands
it the wheel's static cua-spacesd, and without the CLI (`--no-deps`) says
how to install it."""

from __future__ import annotations

import importlib.util
import os
import signal
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

from cua import _cli


def test_missing_cli_prints_how_to_install(monkeypatch, capsys) -> None:
    monkeypatch.setattr(_cli, "binary", lambda: None)
    assert _cli.main() == 127
    err = capsys.readouterr().err
    assert 'pip install "cua-cli' in err
    assert err.count("\n") == 1


def test_the_cli_comes_from_the_cua_cli_package() -> None:
    exe = _cli.binary()
    if exe is None:  # an SDK-only install
        return
    import cua_cli

    assert exe.is_file()
    if cua_cli.release() is None:  # a wheel with the binary inside
        assert exe.parent.name == "bin" and exe.parent.parent.name == "cua_cli"


def test_a_failed_download_says_how_to_work_offline(monkeypatch, capsys) -> None:
    class FetchError(RuntimeError):
        pass

    def fail():
        raise FetchError("cannot download https://example.test/x: offline")

    monkeypatch.setattr(_cli, "binary", fail)
    monkeypatch.setattr(_cli, "_fetch_error", lambda: FetchError)
    assert _cli.main() == 1
    err = capsys.readouterr().err
    assert "offline" in err and "CUA_CLI_BINARY" in err and "CUA_CLI_DOWNLOAD_BASE" in err


@pytest.fixture()
def cua_cli(monkeypatch):
    """The source `cua_cli` package, whether or not its wheel is installed."""
    src = Path(__file__).resolve().parents[1] / "cli" / "src" / "cua_cli" / "__init__.py"
    spec = importlib.util.spec_from_file_location("cua_cli", src)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    monkeypatch.setitem(sys.modules, "cua_cli", mod)
    return mod


@pytest.mark.parametrize("kind", ["missing", "directory"])
def test_a_wrong_cua_cli_binary_is_named_not_reported_as_uninstalled(
    monkeypatch, tmp_path, capsys, cua_cli, kind
) -> None:
    wrong = tmp_path / "typo"
    if kind == "directory":
        wrong.mkdir()
    monkeypatch.setenv(cua_cli.BINARY_ENV, str(wrong))
    assert _cli.main() == 127
    err = capsys.readouterr().err
    assert "CUA_CLI_BINARY" in err and str(wrong) in err
    assert "pip install" not in err and "not installed" not in err
    assert err.count("\n") == 1


def test_the_sdk_logs_a_wrong_cua_cli_binary(monkeypatch, tmp_path, caplog, cua_cli) -> None:
    monkeypatch.setenv(_cli.CLI_ENV, "")
    monkeypatch.setenv(cua_cli.BINARY_ENV, str(tmp_path / "typo"))
    _cli.fetch_for_sdk()
    assert "CUA_CLI_BINARY" in caplog.text and str(tmp_path / "typo") in caplog.text
    assert not os.environ[_cli.CLI_ENV]


def test_a_package_without_its_cli_still_says_how_to_install(monkeypatch, tmp_path, capsys, cua_cli) -> None:
    monkeypatch.delenv(cua_cli.BINARY_ENV, raising=False)
    monkeypatch.setattr(cua_cli, "HERE", tmp_path)
    assert _cli.main() == 127
    assert "pip install" in capsys.readouterr().err


def test_the_cli_is_handed_the_wheel_spacesd(monkeypatch, tmp_path) -> None:
    sd = tmp_path / "cua-spacesd-linux-x86_64"
    sd.write_bytes(b"")
    seen = {}
    monkeypatch.setattr(_cli, "binary", lambda: tmp_path / "cua")
    monkeypatch.setattr(_cli, "spacesd", lambda: sd)
    monkeypatch.delenv(_cli.SPACESD_ENV, raising=False)

    def fake_exec(path, argv):
        seen["env"] = os.environ.get(_cli.SPACESD_ENV)
        raise SystemExit(0)

    monkeypatch.setattr(_cli.os, "execv", fake_exec)
    monkeypatch.setattr(_cli.subprocess, "call", lambda argv: fake_exec(argv[0], argv))
    try:
        _cli.main()
    except SystemExit:
        pass
    assert seen["env"] == str(sd)
    # A value the user set wins.
    monkeypatch.setenv(_cli.SPACESD_ENV, "/mine")
    try:
        _cli.main()
    except SystemExit:
        pass
    assert seen["env"] == "/mine"


def test_the_cli_is_handed_the_wheel_netgw_unless_sibling_or_env(monkeypatch, tmp_path) -> None:
    cli_dir = tmp_path / "cli"
    cli_dir.mkdir()
    exe = cli_dir / "cua"
    exe.write_bytes(b"")
    gw = tmp_path / "wheel-bin" / _cli.NETGW_EXE
    gw.parent.mkdir()
    gw.write_bytes(b"")
    seen = {}
    monkeypatch.setattr(_cli, "binary", lambda: exe)
    monkeypatch.setattr(_cli, "spacesd", lambda: None)
    monkeypatch.setattr(_cli, "netgw", lambda: gw)
    monkeypatch.delenv(_cli.NETGW_ENV, raising=False)

    def run_once():
        seen.clear()

        def fake_exec(path, argv):
            seen["env"] = os.environ.get(_cli.NETGW_ENV)
            raise SystemExit(0)

        monkeypatch.setattr(_cli.os, "execv", fake_exec)
        monkeypatch.setattr(_cli.subprocess, "call", lambda argv: fake_exec(argv[0], argv))
        try:
            _cli.main()
        except SystemExit:
            pass
        return seen.get("env")

    assert run_once() == str(gw)
    # A value the user set wins.
    monkeypatch.setenv(_cli.NETGW_ENV, "/mine-gw")
    assert run_once() == "/mine-gw"
    # A sibling next to the CLI binary (e.g. thin wheel cache or CUA_CLI_BINARY) is not overridden.
    monkeypatch.delenv(_cli.NETGW_ENV, raising=False)
    (cli_dir / _cli.NETGW_EXE).write_bytes(b"")
    assert run_once() is None


def test_the_source_pyproject_pins_no_cua_cli() -> None:
    # Source and editable installs of libs/cua/python must resolve without
    # a cua-cli of the checkout's version on an index; build_wheel.py adds
    # the pin to the built wheel only.
    import tomllib
    from pathlib import Path

    pyproject = Path(__file__).resolve().parent.parent / "pyproject.toml"
    project = tomllib.loads(pyproject.read_text())["project"]
    deps = project.get("dependencies", []) + [
        d for ds in project.get("optional-dependencies", {}).values() for d in ds
    ]
    assert not [d for d in deps if d.replace(" ", "").startswith("cua-cli")]


def test_a_built_wheel_with_its_cli_requires_it_at_its_version() -> None:
    from importlib import metadata

    try:
        metadata.version("cua-cli")
    except metadata.PackageNotFoundError:
        return  # a source, editable or --no-deps install
    requires = [r.replace(" ", "") for r in metadata.requires("cua") or []]
    assert f"cua-cli=={metadata.version('cua')}" in requires
    assert metadata.version("cua-cli") == metadata.version("cua")


@pytest.mark.skipif(os.name == "nt", reason="Windows starts a child instead of exec")
def test_a_cli_that_cannot_run_is_a_plain_error(monkeypatch, tmp_path, capsys) -> None:
    exe = tmp_path / "cua"
    exe.write_bytes(b"not a program")
    monkeypatch.setattr(_cli, "binary", lambda: exe)
    assert _cli.main() == 126
    err = capsys.readouterr().err
    assert str(exe) in err and err.count("\n") == 1


def test_ctrl_c_on_windows_is_left_to_the_cli(monkeypatch, tmp_path) -> None:
    """`subprocess.call` kills its child when this process gets the Ctrl-C."""

    def call(argv):
        signal.raise_signal(signal.SIGINT)  # the console sends it to both
        return 7

    monkeypatch.setattr(_cli, "binary", lambda: tmp_path / "cua.exe")
    monkeypatch.setattr(_cli, "os", SimpleNamespace(name="nt", environ=dict(os.environ)))
    monkeypatch.setattr(_cli, "subprocess", SimpleNamespace(call=call))
    before = {s: signal.getsignal(s) for s in (signal.SIGINT, getattr(signal, "SIGBREAK", signal.SIGINT))}
    interrupted = False
    # A background job may start with Ctrl-C ignored; Python's default raises.
    signal.signal(signal.SIGINT, signal.default_int_handler)
    try:
        code = _cli.main()
    except KeyboardInterrupt:
        interrupted = True
    finally:
        for number, handler in before.items():
            signal.signal(number, handler)
    assert not interrupted
    assert code == 7
