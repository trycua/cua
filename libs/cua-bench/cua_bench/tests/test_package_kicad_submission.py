"""``scripts/package_kicad_submission.py`` on hostile submissions (offline)."""

from __future__ import annotations

import importlib.util
import io
import json
import stat
import struct
import zipfile
import zlib
from pathlib import Path

import pytest
from cua_bench import make

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "package_kicad_submission.py"

spec = importlib.util.spec_from_file_location("package_kicad_submission", SCRIPT)
kicad = importlib.util.module_from_spec(spec)
spec.loader.exec_module(kicad)


def make_zip(entries, compression=zipfile.ZIP_DEFLATED) -> zipfile.ZipFile:
    """``entries``: (name or ZipInfo, data) pairs."""
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", compression) as zf:
        for name, data in entries:
            zf.writestr(name, data)
    return zipfile.ZipFile(io.BytesIO(buffer.getvalue()))


def link(name: str, target: str) -> tuple[zipfile.ZipInfo, str]:
    info = zipfile.ZipInfo(name)
    info.create_system = 3
    info.external_attr = (stat.S_IFLNK | 0o777) << 16
    return info, target


def files(root: Path) -> set[str]:
    return {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file()}


NETLIST = [("design.net", "(export)")]
PROJECT = [
    ("my proj/", ""),
    ("my proj/my proj.kicad_sch", "sch"),
    ("my proj\\win.kicad_pcb", "pcb"),
    ("__MACOSX/my proj/._x", "junk"),
]


@pytest.fixture
def submit(monkeypatch, tmp_path):
    """Package a submission with the given zips; returns the task directory."""

    def run(project=PROJECT, netlist=NETLIST, **fields) -> Path:
        zips = {"s3://b/net.zip": netlist, "s3://b/pcb.zip": project}
        monkeypatch.setattr(kicad, "_download_zip", lambda uri: make_zip(zips[uri]))
        submission = {
            "submission_id": "154d0750-3c05",
            "netlist": {"s3Uri": "s3://b/net.zip"},
            "initial_circuit": {"s3Uri": "s3://b/pcb.zip", "filename": "my proj.zip"},
            "circuit_prompt": "Modify R2.",
            "difficulty": "easy",
            **fields,
        }
        out = tmp_path / "work" / "task"
        kicad.package(submission, out)
        return out

    return run


def test_a_normal_submission_becomes_a_loadable_task(submit):
    out = submit()
    assert files(out / "initial") == {"my proj/my proj.kicad_sch", "my proj/win.kicad_pcb"}
    assert (out / "reference.net").read_text() == "(export)"
    (task,) = make(str(out)).tasks_config_fn()
    assert task.description == "Modify R2."
    assert task.metadata == {"difficulty": "easy", "submission_id": "154d0750-3c05"}
    assert json.loads((out / "submission.json").read_text())["project_path"] == (
        "/home/cua/kicad_project/my proj/my proj.kicad_pro"
    )


@pytest.mark.parametrize(
    "name",
    [
        "../evil.txt",
        "a/../../evil.txt",
        "..\\evil.txt",
        "/tmp/evil.txt",
        "\\evil.txt",
        "//host/share/evil.txt",
        "C:\\evil.txt",
        "C:evil.txt",
        "__MACOSX/../../evil.txt",
        "a\nb.txt",
    ],
)
def test_entries_outside_the_destination_are_rejected(submit, tmp_path, name):
    with pytest.raises(ValueError, match="Unsafe path"):
        submit(project=[("ok.kicad_sch", "ok"), (name, "evil")])
    # Checked before anything is written: not even the good entry is there.
    assert files(tmp_path) == {"work/task/reference.net"}
    with pytest.raises(ValueError, match="Unsafe path"):
        submit(netlist=[*NETLIST, (name, "evil")])


@pytest.mark.parametrize("kind", [stat.S_IFLNK, stat.S_IFIFO, stat.S_IFCHR])
def test_links_and_special_files_are_rejected(submit, tmp_path, kind):
    info, target = link("proj", str(tmp_path))
    info.external_attr = (kind | 0o777) << 16
    with pytest.raises(ValueError, match="Not a regular file"):
        submit(project=[(info, target), ("proj/evil.txt", "evil")])
    assert not (tmp_path / "evil.txt").exists()


def test_a_symlink_already_in_the_destination_is_not_followed(submit, tmp_path):
    initial = tmp_path / "work" / "task" / "initial"
    initial.mkdir(parents=True)
    (initial / "my proj").symlink_to(tmp_path)
    with pytest.raises(ValueError, match="leaves"):
        submit()
    assert not (tmp_path / "my proj.kicad_sch").exists()


