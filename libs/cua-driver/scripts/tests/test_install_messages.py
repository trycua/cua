"""Exercise release installer diagnostics without downloading or installing a driver."""

import os
import subprocess
from pathlib import Path

import pytest

INSTALLER = Path(__file__).resolve().parents[1] / "_install-rust.sh"


@pytest.mark.skipif(os.name != "posix", reason="requires bash")
def test_unwritable_applications_hint_names_the_installed_cli(tmp_path: Path) -> None:
    source = INSTALLER.read_text(encoding="utf-8")
    start = source.index('if [[ ! -w "/Applications" ]]')
    end = source.index("    if ! command -v codesign", start)
    guard = source[start:end].replace('"/Applications"', '"$1"')
    script = 'err() { echo "$*" >&2; }\n' + guard
    result = subprocess.run(
        ["bash", "-c", script, "install", tmp_path / "Applications"],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 1
    assert "`cua-driver mcp`" in result.stderr
