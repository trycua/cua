"""
Package a DaaS KiCad submission JSON into a self-contained cb task folder.

Usage:
    python package_kicad_submission.py <submission.json> --output <output_dir>

The submission JSON must contain:
    - submission_id
    - circuit_pcb_file.s3Uri
    - netlist.s3Uri
    - circuit_prompt  (used as task description)
    - difficulty
"""

from __future__ import annotations

import argparse
import copy
import io
import json
import re
import stat
import zipfile
from pathlib import Path, PurePosixPath

# Patterns to skip when extracting KiCad zips
_SKIP_PREFIXES = ("__MACOSX", "._", "_autosave-", "#auto_saved_files#", "~")
_SKIP_SUFFIXES = ("-backups", ".DS_Store")

_REMOTE_PROJECT_DIR = "/home/cua/kicad_project"

# Submissions are untrusted. KiCad projects are a few MB; these stop zip bombs.
MAX_ARCHIVE_BYTES = 100 * 1024**2
MAX_UNPACKED_BYTES = 500 * 1024**2
MAX_ZIP_ENTRIES = 10_000
_CHUNK_SIZE = 64 * 1024

_SUBMISSION_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
# Ends up in a shell command in the sandbox: no quotes, "$", backticks or "/".
_PROJECT_NAME = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_ .()+,-]{0,127}")

# Written as is: everything that comes from the submission is read from
# submission.json at run time, never formatted into source code.
_MAIN_PY = '''\
"""Auto-generated cb task for a KiCad submission (see submission.json)."""
from __future__ import annotations

import asyncio
import json
import shlex
from pathlib import Path

import cua_bench as cb

_HARNESS_DIR = Path(__file__).parent
_SUBMISSION = json.loads((_HARNESS_DIR / "submission.json").read_text(encoding="utf-8"))
_SUBMISSION_ID = _SUBMISSION["submission_id"]
_REMOTE_PROJECT_DIR = "/home/cua/kicad_project"


@cb.tasks_config
def tasks() -> list[cb.Task]:
    return [
        cb.Task(
            description=_SUBMISSION["circuit_prompt"],
            metadata={"difficulty": _SUBMISSION["difficulty"], "submission_id": _SUBMISSION_ID},
        )
    ]


@cb.setup_task(split="train")
async def start(task_cfg: cb.Task, session: cb.DesktopSession) -> None:
    await session.apps.kicad.install(with_shortcut=True)

    initial_dir = _HARNESS_DIR / "initial"
    for local_path in sorted(initial_dir.rglob("*")):
        if not local_path.is_file():
            continue
        rel = local_path.relative_to(initial_dir)
        remote_path = f"{_REMOTE_PROJECT_DIR}/{rel.as_posix()}"
        remote_dir = f"{_REMOTE_PROJECT_DIR}/{rel.parent.as_posix()}"
        await session.run_command(f"mkdir -p {shlex.quote(remote_dir)}", check=False)
        await session.write_bytes(remote_path, local_path.read_bytes())

    try:
        await session.apps.kicad.launch(project_path=_SUBMISSION["project_path"])
    except Exception:
        pass
    await asyncio.sleep(5)


@cb.solve_task(split="train")
async def solve(task_cfg: cb.Task, session: cb.DesktopSession) -> None:
    """Oracle solver: upload reference.net directly to the expected output path."""
    await session.run_command(f"mkdir -p {_REMOTE_PROJECT_DIR}", check=False)
    await session.write_bytes(
        f"{_REMOTE_PROJECT_DIR}/output.net",
        (_HARNESS_DIR / "reference.net").read_bytes(),
    )


@cb.evaluate_task(split="train")
async def evaluate(task_cfg: cb.Task, session: cb.DesktopSession) -> float:
    from cua_bench.netlist_compare import (
        compare_kicad_netlists,
        load_reference_netlist,
    )

    reference = load_reference_netlist(_HARNESS_DIR / "reference.net", _HARNESS_DIR)

    # Try common netlist output locations first
    candidate_paths = [
        f"{_REMOTE_PROJECT_DIR}/{_SUBMISSION_ID}.net",
        f"{_REMOTE_PROJECT_DIR}/output.net",
    ]
    for path in candidate_paths:
        result = await session.run_command(f"cat {shlex.quote(path)}", check=False)
        candidate = result.get("stdout", "")
        if candidate.strip():
            return compare_kicad_netlists(candidate, reference)

    # Search for any .net file in the project dir
    result = await session.run_command(
        f"find {_REMOTE_PROJECT_DIR} -name '*.net' | head -1", check=False
    )
    net_path = result.get("stdout", "").strip()
    if net_path:
        result = await session.run_command(f"cat {shlex.quote(net_path)}", check=False)
        candidate = result.get("stdout", "")
        if candidate.strip():
            return compare_kicad_netlists(candidate, reference)

    # Fall back: agent edited schematic without exporting — use kicad-cli to generate netlist
    result = await session.run_command(
        f"find {_REMOTE_PROJECT_DIR} -name '*.kicad_sch' | head -1", check=False
    )
    sch_path = result.get("stdout", "").strip()
    if sch_path:
        out_net = "/tmp/kicad_eval_output.net"
        await session.run_command(
            f"kicad-cli sch export netlist {shlex.quote(sch_path)} -o {out_net}",
            check=False,
        )
        result = await session.run_command(f"cat {out_net}", check=False)
        candidate = result.get("stdout", "")
        if candidate.strip():
            return compare_kicad_netlists(candidate, reference)

    return 0.0
'''


