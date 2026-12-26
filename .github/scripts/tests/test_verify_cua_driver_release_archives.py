from __future__ import annotations

from io import BytesIO
from pathlib import Path
import tarfile
import zipfile

import pytest
import verify_cua_driver_release_archives as archive_verifier

from verify_cua_driver_release_archives import (
    ArchiveContract,
    ContractError,
    release_contracts,
    verify_release_archives,
)


VERSION = "9.8.7"


def _payload(contract: ArchiveContract, name: str) -> bytes:
    if name in contract.binary_members:
        magic = {
            "elf": b"\x7fELF",
            "pe": b"MZ",
            "mach-o": b"\xca\xfe\xba\xbe",
        }[contract.binary_format]
        return magic + f" binary payload for {name}".encode()
    return f"payload for {name}".encode()


def _write_tar(path: Path, contract: ArchiveContract) -> None:
    with tarfile.open(path, "w:gz") as archive:
        for name in contract.members:
            payload = _payload(contract, name)
            info = tarfile.TarInfo(name)
            info.size = len(payload)
            info.mode = 0o755 if name in contract.executable_members else 0o644
            archive.addfile(info, BytesIO(payload))


def _write_zip(path: Path, contract: ArchiveContract) -> None:
    with zipfile.ZipFile(path, "w") as archive:
        for name in contract.members:
            archive.writestr(name, _payload(contract, name))


def _rewrite_with_extra_member(
    path: Path, contract: ArchiveContract, name: str, payload: bytes = b"optional payload"
) -> None:
    if path.name.endswith(".tar.gz"):
        with tarfile.open(path, "w:gz") as archive:
            for member_name in dict.fromkeys((*contract.members, name)):
                member_payload = (
                    payload if member_name == name else _payload(contract, member_name)
                )
                info = tarfile.TarInfo(member_name)
                info.size = len(member_payload)
                info.mode = 0o755 if member_name in contract.executable_members else 0o644
                archive.addfile(info, BytesIO(member_payload))
    else:
        with zipfile.ZipFile(path, "w") as archive:
            for member_name in dict.fromkeys((*contract.members, name)):
                member_payload = (
                    payload if member_name == name else _payload(contract, member_name)
                )
                archive.writestr(member_name, member_payload)


def _write_valid_release(root: Path) -> tuple[ArchiveContract, ...]:
    contracts = release_contracts(VERSION)
    for contract in contracts:
        path = root / contract.filename
        if path.name.endswith(".tar.gz"):
            _write_tar(path, contract)
        else:
            _write_zip(path, contract)
    return contracts


def test_complete_release_archive_set_passes(tmp_path: Path) -> None:
    contracts = _write_valid_release(tmp_path)

    verified = verify_release_archives(tmp_path, VERSION)

    assert len(verified) == len(contracts) == 20


@pytest.mark.parametrize(
    ("archive_suffix", "sdk_member"),
    (
        ("linux-x86_64-cli.tar.gz", "libcua_driver_sdk.so"),
        ("windows-x86_64-cli.zip", f"cua-driver-rs-{VERSION}-windows-x86_64-cli/cua_driver_sdk.dll"),
        ("darwin-arm64-cli.tar.gz", f"cua-driver-rs-{VERSION}-darwin-arm64-cli/libcua_driver_sdk.dylib"),
    ),
)
def test_slim_cli_archives_reject_bundled_sdk_libraries(
    tmp_path: Path, archive_suffix: str, sdk_member: str
) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(contract for contract in contracts if contract.filename.endswith(archive_suffix))
    _rewrite_with_extra_member(tmp_path / target.filename, target, sdk_member)

    with pytest.raises(ContractError, match=rf"contains unexpected member {sdk_member}"):
        verify_release_archives(tmp_path, VERSION)


def test_missing_cursor_theme_fails_with_archive_and_member(
    tmp_path: Path,
) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract for contract in contracts if contract.filename.endswith("darwin-universal.tar.gz")
    )
    missing = (
        f"cua-driver-rs-{VERSION}-darwin-universal/CuaDriver.app/Contents/MacOS/cua-cursor-theme"
    )
    broken = ArchiveContract(
        target.filename,
        tuple(member for member in target.members if member != missing),
        tuple(member for member in target.executable_members if member != missing),
        target.optional_members,
        tuple(member for member in target.binary_members if member != missing),
        target.binary_format,
    )
    _write_tar(tmp_path / target.filename, broken)

    with pytest.raises(ContractError, match=rf"{target.filename} is missing {missing}"):
        verify_release_archives(tmp_path, VERSION)


def test_missing_launch_helper_fails_with_archive_and_member(
    tmp_path: Path,
) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract for contract in contracts if contract.filename.endswith("darwin-arm64-cli.tar.gz")
    )
    missing = (
        f"cua-driver-rs-{VERSION}-darwin-arm64-cli/CuaDriver.app/Contents/Helpers/cua-launch-helper"
    )
    broken = ArchiveContract(
        target.filename,
        tuple(member for member in target.members if member != missing),
        tuple(member for member in target.executable_members if member != missing),
        target.optional_members,
        tuple(member for member in target.binary_members if member != missing),
        target.binary_format,
    )
    _write_tar(tmp_path / target.filename, broken)

    with pytest.raises(ContractError, match=rf"{target.filename} is missing {missing}"):
        verify_release_archives(tmp_path, VERSION)


