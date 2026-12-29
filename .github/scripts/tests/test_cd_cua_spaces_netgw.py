# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Contract tests ensuring Windows Cua Spaces releases ship and verify cua-netgw.exe.

Regression guard for trycua/cua#9182: Windows Electron desktop builds previously
omitted `cua-netgw.exe` from `resources/native`, so Windows QEMU VMs could not
start under the secure network default.
"""

from __future__ import annotations

from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
SPACES_NATIVE = ROOT / ".github/actions/spaces-native/action.yml"
CD_SPACES = ROOT / ".github/workflows/cd-cua-spaces.yml"
CD_SPACES_BUILD = ROOT / ".github/workflows/cd-cua-spaces-build.yml"
INSTALL_LOCAL_PS1 = ROOT / "apps/cua-spaces-desktop/scripts/install-local.ps1"
SETUP_GO_PIN = "actions/setup-go@d35c59abb061a4a6fb18e82ac0862c26744d6ab5"


def _load_yaml(path: Path) -> dict:
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def test_spaces_native_action_sets_up_go_and_verifies_windows_netgw() -> None:
    action = _load_yaml(SPACES_NATIVE)
    steps = action["runs"]["steps"]

    go_steps = [(i, s) for i, s in enumerate(steps) if str(s.get("uses", "")).startswith("actions/setup-go@")]
    assert len(go_steps) == 1, f"expected 1 setup-go step in spaces-native, found {len(go_steps)}"
    go_i, go_step = go_steps[0]
    assert go_step["uses"] == SETUP_GO_PIN
    assert go_step["with"]["go-version-file"] == "libs/cua/netgw/go.mod"
    assert "startsWith(inputs.label, 'win32-')" in go_step["if"]
    assert "cache-hit != 'true'" in go_step["if"]

    build_i = next(i for i, s in enumerate(steps) if s.get("name") == "Build the native layer")
    assert go_i < build_i
    build_run = steps[build_i]["run"]
    assert 'gw="native/$LABEL/cua-netgw.exe"' in build_run
    assert 'test -f "$gw"' in build_run
    assert '"$gw" -version' in build_run
    assert "../../libs/cua/VERSION" in build_run


@pytest.mark.parametrize("workflow_path", [CD_SPACES, CD_SPACES_BUILD], ids=["cd-cua-spaces", "cd-cua-spaces-build"])
def test_windows_desktop_release_verifies_bundled_and_signed_netgw(workflow_path: Path) -> None:
    wf = _load_yaml(workflow_path)
    pkg = wf["jobs"]["electron-windows-pkg"]
    assert set(pkg["strategy"]["matrix"]["arch"]) == {"x64", "arm64"}

    verify_steps = [s for s in pkg["steps"] if s.get("name") == "Verify Authenticode and collect the assets"]
    assert len(verify_steps) == 1
    run = verify_steps[0]["run"]
    assert "dist/win-unpacked" in run
    assert "dist/win-arm64-unpacked" in run
    assert "resources/native/cua-netgw.exe" in run
    assert "Test-Path $netgw" in run
    assert "Get-Item $netgw" in run
    assert "Get-AuthenticodeSignature" in run


def test_windows_install_local_checks_and_stages_netgw() -> None:
    text = INSTALL_LOCAL_PS1.read_text(encoding="utf-8")
    assert "Test-Tool 'go'" in text
    assert "'cua-netgw.exe'" in text
    assert r"resources\native\cua-netgw.exe" in text
    assert r"bin\cua-netgw.exe" in text
