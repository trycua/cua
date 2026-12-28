"""A ``download_hash`` is checked in the sandbox before the file is used."""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
from pathlib import Path

import pytest
from cua_sandbox_apps import schema
from cua_sandbox_apps.downloads import (
    check_install_script,
    download_block,
    pinned_download,
)
from cua_sandbox_apps.schema import InstallMethod, PinnedDownload
from pydantic import ValidationError

APPS = Path(schema.__file__).parent / "apps"
URL = "https://example.com/dl/app-1.0.tar.gz?os=linux&arch=x64"
PAYLOAD = b"the real installer"
SHA256 = hashlib.sha256(PAYLOAD).hexdigest()
PIN = PinnedDownload(download_url=URL, download_hash=SHA256)

posix = pytest.mark.skipif(
    os.name != "posix" or not shutil.which("bash"), reason="runs the POSIX install script"
)


def _script(body: str = 'cp "$CUA_DOWNLOAD_FILE" "$HOME/installed"\n') -> str:
    return (
        f"#!/bin/bash\nset -euo pipefail\n{download_block(PIN, 'linux')}cua_fetch_download\n{body}"
    )


# -- the manifest --------------------------------------------------------------


@pytest.mark.parametrize("value", [SHA256, SHA256.upper(), f"sha256:{SHA256}"])
def test_a_sha256_is_accepted(value):
    assert PinnedDownload(download_url=URL, download_hash=value).download_hash == SHA256


@pytest.mark.parametrize("value", ["", "abc", "g" * 64, f"md5:{SHA256}", SHA256 + "\n", SHA256[1:]])
def test_another_hash_is_refused(value):
    with pytest.raises(ValidationError, match="not a SHA-256"):
        PinnedDownload(download_url=URL, download_hash=value)


@pytest.mark.parametrize(
    "url", [None, "", "http://example.com/a", "https://example.com/a b", "https://e.com/a\nb"]
)
def test_a_hash_needs_an_https_url(url):
    with pytest.raises(ValidationError, match="https download_url"):
        PinnedDownload(download_url=url, download_hash=SHA256)


def test_an_install_method_has_the_same_rules():
    scripts = {"install_script": "i", "launch_script": "l", "test_file": "t"}
    assert InstallMethod(os="linux", **scripts).download_hash is None
    with pytest.raises(ValidationError, match="not a SHA-256"):
        InstallMethod(os="linux", download_url=URL, download_hash="abc", **scripts)


def test_the_pin_of_an_entry_is_the_one_of_its_os():
    entry = {"install_methods": {"linux": PIN.model_dump(), "macos": {"download_url": URL}}}
    assert pinned_download(entry, "linux") == PIN
    assert pinned_download(entry, "macos") is None
    assert pinned_download(entry, "windows") is None
    assert pinned_download({"name": "App"}, "linux") is None
    with pytest.raises(ValueError):
        pinned_download({"install_methods": {"linux": {"download_hash": SHA256}}}, "linux")


def test_every_pinned_app_of_the_catalog_checks_its_download():
    for manifest in APPS.glob("*/app.json"):
        entry = json.loads(manifest.read_text(encoding="utf-8"))
        for target_os in entry.get("install_methods") or {}:
            pin = pinned_download(entry, target_os)
            if pin:
                name = "install.ps1" if target_os == "windows" else "install.sh"
                script = (manifest.parent / target_os / name).read_text(encoding="utf-8")
                check_install_script(script, pin, target_os)


# -- the check in the sandbox --------------------------------------------------


def _run(tmp_path: Path, script: str, payload: bytes, tools: tuple[str, ...]):
    """Run ``script`` as cua-sandbox does, with a stub for the network."""
    home, tmp, bin_dir = tmp_path / "home", tmp_path / "tmp", tmp_path / "bin"
    for directory in (home, tmp, bin_dir):
        directory.mkdir()
    (tmp_path / "payload").write_bytes(payload)
    source = shlex.quote(str(tmp_path / "payload"))
    for name, flag in (("curl", "-o"), ("wget", "-O")):
        if name in tools:
            (bin_dir / name).write_text(
                f'#!/bin/sh\necho "{name} $*" >>"$HOME/log"\n'
                f'while [ $# -gt 1 ]; do [ "$1" = {flag} ] && out="$2"; shift; done\n'
                f'cp {source} "$out"\n'
            )
            (bin_dir / name).chmod(0o755)
    # Only the listed tools, whatever this machine has.
    for name in ("mktemp", "rm", "cp", *(t for t in tools if t not in ("curl", "wget"))):
        (bin_dir / name).symlink_to(shutil.which(name))
    env = {"PATH": str(bin_dir), "HOME": str(home), "TMPDIR": str(tmp)}
    done = subprocess.run(
        [shutil.which("bash"), "-c", script], capture_output=True, text=True, env=env
    )
    return done, home, tmp