def test_missing_archive_fails_closed(tmp_path: Path) -> None:
    contracts = _write_valid_release(tmp_path)
    missing = contracts[0].filename
    (tmp_path / missing).unlink()

    with pytest.raises(ContractError, match=rf"missing release archive: {missing}"):
        verify_release_archives(tmp_path, VERSION)


def test_non_executable_unix_binary_fails_closed(tmp_path: Path) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract
        for contract in contracts
        if contract.filename.endswith("linux-x86_64-binary.tar.gz")
    )
    broken = ArchiveContract(
        target.filename,
        target.members,
        optional_members=target.optional_members,
        binary_members=target.binary_members,
        binary_format=target.binary_format,
    )
    _write_tar(tmp_path / target.filename, broken)

    with pytest.raises(
        ContractError,
        match=rf"{target.filename} contains non-executable member cua-driver",
    ):
        verify_release_archives(tmp_path, VERSION)


@pytest.mark.parametrize(
    ("archive_suffix", "member", "reason"),
    (
        ("linux-x86_64-binary.tar.gz", "cua-perception", "cua-perception worker"),
        ("darwin-universal.tar.gz", "models/detector.onnx", "model directory"),
        ("linux-arm64-binary.tar.gz", "detector.onnx", "model payload"),
        ("windows-x86_64.zip", "onnxruntime.dll", "ONNX Runtime"),
        ("windows-arm64-binary.zip", "signed-catalog.json", "extension catalog"),
    ),
)
def test_optional_perception_payload_fails_closed(
    tmp_path: Path, archive_suffix: str, member: str, reason: str
) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(contract for contract in contracts if contract.filename.endswith(archive_suffix))
    _rewrite_with_extra_member(tmp_path / target.filename, target, member)

    # The payload guard, not the generic unexpected-member check, must reject it.
    with pytest.raises(ContractError) as error:
        verify_release_archives(tmp_path, VERSION)
    assert str(error.value) == (
        f"{target.filename} contains forbidden optional perception payload ({reason}): {member}"
    )


def test_agpl_notice_content_fails_closed(tmp_path: Path) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract for contract in contracts if contract.filename.endswith("linux-arm64.tar.gz")
    )
    member = f"cua-driver-rs-{VERSION}-linux-arm64/LICENSE"
    _rewrite_with_extra_member(
        tmp_path / target.filename,
        target,
        member,
        b"GNU AFFERO GENERAL PUBLIC LICENSE Version 3",
    )

    with pytest.raises(ContractError, match=rf"\(AGPL notice\): {member}"):
        verify_release_archives(tmp_path, VERSION)


def test_unrecognized_member_fails_closed(tmp_path: Path) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract for contract in contracts if contract.filename.endswith("darwin-universal-binary.tar.gz")
    )
    _rewrite_with_extra_member(
        tmp_path / target.filename,
        target,
        "debug-symbols.txt",
    )

    with pytest.raises(ContractError, match="contains unexpected member debug-symbols.txt"):
        verify_release_archives(tmp_path, VERSION)


def test_binary_linkage_marker_fails_closed(tmp_path: Path) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract for contract in contracts if contract.filename.endswith("linux-x86_64-binary.tar.gz")
    )
    _rewrite_with_extra_member(
        tmp_path / target.filename,
            ArchiveContract(
                target.filename,
                tuple(member for member in target.members if member != "cua-driver"),
                target.executable_members,
            binary_members=tuple(
                member for member in target.binary_members if member != "cua-driver"
            ),
            binary_format=target.binary_format,
        ),
        "cua-driver",
        b"\x7fELF linked libonnxruntime.so",
    )

    with pytest.raises(ContractError, match="binary links or vendors optional perception runtime"):
        verify_release_archives(tmp_path, VERSION)


def test_binary_format_fails_closed(tmp_path: Path) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract for contract in contracts if contract.filename.endswith("windows-x86_64-binary.zip")
    )
    _rewrite_with_extra_member(
        tmp_path / target.filename,
        ArchiveContract(
            target.filename,
            tuple(member for member in target.members if member != "cua-driver.exe"),
            binary_members=tuple(
                member for member in target.binary_members if member != "cua-driver.exe"
            ),
            binary_format=target.binary_format,
        ),
        "cua-driver.exe",
        b"not a PE binary",
    )

    with pytest.raises(ContractError, match="member is not pe binary"):
        verify_release_archives(tmp_path, VERSION)


def test_oversized_binary_fails_closed(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    contracts = _write_valid_release(tmp_path)
    target = next(
        contract for contract in contracts if contract.filename.endswith("linux-x86_64-binary.tar.gz")
    )
    monkeypatch.setattr(archive_verifier, "MAX_BINARY_SIZE", 8)

    with pytest.raises(ContractError, match="binary exceeds 8 bytes"):
        verify_release_archives(tmp_path, VERSION)


def test_oversized_archive_fails_closed(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    contracts = _write_valid_release(tmp_path)
    target = contracts[0]
    monkeypatch.setattr(archive_verifier, "MAX_ARCHIVE_UNCOMPRESSED_SIZE", 8)

    with pytest.raises(ContractError, match=rf"{target.filename} uncompressed payload is too large"):
        verify_release_archives(tmp_path, VERSION)
