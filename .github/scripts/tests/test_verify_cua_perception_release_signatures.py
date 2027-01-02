"""The release gate for the macOS binaries inside a Cua Perception archive."""

from __future__ import annotations

import io
from pathlib import Path
import sys
import tarfile

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import verify_cua_perception_release_signatures as gate  # noqa: E402
from verify_cua_driver_release_signatures import CommandResult  # noqa: E402

TEAM = "YCK386LBJ7"
WORKER = "bin/cua-perception"
RUNTIME = "runtime/libonnxruntime.dylib"
MACHO = b"\xcf\xfa\xed\xfe" + b"\0" * 28


def details(team: str = TEAM, flags: str = "0x10000(runtime)") -> str:
    return (
        f"CodeDirectory v=20500 size=1 flags={flags} hashes=1+7 location=embedded\n"
        f"Authority=Developer ID Application: Example ({team})\n"
        f"TeamIdentifier={team}\n"
    )


def archive(root: Path, names: tuple[str, ...]) -> Path:
    path = root / "cua-perception-9.9.9-aarch64-apple-darwin.tar.gz"
    with tarfile.open(path, "w:gz") as package:
        for name, data in [*((name, MACHO) for name in names), ("models/a.onnx", b"model")]:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            package.addfile(info, io.BytesIO(data))
    return path


@pytest.mark.parametrize(
    ("names", "signatures", "unnotarized", "failure"),
    [
        ((WORKER, RUNTIME), {}, "", None),
        # What 0.2.4 shipped.
        ((WORKER, RUNTIME), {"cua-perception": details("x", "0x20002(adhoc,linker-signed)")}, "",
         "signature is ad hoc"),
        ((WORKER, RUNTIME), {"libonnxruntime.dylib": details("UBF8T346G9")}, "",
         "team identifier is not YCK386LBJ7"),
        ((WORKER, RUNTIME), {"cua-perception": details(flags="0x0(none)")}, "",
         "hardened runtime is not enabled"),
        ((WORKER, RUNTIME), {}, "libonnxruntime.dylib", "not notarized"),
        ((WORKER,), {}, "", f"{RUNTIME} is missing"),
        # A Mach-O file nobody listed is checked too.
        ((WORKER, RUNTIME, "runtime/extra"), {}, "extra", "runtime/extra: not notarized"),
    ],
)
def test_every_packaged_macho_must_be_signed_and_notarized(
    tmp_path: Path, names: tuple[str, ...], signatures: dict[str, str], unnotarized: str,
    failure: str | None,
) -> None:
    notarization_checks = []

    def run(argv) -> CommandResult:
        target = Path(argv[-1])
        if argv[0] == "tar":
            with tarfile.open(argv[2]) as package:
                package.extractall(argv[4])
            return CommandResult(0, "")
        assert argv[0] == "codesign"
        if "--check-notarization" in argv:
            assert "-R=notarized" in argv
            notarization_checks.append(target.name)
            return CommandResult(3 if target.name == unnotarized else 0, "")
        if "--verify" in argv:
            return CommandResult(0, "")
        return CommandResult(0, signatures.get(target.name, details()))

    report = gate.verify_archive(archive(tmp_path, names), run=run)

    if failure is None:
        assert report.failures == []
        assert sorted(notarization_checks) == ["cua-perception", "libonnxruntime.dylib"]
    else:
        assert len(report.failures) == 1 and failure in report.failures[0]


def test_an_unreadable_archive_fails(tmp_path: Path) -> None:
    broken = tmp_path / "broken.tar.gz"
    broken.write_bytes(b"not an archive")
    assert gate.main([str(broken)]) == 1
