"""publish-crates.sh asks crates.io what is already there before it uploads."""

from __future__ import annotations

import os
import re
import subprocess
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "publish-crates.sh"


def published(tmp_path: Path, *answers: str) -> tuple[subprocess.CompletedProcess[str], int]:
    """Runs the script's own `published` against a curl that gives `answers` in turn (the last one repeats)."""
    function = re.search(r"^published\(\) \{\n.*?^\}\n", SCRIPT.read_text(encoding="utf-8"), re.M | re.S).group(0)
    (tmp_path / "answers").write_text("\n".join(answers) + "\n")
    curl = tmp_path / "curl"
    curl.write_text(
        f'#!/usr/bin/env bash\ncd "{tmp_path}"\necho x >> calls\n'
        'n=$(wc -l < calls); a=$(sed -n "$((n))p" answers); [ -n "$a" ] || a=$(tail -1 answers)\n'
        'printf %s "$a"; [ "$a" != 000 ]\n'
    )
    curl.chmod(0o755)
    result = subprocess.run(
        ["bash", "-c", f'set -euo pipefail\nsleep() {{ :; }}\n{function}\nx="$(published cua-sdk 1.2.3)"\necho "$x"'],
        env={**os.environ, "PATH": f"{tmp_path}:{os.environ['PATH']}"},
        capture_output=True,
        text=True,
    )
    return result, len((tmp_path / "calls").read_text().splitlines())


@pytest.mark.parametrize(("code", "answer"), [("200", "yes"), ("404", "no")])
def test_crates_io_answers(tmp_path, code, answer):
    result, calls = published(tmp_path, code)
    assert (result.returncode, result.stdout.strip(), calls) == (0, answer, 1)


def test_a_brief_failure_is_asked_again(tmp_path):
    result, calls = published(tmp_path, "429", "000", "200")
    assert (result.returncode, result.stdout.strip(), calls) == (0, "yes", 3)


@pytest.mark.parametrize("code", ["403", "429", "503", "000"])
def test_no_answer_stops_the_publish(tmp_path, code):
    result, calls = published(tmp_path, code)
    assert result.returncode != 0 and result.stdout == "" and calls == 5
    assert "cannot tell whether cua-sdk 1.2.3 is on crates.io" in result.stderr
