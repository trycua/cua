"""Keep the jev-use released-Driver proof on macOS and Windows secret-free and user-shaped."""

from pathlib import Path

import yaml


ROOT = Path(__file__).resolve().parents[3]
WORKFLOW = ROOT / ".github/workflows/ci-jev-use.yml"
MIN_RELEASED_DRIVER_VERSION = (0, 30, 1)


def load() -> dict:
    return yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))


def job_text(name: str) -> str:
    """Return the raw YAML of one top-level job, so script bodies compare verbatim."""
    text = WORKFLOW.read_text(encoding="utf-8").split(f"\n  {name}:\n", 1)[1]
    lines = []
    for line in text.splitlines():
        if line and not line.startswith("    "):
            break
        lines.append(line)
    return "\n".join(lines)


def test_workflow_is_read_only_and_never_reads_secrets() -> None:
    workflow = load()
    assert workflow["permissions"] == {"contents": "read"}
    assert "secrets." not in WORKFLOW.read_text(encoding="utf-8")
    assert "pull_request_target" not in workflow[True]


def test_released_driver_jobs_use_the_canonical_installers() -> None:
    macos = job_text("released-driver-macos")
    windows = job_text("released-driver-windows")
    assert "https://cua.ai/driver/install.sh" in macos
    assert "cargo build" not in macos
    assert "https://cua.ai/driver/install.ps1" in windows
    assert "cargo build" not in windows


def test_released_driver_jobs_use_default_version_resolution_with_a_floor() -> None:
    jobs = load()["jobs"]
    for name in ("released-driver-macos", "released-driver-windows"):
        text = job_text(name)
        # No pin: the canonical installer's own resolution picks the release.
        assert "CUA_DRIVER_RS_VERSION" not in text, name
        assert "CUA_DRIVER_VERSION" not in text, name
        assert "-Release" not in text, name
        floor = jobs[name]["env"]["MIN_RELEASED_DRIVER_VERSION"]
        assert tuple(int(part) for part in floor.split(".")) >= MIN_RELEASED_DRIVER_VERSION, name