HASHERS = [name for name in ("sha256sum", "shasum") if shutil.which(name)]


@posix
@pytest.mark.parametrize("hasher", HASHERS)
@pytest.mark.parametrize("fetcher", ["curl", "wget"])
def test_the_pinned_file_is_installed(tmp_path, fetcher, hasher):
    done, home, _ = _run(tmp_path, _script(), PAYLOAD, (fetcher, hasher))
    assert done.returncode == 0, done.stderr
    assert (home / "installed").read_bytes() == PAYLOAD
    (call,) = (home / "log").read_text().splitlines()
    assert URL in call and "/app-1.0.tar.gz" in call


@posix
@pytest.mark.parametrize("fail_fast", [True, False])
def test_another_file_stops_the_script(tmp_path, fail_fast):
    script = _script()
    if not fail_fast:
        script = script.replace("set -euo pipefail\n", "")
    done, home, tmp = _run(tmp_path, script, b"tampered", ("curl", HASHERS[0]))
    assert done.returncode == 1
    assert f"is not the pinned {SHA256}" in done.stderr
    assert not (home / "installed").exists()
    assert not [path for path in tmp.rglob("*") if path.is_file()]


@posix
@pytest.mark.parametrize("tools", [(HASHERS[0],) if HASHERS else (), ("curl",)])
def test_a_missing_tool_stops_the_script(tmp_path, tools):
    done, home, _ = _run(tmp_path, _script().replace("set -euo pipefail\n", ""), PAYLOAD, tools)
    assert done.returncode == 1
    assert not (home / "installed").exists()


@posix
def test_a_url_is_never_run_by_the_shell(tmp_path):
    url = "https://example.com/$(touch${IFS}$HOME/pwned)'`id`;x.zip"
    pin = PinnedDownload(download_url=url, download_hash=SHA256)
    script = f"{download_block(pin, 'linux')}cua_fetch_download\n"
    done, home, _ = _run(tmp_path, script, PAYLOAD, ("curl", HASHERS[0]))
    assert done.returncode == 0, done.stderr
    assert url in (home / "log").read_text()
    assert not (home / "pwned").exists()


def test_the_windows_block_checks_before_it_returns():
    block = download_block(PIN, "windows")
    steps = [URL, SHA256, "Invoke-WebRequest", "Get-FileHash", "-ne $Sha256", "exit 1"]
    steps.append("$script:CuaDownloadFile = $File")
    positions = [block.index(step) for step in steps]
    assert positions == sorted(positions)
    assert not re.search(r"@[A-Z0-9]+@", block)


@pytest.mark.skipif(not shutil.which("pwsh"), reason="needs PowerShell")
@pytest.mark.parametrize("payload", [PAYLOAD, b"tampered"])
def test_the_windows_block_runs(tmp_path, payload):
    (tmp_path / "payload").write_bytes(payload)
    stub = (
        "function Invoke-WebRequest { [CmdletBinding()] param($Uri, $OutFile, "
        f"[switch]$UseBasicParsing) Copy-Item '{tmp_path / 'payload'}' $OutFile }}\n"
    )
    script = f"{stub}{download_block(PIN, 'windows')}Get-CuaDownload\nGet-Content $CuaDownloadFile"
    done = subprocess.run(
        ["pwsh", "-NoProfile", "-Command", script],
        capture_output=True,
        text=True,
        env={**os.environ, "TEMP": str(tmp_path)},
    )
    if payload == PAYLOAD:
        assert done.returncode == 0 and PAYLOAD.decode() in done.stdout, done.stderr
    else:
        assert done.returncode == 1 and "is not the pinned" in done.stderr
        assert "tampered" not in done.stdout


# -- scripts that would skip the check -----------------------------------------