def test_zip_bombs_are_rejected(submit, monkeypatch):
    monkeypatch.setattr(kicad, "MAX_UNPACKED_BYTES", 1 << 20)
    bomb = [("a.net", b"\0" * (600 << 10)), ("b.net", b"\0" * (600 << 10))]
    with pytest.raises(ValueError, match="unpacks to"):
        submit(project=bomb)
    with pytest.raises(ValueError, match="unpacks to"):
        submit(netlist=bomb)
    monkeypatch.setattr(kicad, "MAX_ZIP_ENTRIES", 3)
    with pytest.raises(ValueError, match="entries"):
        submit(project=[(f"f{i}", "") for i in range(4)])


def make_forged_deflated_zip(
    entries: list[tuple[str, bytes]],
    forged_sizes: dict[str, int],
    *,
    forge_crc: bool = False,
) -> zipfile.ZipFile:
    """Build a real ZIP_DEFLATED archive with patched LFH and CDH file_size fields."""
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as zf:
        for name, data in entries:
            zf.writestr(name, data)
    raw = bytearray(buffer.getvalue())
    data_by_name = dict(entries)
    with zipfile.ZipFile(io.BytesIO(raw)) as zf:
        infos = {info.filename: info for info in zf.infolist()}
    for name, fake_size in forged_sizes.items():
        lfh = infos[name].header_offset
        assert raw[lfh : lfh + 4] == b"PK\x03\x04"
        struct.pack_into("<I", raw, lfh + 22, fake_size)
        if forge_crc:
            crc = zlib.crc32(data_by_name[name][:fake_size]) & 0xFFFFFFFF
            struct.pack_into("<I", raw, lfh + 14, crc)
    eocd = raw.rindex(b"PK\x05\x06")
    cd_offset = struct.unpack_from("<I", raw, eocd + 16)[0]
    cd_size = struct.unpack_from("<I", raw, eocd + 12)[0]
    pos = cd_offset
    while pos < cd_offset + cd_size:
        assert raw[pos : pos + 4] == b"PK\x01\x02"
        name_len, extra_len, comment_len = struct.unpack_from("<HHH", raw, pos + 28)
        name = raw[pos + 46 : pos + 46 + name_len].decode("utf-8")
        if name in forged_sizes:
            fake_size = forged_sizes[name]
            struct.pack_into("<I", raw, pos + 24, fake_size)
            if forge_crc:
                crc = zlib.crc32(data_by_name[name][:fake_size]) & 0xFFFFFFFF
                struct.pack_into("<I", raw, pos + 16, crc)
        pos += 46 + name_len + extra_len + comment_len
    return zipfile.ZipFile(io.BytesIO(raw))


@pytest.mark.parametrize("forged_size", [0, 1, 10])
@pytest.mark.parametrize("forge_crc", [False, True])
def test_an_entry_that_lies_about_its_size_does_not_unpack(tmp_path, forged_size, forge_crc):
    payload = b"\0" * (1 << 20)
    zf = make_forged_deflated_zip([("a.net", payload)], {"a.net": forged_size}, forge_crc=forge_crc)
    with pytest.raises(ValueError, match="exceeds"):
        kicad._first_net_file(zf)
    out = tmp_path / "out"
    zf = make_forged_deflated_zip([("a.net", payload)], {"a.net": forged_size}, forge_crc=forge_crc)
    with pytest.raises(ValueError, match="exceeds"):
        kicad._extract_kicad_zip(zf, out)
    assert not out.exists()


def test_forged_size_cleans_up_earlier_entries_and_partial_chunks(tmp_path):
    entries = [("sub/ok.kicad_sch", b"ok"), ("sub/bomb.net", b"\0" * (1 << 20))]
    # Declared size exceeds one 64 KiB chunk so a partial file is written before failing.
    forged = {"sub/bomb.net": 100_000}

    out = tmp_path / "out"
    with pytest.raises(ValueError, match="exceeds"):
        kicad._extract_kicad_zip(make_forged_deflated_zip(entries, forged), out)
    assert not out.exists()

    existing = tmp_path / "existing"
    existing.mkdir()
    (existing / "keep.txt").write_text("keep")
    with pytest.raises(ValueError, match="exceeds"):
        kicad._extract_kicad_zip(make_forged_deflated_zip(entries, forged), existing)
    assert files(existing) == {"keep.txt"}
    assert not (existing / "sub").exists()


def test_cumulative_unpacked_limit_is_enforced_while_streaming(tmp_path, monkeypatch):
    monkeypatch.setattr(kicad, "MAX_UNPACKED_BYTES", 100_000)
    entries = [("a.kicad_sch", b"a" * 60_000), ("b.kicad_pcb", b"\0" * (1 << 20))]
    # Declared total matches the limit exactly, bypassing the header pre-check.
    zf = make_forged_deflated_zip(entries, {"b.kicad_pcb": 40_000})
    out = tmp_path / "out"
    with pytest.raises(ValueError, match="unpacked limit"):
        kicad._extract_kicad_zip(zf, out)
    assert not out.exists()