def _should_skip(name: str) -> bool:
    parts = name.replace("\\", "/").split("/")
    for part in parts:
        if any(part.startswith(p) for p in _SKIP_PREFIXES):
            return True
        if any(part.endswith(s) for s in _SKIP_SUFFIXES):
            return True
    return False


def _member_path(info: zipfile.ZipInfo) -> PurePosixPath:
    """The relative path a zip entry extracts to; ValueError when it is unsafe."""
    # orig_filename: ZipInfo cuts filename at a NUL byte.
    name = info.orig_filename.replace("\\", "/")
    parts = [part for part in name.split("/") if part not in ("", ".")]
    if name.startswith("/") or ".." in parts or not parts:
        raise ValueError(f"Unsafe path in zip: {info.orig_filename!r}")
    # A colon is a drive prefix or an alternate data stream on Windows.
    if ":" in name or any(ord(char) < 32 for char in name):
        raise ValueError(f"Unsafe path in zip: {info.orig_filename!r}")
    # The Unix mode, when the archiver recorded one.
    if stat.S_IFMT(info.external_attr >> 16) not in (0, stat.S_IFREG, stat.S_IFDIR):
        raise ValueError(f"Not a regular file in zip: {info.orig_filename!r}")
    # zipfile bounds the memory it unpacks into for these methods only.
    if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
        raise ValueError(f"Unsupported compression in zip: {info.orig_filename!r}")
    return PurePosixPath(*parts)


def _checked_members(zf: zipfile.ZipFile) -> list[tuple[zipfile.ZipInfo, PurePosixPath]]:
    """The files of ``zf`` to use, after checking every entry of it."""
    infos = zf.infolist()
    if len(infos) > MAX_ZIP_ENTRIES:
        raise ValueError(f"Zip has {len(infos)} entries (limit {MAX_ZIP_ENTRIES})")
    if any(info.file_size < 0 for info in infos):
        raise ValueError("Zip entry has negative size")
    # Declared sizes are a fast pre-check; readers also cap actual decompressed bytes.
    total = sum(info.file_size for info in infos)
    if total > MAX_UNPACKED_BYTES:
        raise ValueError(f"Zip unpacks to {total} bytes (limit {MAX_UNPACKED_BYTES})")
    members = [(info, _member_path(info)) for info in infos]
    return [
        (info, path)
        for info, path in members
        if not info.orig_filename.endswith(("/", "\\")) and not _should_skip(path.as_posix())
    ]


def _download_zip(s3_uri: str) -> zipfile.ZipFile:
    import boto3  # the "packaging" extra

    s3 = boto3.client("s3", region_name="us-west-2")
    bucket, key = s3_uri.replace("s3://", "").split("/", 1)
    obj = s3.get_object(Bucket=bucket, Key=key)
    data = obj["Body"].read(MAX_ARCHIVE_BYTES + 1)
    if len(data) > MAX_ARCHIVE_BYTES:
        raise ValueError(f"{s3_uri} is larger than {MAX_ARCHIVE_BYTES} bytes")
    return zipfile.ZipFile(io.BytesIO(data))


def _open_for_size_check(zf: zipfile.ZipFile, info: zipfile.ZipInfo):
    """Open ``info`` with slack past ``file_size`` so forged headers fail closed.

    Newer CPython truncates ``ZipExtFile`` reads at ``info.file_size`` (silently
    if CRC-32 matches the prefix) while older releases ignore it; callers still
    enforce both ``info.file_size`` and ``MAX_UNPACKED_BYTES`` explicitly.
    """
    probe = copy.copy(info)
    probe.file_size = info.file_size + _CHUNK_SIZE
    return zf.open(probe)


def _mkdir_tracked(directory: Path, created_dirs: list[Path]) -> None:
    missing: list[Path] = []
    current = directory
    while not current.exists():
        missing.append(current)
        if current.parent == current:
            break
        current = current.parent
    directory.mkdir(parents=True, exist_ok=True)
    created_dirs.extend(reversed(missing))