@pytest.mark.parametrize("target_os", ["linux", "macos", "windows"])
def test_a_script_with_the_block_passes(target_os):
    windows = target_os == "windows"
    use = (
        "Get-CuaDownload\ntar xf $CuaDownloadFile\n"
        if windows
        else 'cua_fetch_download\ntar xf "$CUA_DOWNLOAD_FILE"\n'
    )
    script = download_block(PIN, target_os) + use
    check_install_script(script, PIN, target_os)
    check_install_script(script.replace("\n", "\r\n"), PIN, target_os)


@pytest.mark.parametrize(
    ("script", "message"),
    [
        ("", "does not contain"),
        (f"curl -fsSL '{URL}' | tar xz\n", "does not contain"),
        (_script().replace(SHA256, "0" * 64), "does not contain"),
        (_script().replace("exit 1", "true"), "does not contain"),
        (_script().replace("\ncua_fetch_download\n", "\n"), "does not call"),
        (_script().replace("\ncua_fetch_download\n", "\n# cua_fetch_download\n"), "does not call"),
        (
            _script().replace("\ncua_fetch_download\n", "\ncua_fetch_download || true\n"),
            "does not call",
        ),
        (_script("tar xf other.tar.gz\n"), "does not install"),
        (_script(f"wget '{URL}'\ntar xf \"$CUA_DOWNLOAD_FILE\"\n"), "outside the pinned"),
    ],
)
def test_a_script_that_skips_the_check_is_refused(script, message):
    with pytest.raises(ValueError, match=message):
        check_install_script(script, PIN, "linux")


# -- the creator ---------------------------------------------------------------


@pytest.fixture
def creator(monkeypatch):
    """The creator with an agent that submits ``creator.script``; no model, no sandbox."""
    pytest.importorskip("claude_agent_sdk")
    from cua_sandbox_apps.pipeline import creator_agent

    prompts = []

    def submit_tool(result_holder, *args, pin, **kwargs):
        assert pin == PIN
        result_holder.append({"install_script": creator_agent.script})

    async def query(*, prompt, **kwargs):
        prompts.append(prompt)
        for message in ():
            yield message

    monkeypatch.setattr(creator_agent, "_make_submit_tool", submit_tool)
    monkeypatch.setattr(creator_agent, "make_sandbox_tools", lambda **kwargs: [])
    monkeypatch.setattr(creator_agent, "create_sdk_mcp_server", lambda **kwargs: {})
    monkeypatch.setattr(creator_agent, "query", query)
    monkeypatch.setattr(creator_agent, "prompts", prompts, raising=False)
    return creator_agent


def _create(creator, apps_dir, method):
    entry = {"id": "app", "name": "App", "install_methods": {"linux": method}}
    return asyncio.run(creator.create_app_installer(entry, "linux", apps_dir))


def test_the_creator_saves_only_a_script_with_the_check(creator, tmp_path):
    creator.script = f"curl -fsSL '{URL}' | tar xz\n"
    assert _create(creator, tmp_path, PIN.model_dump()) is None
    assert not (tmp_path / "app/linux/install.sh").exists()

    creator.script = _script()
    assert _create(creator, tmp_path, PIN.model_dump())
    assert (tmp_path / "app/linux/install.sh").read_text() == _script()
    assert all(download_block(PIN, "linux") in prompt for prompt in creator.prompts)


def test_the_creator_refuses_an_unusable_hash_before_writing(creator, tmp_path):
    with pytest.raises(ValueError, match="not a SHA-256"):
        _create(creator, tmp_path, {"download_url": URL, "download_hash": "abc"})
    assert list(tmp_path.iterdir()) == []


@pytest.mark.parametrize(
    "script", ["", f"curl -fsSL '{URL}' | tar xz\n", _script()], ids=["none", "piped", "checked"]
)
def test_submit_result_refuses_a_script_without_the_check(script):
    pytest.importorskip("claude_agent_sdk")
    from cua_sandbox_apps.pipeline import creator_agent

    submit = creator_agent._make_submit_tool([], None, "App", strict_install_verify=False, pin=PIN)
    result = {"sandbox_name": "sb", "install_exit_code": 0, "install_script": script}
    text = asyncio.run(submit.handler({"result": result}))["content"][0]["text"]
    assert text.startswith("CRITERIA NOT MET")
    assert ("PINNED DOWNLOAD" in text) == (script != _script())
