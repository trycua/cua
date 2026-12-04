"""The per-platform archives the SDK release attaches keep their programs executable.

`actions/download-artifact` drops file modes, so the publish job has to set the
executable bit again before it archives each `native-*` directory. A `cua`
extracted from `cua-<version>-<platform>.tar.gz` that is mode 0644 fails with
"Permission denied" (issue 5709).
"""

from __future__ import annotations

import subprocess
import tarfile
import zipfile
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[3]
WORKFLOW = ROOT / ".github/workflows/cd-cua-sdk.yml"


def archive_loop(start: str = "for d in dist/native-*; do") -> str:
    """Read a packaging loop from the release step."""
    steps = yaml.safe_load(WORKFLOW.read_text())["jobs"]["publish"]["steps"]
    run = next(s["run"] for s in steps if s.get("name") == "Attach artifacts to the release")
    lines = run[run.index(start) :].splitlines()
    loop = lines[: lines.index("done") + 1]
    return "\n".join(loop).replace("${{ needs.version.outputs.version }}", "9.9.9")


def test_native_archives_ship_executable_programs(tmp_path: Path) -> None:
    native = tmp_path / "dist" / "native-linux-arm64-gnu"
    native.mkdir(parents=True)
    for name in (
        "cua",
        "cua-spacesd-linux-aarch64",
        "cua-microvm-init",
        "libcua_sdk.so",
        "cua_node_runtime.node",
    ):
        path = native / name
        path.write_bytes(b"x")
        path.chmod(0o644)  # what download-artifact leaves behind
    (tmp_path / "release").mkdir()

    subprocess.run(["bash", "-eu", "-c", archive_loop()], cwd=tmp_path, check=True)

    with tarfile.open(tmp_path / "release" / "cua-9.9.9-linux-arm64-gnu.tar.gz") as tar:
        modes = {Path(m.name).name: m.mode & 0o777 for m in tar.getmembers() if m.isfile()}
    for program in ("cua", "cua-spacesd-linux-aarch64", "cua-microvm-init"):
        assert modes[program] == 0o755, (program, oct(modes[program]))
    # Libraries are not programs.
    assert modes["libcua_sdk.so"] == 0o644
    assert modes["cua_node_runtime.node"] == 0o644


def test_windows_cli_zips_require_the_matching_gateway(tmp_path: Path) -> None:
    for label in ("linux-x64-gnu", "linux-arm64-gnu", "darwin-arm64", "darwin-x64"):
        native = tmp_path / "dist" / f"native-{label}"
        native.mkdir(parents=True)
        (native / "cua").touch()
    for label, guest in (("x64", "x86_64"), ("arm64", "aarch64")):
        native = tmp_path / "dist" / f"native-win32-{label}-msvc"
        native.mkdir(parents=True)
        (native / "cua.exe").touch()
        (native / f"cua-spacesd-linux-{guest}").touch()
        (native / "cua-netgw.exe").write_text(label)
    (tmp_path / "release").mkdir()
    command = ["bash", "-eu", "-c", "VERSION=9.9.9\n" + archive_loop("for pair in linux-x64-gnu")]
    subprocess.run(command, cwd=tmp_path, check=True)
    for label in ("x64", "arm64"):
        with zipfile.ZipFile(tmp_path / "release" / f"cua-cli-9.9.9-windows-{label}.zip") as archive:
            assert archive.read("cua-netgw.exe") == label.encode()
    (tmp_path / "dist" / "native-win32-arm64-msvc" / "cua-netgw.exe").unlink()
    assert subprocess.run(command, cwd=tmp_path).returncode != 0