def _first_net_file(zf: zipfile.ZipFile) -> bytes:
    for info, path in _checked_members(zf):
        if path.suffix == ".net":
            limit = min(info.file_size, MAX_UNPACKED_BYTES)
            buf = bytearray()
            with _open_for_size_check(zf, info) as src:
                while len(buf) < limit:
                    chunk = src.read(min(_CHUNK_SIZE, limit - len(buf)))
                    if not chunk:
                        break
                    buf.extend(chunk)
                if len(buf) > limit or src.read(1):
                    raise ValueError(
                        f"Zip entry {info.orig_filename!r} exceeds declared size {info.file_size}"
                    )
            return bytes(buf)
    raise ValueError("No .net file found in netlist zip")


def _extract_kicad_zip(zf: zipfile.ZipFile, dest: Path) -> None:
    members = _checked_members(zf)
    created_dirs: list[Path] = []
    written_files: list[Path] = []
    unpacked_total = 0
    try:
        root = dest.resolve()
        _mkdir_tracked(root, created_dirs)
        for info, path in members:
            # Resolved, so a symlink already in dest cannot redirect the write.
            out = (root / path).resolve()
            if out == root or not out.is_relative_to(root):
                raise ValueError(f"Zip entry leaves {dest}: {info.orig_filename!r}")
            _mkdir_tracked(out.parent, created_dirs)
            entry_bytes = 0
            with _open_for_size_check(zf, info) as src, out.open("wb") as dst:
                written_files.append(out)
                while True:
                    remaining = min(
                        info.file_size - entry_bytes, MAX_UNPACKED_BYTES - unpacked_total
                    )
                    chunk = src.read(min(_CHUNK_SIZE, remaining + 1))
                    if not chunk:
                        break
                    entry_bytes += len(chunk)
                    unpacked_total += len(chunk)
                    if unpacked_total > MAX_UNPACKED_BYTES:
                        raise ValueError(f"Zip exceeds unpacked limit ({MAX_UNPACKED_BYTES} bytes)")
                    if entry_bytes > info.file_size:
                        raise ValueError(
                            f"Zip entry {info.orig_filename!r} exceeds declared size "
                            f"{info.file_size}"
                        )
                    dst.write(chunk)
    except BaseException:
        for file_path in reversed(written_files):
            file_path.unlink(missing_ok=True)
        for dir_path in reversed(created_dirs):
            try:
                dir_path.rmdir()
            except OSError:
                pass
        raise


def _submission_id(submission: dict) -> str:
    sub_id = submission["submission_id"]
    if not isinstance(sub_id, str) or not _SUBMISSION_ID.fullmatch(sub_id) or ".." in sub_id:
        raise ValueError(
            f"Invalid submission_id {sub_id!r}: use 1 to 64 letters, digits, '.', '_' or '-', "
            "starting with a letter or digit"
        )
    return sub_id


def _project_path(filename: str) -> str:
    """The remote .kicad_pro path (the zip's stem names the folder and project)."""
    stem = Path(filename).stem  # e.g. "kicad_555timer_circuit"
    if not _PROJECT_NAME.fullmatch(stem):
        raise ValueError(f"Invalid initial_circuit filename {filename!r}")
    return f"{_REMOTE_PROJECT_DIR}/{stem}/{stem}.kicad_pro"


def package(submission: dict, output_dir: Path) -> None:
    sub_id = _submission_id(submission)
    initial_circuit = submission.get("initial_circuit")
    pcb_uri = initial_circuit["s3Uri"] if initial_circuit else None
    netlist_uri = submission["netlist"]["s3Uri"]
    description = submission.get("circuit_prompt", "").strip()
    difficulty = submission.get("difficulty", "unknown")
    project_path = _project_path(initial_circuit["filename"]) if initial_circuit else None

    output_dir.mkdir(parents=True, exist_ok=True)

    # Download and extract netlist → reference.net
    print(f"  Downloading netlist: {netlist_uri}")
    netlist_zip = _download_zip(netlist_uri)
    reference_net = _first_net_file(netlist_zip)
    (output_dir / "reference.net").write_bytes(reference_net)

    # Download and extract PCB files → initial/ (empty for start-from-scratch tasks)
    if pcb_uri:
        print(f"  Downloading PCB: {pcb_uri}")
        pcb_zip = _download_zip(pcb_uri)
        _extract_kicad_zip(pcb_zip, output_dir / "initial")
    else:
        print("  No initial circuit (start from scratch)")
        (output_dir / "initial").mkdir(parents=True, exist_ok=True)

    # main.py reads the submission, with the values derived above, from here.
    metadata = {
        **submission,
        "submission_id": sub_id,
        "circuit_prompt": description,
        "difficulty": difficulty,
        "project_path": project_path,
    }
    (output_dir / "submission.json").write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    (output_dir / "main.py").write_text(_MAIN_PY, encoding="utf-8")

    print(f"  → {output_dir}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("submission_json", help="Path to submission JSON file")
    parser.add_argument("--output", required=True, help="Output directory")
    args = parser.parse_args()

    submission = json.loads(Path(args.submission_json).read_text())
    package(submission, Path(args.output))


if __name__ == "__main__":
    main()