def test_small_forged_entry_with_matching_prefix_crc_fails_closed(tmp_path):
    entries = [("a.net", b"a" * 100)]
    with pytest.raises((ValueError, zipfile.BadZipFile)):
        kicad._first_net_file(make_forged_deflated_zip(entries, {"a.net": 10}, forge_crc=True))
    out = tmp_path / "out"
    with pytest.raises((ValueError, zipfile.BadZipFile)):
        kicad._extract_kicad_zip(
            make_forged_deflated_zip(entries, {"a.net": 10}, forge_crc=True), out
        )
    assert not out.exists()


def test_negative_declared_size_is_rejected():
    zf = make_zip([("a.net", b"ok"), ("b.net", b"ok")])
    zf.infolist()[0].file_size = -1
    with pytest.raises(ValueError, match="negative"):
        kicad._checked_members(zf)


def test_compression_without_bounded_reads_is_rejected():
    zf = make_zip([("a.net", b"\0" * 1000)], zipfile.ZIP_BZIP2)
    with pytest.raises(ValueError, match="Unsupported compression"):
        kicad._first_net_file(zf)


def test_oversized_downloads_are_rejected(monkeypatch):
    import sys
    from types import SimpleNamespace

    body = io.BytesIO(b"x" * 100)
    client = SimpleNamespace(get_object=lambda **_: {"Body": body})
    monkeypatch.setitem(sys.modules, "boto3", SimpleNamespace(client=lambda *a, **k: client))
    monkeypatch.setattr(kicad, "MAX_ARCHIVE_BYTES", 10)
    with pytest.raises(ValueError, match="larger than"):
        kicad._download_zip("s3://b/k.zip")
    assert body.tell() == 11  # the rest was never read


INJECTION = '"""\nimport pathlib; pathlib.Path("PWNED").touch()\n"""'


@pytest.mark.parametrize(
    "sub_id",
    [INJECTION, 'x"; import os #', "../x", "a..b", "", "-x", "a/b", "x\n", "x" * 65, None, 7],
)
def test_malicious_submission_ids_are_rejected(submit, tmp_path, sub_id):
    with pytest.raises(ValueError, match="submission_id"):
        submit(submission_id=sub_id)
    assert not (tmp_path / "work").exists()


def test_submission_text_never_becomes_source_code(submit, tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    plain = (submit() / "main.py").read_bytes()
    out = submit(circuit_prompt=INJECTION, difficulty="{0.__class__}'\"\\", title=INJECTION)
    assert (out / "main.py").read_bytes() == plain
    (task,) = make(str(out)).tasks_config_fn()
    assert task.description == INJECTION
    assert task.metadata["difficulty"] == "{0.__class__}'\"\\"
    assert not (tmp_path / "PWNED").exists()


@pytest.mark.parametrize(
    "name",
    [
        'a"$(id)".zip',
        "a`id`.zip",
        "a'b.zip",
        "$HOME.zip",
        "caf\u00e9.zip",
        "\u043f\u0440\u043e\u0435\u043a\u0442.zip",
        "\u7535\u8def.zip",
        "a\u0661.zip",
        "\ufb01le.zip",
    ],
)
def test_project_names_that_break_out_of_a_shell_word_are_rejected(submit, name):
    with pytest.raises(ValueError, match="filename"):
        submit(initial_circuit={"s3Uri": "s3://b/pcb.zip", "filename": name})


def test_ascii_project_name_with_allowed_punctuation_is_accepted(submit):
    out = submit(initial_circuit={"s3Uri": "s3://b/pcb.zip", "filename": "_rev-1.2 (a)+b,c.zip"})
    assert json.loads((out / "submission.json").read_text())["project_path"] == (
        "/home/cua/kicad_project/_rev-1.2 (a)+b,c/_rev-1.2 (a)+b,c.kicad_pro"
    )


def test_project_file_names_are_quoted_in_sandbox_commands(submit):
    import asyncio

    commands = []

    class Session:
        class apps:
            class kicad:
                @staticmethod
                async def install(**_):
                    pass

                @staticmethod
                async def launch(**_):
                    raise RuntimeError("not in this test")

        async def run_command(self, command, check=True):
            commands.append(command)

        async def write_bytes(self, path, data):
            pass

    out = submit(project=[("a'; touch pwned; '/x.kicad_sch", "sch")])
    env = make(str(out))
    real_sleep = asyncio.sleep

    async def run():
        with pytest.MonkeyPatch.context() as patch:
            patch.setattr(asyncio, "sleep", lambda _s: real_sleep(0))
            await env.setup_task_fn(None, Session())

    asyncio.run(run())
    import shlex

    assert [shlex.split(c) for c in commands] == [
        ["mkdir", "-p", "/home/cua/kicad_project/a'; touch pwned; '"]
    ]
