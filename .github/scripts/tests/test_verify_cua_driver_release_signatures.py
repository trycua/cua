"""Contract tests for the Cua Driver release signature gate.

The fake tool runner below reproduces the real outputs of codesign, spctl,
stapler, and Get-AuthenticodeSignature observed on the published 0.28.2
(notarized) and 0.28.3 (unsigned CuaDriver.app, #4109) archives.
"""

from __future__ import annotations

import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import zipfile

import pytest

import verify_cua_driver_release_signatures as gate
from verify_cua_driver_release_signatures import CommandResult, main, verify_macos, verify_windows


VERSION = "1.2.3"
TEAM = "YCK386LBJ7"
SIGNED_DETAILS = f"""Executable=/x
Identifier=com.trycua.driver
CodeDirectory v=20500 size=62557 flags=0x10000(runtime) hashes=1944+7 location=embedded
Authority=Developer ID Application: Cua AI, Inc. ({TEAM})
Authority=Developer ID Certification Authority
Authority=Apple Root CA
TeamIdentifier={TEAM}
"""
SIGNED_HELPER_DETAILS = f"""Executable=/x
Identifier=com.trycua.driver.launch-helper
CodeDirectory v=20500 size=62557 flags=0x12000(library-validation,runtime) hashes=1944+7 location=embedded
Authority=Developer ID Application: Cua AI, Inc. ({TEAM})
Authority=Developer ID Certification Authority
Authority=Apple Root CA
TeamIdentifier={TEAM}
"""
ADHOC_DETAILS = """Identifier=cua_driver-98a9f20745f8bdbc
CodeDirectory v=20400 size=264984 flags=0x20002(adhoc,linker-signed) hashes=8277+0 location=embedded
TeamIdentifier=not set
"""
ACCEPTED = f"""x: accepted
source=Notarized Developer ID
origin=Developer ID Application: Cua AI, Inc. ({TEAM})
"""


def _add(tar: tarfile.TarFile, name: str, data: bytes = b"\xcf\xfa\xed\xfe") -> None:
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mode = 0o755
    tar.addfile(info, io.BytesIO(data))


STANDALONE_MACHO = (
    "cua-driver",
    "libcua_driver_sdk.dylib",
    "cua_driver_node_runtime.node",
)


def make_darwin_artifacts(root: Path, version: str = VERSION, *, omit: str = "") -> Path:
    root.mkdir(parents=True, exist_ok=True)
    for label in ("darwin-arm64", "darwin-x86_64", "darwin-universal"):
        stage = f"cua-driver-rs-{version}-{label}"
        with tarfile.open(root / f"{stage}.tar.gz", "w:gz") as tar:
            for name in STANDALONE_MACHO:
                if name != omit:
                    _add(tar, f"{stage}/{name}")
            if omit != "CuaDriver.app":
                _add(tar, f"{stage}/CuaDriver.app/Contents/Info.plist", b"<plist/>")
                _add(tar, f"{stage}/CuaDriver.app/Contents/MacOS/cua-driver")
                if omit != "cua-launch-helper":
                    _add(tar, f"{stage}/CuaDriver.app/Contents/Helpers/cua-launch-helper")
    with tarfile.open(root / f"cua-driver-rs-{version}-darwin-universal-binary.tar.gz", "w:gz") as tar:
        for name in STANDALONE_MACHO:
            if name != omit:
                _add(tar, name)
    return root


class FakeMacTools:
    """codesign/spctl/stapler outputs for a signed, ad hoc, or partially valid release."""

    def __init__(
        self,
        *,
        signed: bool = True,
        notarized: bool = True,
        stapled: bool = True,
        adhoc_names: tuple[str, ...] = (),
        unsigned_names: tuple[str, ...] = (),
        unnotarized_names: tuple[str, ...] = (),
        team: str = TEAM,
        requirement: str | None = None,
        helper_entitlements: str = "",
    ) -> None:
        self.signed = signed
        self.unsigned_names = unsigned_names
        self.unnotarized_names = unnotarized_names
        self.notarized = notarized
        self.stapled = stapled
        self.adhoc_names = adhoc_names
        self.team = team
        self.requirement = requirement
        self.helper_entitlements = helper_entitlements
        self.calls: list[list[str]] = []
        self.unregistered: list[tuple[str, Path, bool]] = []

    def __call__(self, argv) -> CommandResult:
        argv = list(argv)
        self.calls.append(argv)
        tool, target = argv[0], Path(argv[-1])
        if tool == "tar":
            with tarfile.open(argv[2]) as tar:
                tar.extractall(argv[4])
            return CommandResult(0, "")
        if tool == gate.LSREGISTER:
            # The bundle must still be on disk when it is unregistered.
            self.unregistered.append((argv[1], target, target.is_dir()))
            return CommandResult(0, "")
        adhoc = not self.signed or target.name in self.adhoc_names
        if tool == "codesign" and "--verify" in argv:
            if not self.signed or target.name in self.unsigned_names:
                return CommandResult(1, f"{target}: code object is not signed at all")
            return CommandResult(0, f"{target}: valid on disk")
        if tool == "codesign" and "--check-notarization" in argv:
            assert argv[1:-1] == ["-vvv", "-R=notarized", "--check-notarization"]
            if target.name in self.unnotarized_names:
                return CommandResult(
                    3, "test-requirement: code failed to satisfy specified code requirement(s)"
                )
            return CommandResult(0, f"{target}: explicit requirement satisfied")
        if tool == "codesign" and "-r-" in argv:
            if adhoc:
                return CommandResult(0, f"Executable={target}\ndesignated => cdhash H\"{'ab' * 20}\"\n")
            requirement = self.requirement or gate.expected_designated_requirement(self.team)
            return CommandResult(0, f"Executable={target}\ndesignated => {requirement}\n")
        if tool == "codesign" and "--entitlements" in argv:
            xml = self.helper_entitlements if target.name == "cua-launch-helper" else ""
            return CommandResult(0, f"Executable={target}\n{xml}", stdout=xml)
        if tool == "codesign":
            if adhoc:
                details = ADHOC_DETAILS
            elif target.name == "cua-launch-helper":
                details = SIGNED_HELPER_DETAILS.replace(TEAM, self.team)
            else:
                details = SIGNED_DETAILS.replace(TEAM, self.team)
            return CommandResult(0, details)
        if tool == "spctl":
            if not self.notarized:
                return CommandResult(3, f"{target}: rejected\nsource=Unnotarized Developer ID\n")
            return CommandResult(0, ACCEPTED.replace(TEAM, self.team))
        if argv[:3] == ["xcrun", "stapler", "validate"]:
            if not self.stapled:
                return CommandResult(65, f"{target.name} does not have a ticket stapled to it.")
            return CommandResult(0, "The validate action worked!")
        raise AssertionError(f"unexpected command {argv}")


def test_notarized_release_passes(tmp_path: Path) -> None:
    tools = FakeMacTools()
    report = verify_macos(make_darwin_artifacts(tmp_path / "a"), VERSION, run=tools)

    assert report.failures == []
    spctl = [call for call in tools.calls if call[0] == "spctl"]
    assert len(spctl) == 3
    assert all(call[:5] == ["spctl", "-a", "-vvv", "-t", "exec"] for call in spctl)
    deep = [call for call in tools.calls if "--deep" in call]
    assert all(Path(call[-1]).name == "CuaDriver.app" for call in deep) and len(deep) == 3
    # Every archive's standalone Mach-O copies are checked too, including the
    # Node runtime (#4168).
    verified = [
        Path(call[-1]).name
        for call in tools.calls
        if "--verify" in call and "CuaDriver.app" not in Path(call[-1]).parts
    ]
    for name in STANDALONE_MACHO:
        assert verified.count(name) == 4, name


def test_every_bare_binary_in_every_archive_must_be_notarized(tmp_path: Path) -> None:
    # 0.92.0 shipped signed but unnotarized files next to a notarized app.
    root = make_darwin_artifacts(tmp_path / "a")
    _add_darwin_slim_and_arch_archives(root)
    tools = FakeMacTools()
    assert verify_macos(root, VERSION, run=tools).failures == []
    checked = [Path(call[-1]).name for call in tools.calls if "--check-notarization" in call]
    # Three directory archives plus three -binary archives.
    assert sorted(checked) == sorted(STANDALONE_MACHO * 6)

    for name in STANDALONE_MACHO:
        report = verify_macos(root, VERSION, run=FakeMacTools(unnotarized_names=(name,)))
        assert len(report.failures) == 6
        assert all(f"{name}: not notarized" in failure for failure in report.failures)

    legacy = FakeMacTools(unnotarized_names=STANDALONE_MACHO)
    report = verify_macos(root, VERSION, legacy_bare_binaries=True, run=legacy)
    assert report.failures == []
    assert not any("--check-notarization" in call for call in legacy.calls)


def test_an_unlisted_bare_macho_is_found_and_checked(tmp_path: Path) -> None:
    root = make_darwin_artifacts(tmp_path / "a")
    _add_darwin_slim_and_arch_archives(root)
    stage = f"cua-driver-rs-{VERSION}-darwin-arm64-cli"
    with tarfile.open(root / f"{stage}.tar.gz", "w:gz") as tar:
        _add(tar, f"{stage}/CuaDriver.app/Contents/MacOS/cua-driver")
        _add(tar, f"{stage}/CuaDriver.app/Contents/Helpers/cua-launch-helper")
        _add(tar, f"{stage}/LICENSE", b"MIT")
        _add(tar, f"{stage}/libexec/new-helper", b"\xca\xfe\xba\xbe")

    report = verify_macos(root, VERSION, run=FakeMacTools(unnotarized_names=("new-helper",)))
    assert len(report.failures) == 1
    assert f"{stage}.tar.gz:libexec/new-helper: not notarized" in report.failures[0]


def test_extracted_apps_are_unregistered_from_launchservices_then_deleted(tmp_path: Path) -> None:
    """Checking a release must not leave extra CuaDriver.app copies registered."""
    tools = FakeMacTools()
    scratch = tmp_path / "scratch"
    scratch.mkdir()

    report = verify_macos(
        make_darwin_artifacts(tmp_path / "a"), VERSION, run=tools, workdir=scratch
    )

    assert report.failures == []
    # One extracted CuaDriver.app per full darwin archive, each unregistered with
    # `lsregister -u` while it still exists, and nothing left behind.
    assert [flag for flag, _, _ in tools.unregistered] == ["-u"] * 3
    assert {path.name for _, path, _ in tools.unregistered} == {"CuaDriver.app"}
    assert all(existed for _, _, existed in tools.unregistered)
    assert list(scratch.iterdir()) == []
    # The unregistering happens after the last check and before nothing else.
    last_check = max(i for i, call in enumerate(tools.calls) if call[0] != gate.LSREGISTER)
    first_unregister = min(i for i, call in enumerate(tools.calls) if call[0] == gate.LSREGISTER)
    assert first_unregister > last_check


def test_a_host_without_lsregister_still_verifies(tmp_path: Path) -> None:
    tools = FakeMacTools()

    def run(argv):
        if argv[0] == gate.LSREGISTER:
            raise FileNotFoundError(argv[0])
        return tools(argv)

    report = verify_macos(make_darwin_artifacts(tmp_path / "a"), VERSION, run=run)

    assert report.failures == []


def test_unsigned_node_runtime_fails_unless_checking_a_legacy_release(tmp_path: Path) -> None:
    # 0.28.2 through 0.30.2 shipped a notarized app next to an unsigned
    # cua_driver_node_runtime.node (#4168).
    root = make_darwin_artifacts(tmp_path / "a")
    tools = FakeMacTools(unsigned_names=("cua_driver_node_runtime.node",))

    report = verify_macos(root, VERSION, run=tools)
    assert len(report.failures) == 4
    assert all(
        "cua_driver_node_runtime.node: codesign --verify failed" in failure
        for failure in report.failures
    )

    tools = FakeMacTools(unsigned_names=("cua_driver_node_runtime.node",))
    report = verify_macos(root, VERSION, legacy_bare_binaries=True, run=tools)
    assert report.failures == []
    assert not any(Path(call[-1]).name == "cua_driver_node_runtime.node" for call in tools.calls)


def test_unsigned_release_like_0_28_3_fails(tmp_path: Path) -> None:
    report = verify_macos(
        make_darwin_artifacts(tmp_path / "a"), VERSION, run=FakeMacTools(signed=False)
    )

    assert any(
        "darwin-universal.tar.gz:CuaDriver.app: codesign --verify failed" in failure
        and "not signed at all" in failure
        for failure in report.failures
    )
    assert any("darwin-universal-binary.tar.gz:cua-driver" in f for f in report.failures)


@pytest.mark.parametrize(
    ("tools", "message"),
    [
        (FakeMacTools(notarized=False), "Gatekeeper source is not 'Notarized Developer ID'"),
        (FakeMacTools(stapled=False), "no valid stapled notarization ticket"),
        (FakeMacTools(team="ZZZZZZZZZZ"), "team identifier is not YCK386LBJ7"),
        (FakeMacTools(adhoc_names=("CuaDriver.app",)), "signature is ad hoc"),
        (FakeMacTools(adhoc_names=("libcua_driver_sdk.dylib",)), "hardened runtime is not enabled"),
        (
            FakeMacTools(adhoc_names=("cua_driver_node_runtime.node",)),
            "cua_driver_node_runtime.node: team identifier is not YCK386LBJ7",
        ),
    ],
)
def test_each_macos_signature_requirement_is_enforced(
    tmp_path: Path, tools: FakeMacTools, message: str
) -> None:
    report = verify_macos(make_darwin_artifacts(tmp_path / "a"), VERSION, run=tools)
    assert any(message in failure for failure in report.failures), report.failures


# What `codesign -d -r- CuaDriver.app` printed for the shipped 0.36.0 app. macOS
# keeps the user's Accessibility and Screen Recording approval against this
# exact requirement, so changing it makes every user approve again.
SHIPPED_0_36_0_REQUIREMENT = (
    'identifier "com.trycua.driver" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6]'
    " /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */"
    " and certificate leaf[subject.OU] = YCK386LBJ7"
)


def test_expected_designated_requirement_is_the_one_shipped_apps_carry() -> None:
    assert gate.expected_designated_requirement() == SHIPPED_0_36_0_REQUIREMENT
    assert "cdhash" not in SHIPPED_0_36_0_REQUIREMENT
    assert "CFBundleShortVersionString" not in SHIPPED_0_36_0_REQUIREMENT


def test_release_app_designated_requirement_is_checked_once_per_archive(tmp_path: Path) -> None:
    tools = FakeMacTools()
    report = verify_macos(make_darwin_artifacts(tmp_path / "a"), VERSION, run=tools)

    assert report.failures == []
    requirement_calls = [call for call in tools.calls if "-r-" in call]
    assert len(requirement_calls) == 3
    assert all(Path(call[-1]).name == "CuaDriver.app" for call in requirement_calls)


@pytest.mark.parametrize(
    "requirement",
    [
        'cdhash H"' + "ab" * 20 + '"',
        SHIPPED_0_36_0_REQUIREMENT + ' and info[CFBundleShortVersionString] = "0.36.0"',
        SHIPPED_0_36_0_REQUIREMENT.replace("com.trycua.driver", "com.trycua.driver.local"),
        SHIPPED_0_36_0_REQUIREMENT.replace("YCK386LBJ7", "ZZZZZZZZZZ"),
        "anchor apple generic",
    ],
)
def test_a_requirement_that_pins_a_build_fails_the_release(tmp_path: Path, requirement: str) -> None:
    report = verify_macos(
        make_darwin_artifacts(tmp_path / "a"), VERSION, run=FakeMacTools(requirement=requirement)
    )

    assert any(
        "CuaDriver.app: designated requirement is not the stable one" in failure
        and "Accessibility and Screen Recording again" in failure
        for failure in report.failures
    ), report.failures


def test_a_quoted_team_id_in_the_requirement_is_still_the_same_requirement(tmp_path: Path) -> None:
    quoted = SHIPPED_0_36_0_REQUIREMENT.replace("= YCK386LBJ7", '= "YCK386LBJ7"')
    report = verify_macos(
        make_darwin_artifacts(tmp_path / "a"), VERSION, run=FakeMacTools(requirement=quoted)
    )
    assert report.failures == []


@pytest.mark.parametrize(
    "omit", ["CuaDriver.app", "cua-driver", "libcua_driver_sdk.dylib", "cua_driver_node_runtime.node"]
)
def test_missing_bundle_or_binary_fails(tmp_path: Path, omit: str) -> None:
    report = verify_macos(
        make_darwin_artifacts(tmp_path / "a", omit=omit), VERSION, run=FakeMacTools()
    )
    assert any(f": {omit} is missing" in failure or f"{omit} is missing" in failure for failure in report.failures)


def test_missing_darwin_archive_fails(tmp_path: Path) -> None:
    root = make_darwin_artifacts(tmp_path / "a")
    (root / f"cua-driver-rs-{VERSION}-darwin-x86_64.tar.gz").unlink()
    report = verify_macos(root, VERSION, run=FakeMacTools())
    assert f"missing darwin archive cua-driver-rs-{VERSION}-darwin-x86_64.tar.gz" in report.failures


def test_pkg_and_dmg_assets_must_be_notarized(tmp_path: Path) -> None:
    root = make_darwin_artifacts(tmp_path / "a")
    (root / "CuaDriver.pkg").write_bytes(b"pkg")
    (root / "CuaDriver.dmg").write_bytes(b"dmg")
    tools = FakeMacTools()
    assert verify_macos(root, VERSION, run=tools).failures == []
    assessments = [call[4] for call in tools.calls if call[0] == "spctl"]
    assert assessments.count("install") == 1 and assessments.count("open") == 1

    report = verify_macos(root, VERSION, run=FakeMacTools(notarized=False))
    assert any(f.startswith("CuaDriver.pkg:") for f in report.failures)
    assert any(f.startswith("CuaDriver.dmg:") for f in report.failures)


def make_windows_artifacts(root: Path, version: str = VERSION) -> Path:
    for arch in ("x86_64", "arm64"):
        stage = f"cua-driver-rs-{version}-windows-{arch}"
        folder = root / f"cua-driver-rs-windows-{arch}"
        folder.mkdir(parents=True, exist_ok=True)
        names = ("cua-driver.exe", "cua-driver-uia.exe", "cua_driver_sdk.dll", "cua_driver_node_runtime.node")
        with zipfile.ZipFile(folder / f"{stage}.zip", "w") as bundle:
            for name in names:
                bundle.writestr(f"{stage}/{name}", b"MZ")
            bundle.writestr(f"{stage}/LICENSE", b"license")
        with zipfile.ZipFile(folder / f"{stage}-binary.zip", "w") as bundle:
            for name in names:
                bundle.writestr(name, b"MZ")
    return root


class FakeAuthenticode:
    def __init__(self, overrides: dict[str, dict] | None = None) -> None:
        self.overrides = overrides or {}
        self.paths: list[str] = []

    def __call__(self, argv) -> CommandResult:
        argv = list(argv)
        assert Path(argv[-2]).name == "authenticode.ps1"
        assert "Get-AuthenticodeSignature -LiteralPath" in Path(argv[-2]).read_text()
        self.paths = Path(argv[-1]).read_text().split()
        rows = []
        for path in self.paths:
            row = {
                "Path": path,
                "Status": "Valid",
                "StatusMessage": "Signature verified.",
                "Subject": "CN=\"Cua AI, Inc.\", O=\"Cua AI, Inc.\", L=San Francisco, C=US",
                "Timestamped": True,
            }
            row.update(self.overrides.get(Path(path).name, {}))
            rows.append(row)
        return CommandResult(0, json.dumps(rows))


def test_signed_windows_release_passes(tmp_path: Path) -> None:
    tools = FakeAuthenticode()
    report = verify_windows(make_windows_artifacts(tmp_path / "a"), VERSION, run=tools)
    assert report.failures == []
    assert len(tools.paths) == 16
    assert all(Path(path).suffix in {".exe", ".dll", ".node"} for path in tools.paths)


@pytest.mark.parametrize(
    ("override", "message"),
    [
        ({"Status": "NotSigned", "StatusMessage": "The file is not signed."}, "status NotSigned"),
        ({"Status": "HashMismatch"}, "status HashMismatch"),
        ({"Subject": "CN=Someone Else"}, "unexpected signer CN=Someone Else"),
        ({"Timestamped": False}, "not timestamped"),
    ],
)
def test_each_windows_signature_requirement_is_enforced(
    tmp_path: Path, override: dict, message: str
) -> None:
    tools = FakeAuthenticode({"cua_driver_sdk.dll": override})
    report = verify_windows(make_windows_artifacts(tmp_path / "a"), VERSION, run=tools)
    assert len(report.failures) == 4
    assert all("cua_driver_sdk.dll" in f and message in f for f in report.failures)


def test_missing_windows_archive_fails(tmp_path: Path) -> None:
    root = make_windows_artifacts(tmp_path / "a")
    (root / "cua-driver-rs-windows-arm64" / f"cua-driver-rs-{VERSION}-windows-arm64-binary.zip").unlink()
    report = verify_windows(root, VERSION, run=FakeAuthenticode())
    assert report.failures == [f"missing Windows archive cua-driver-rs-{VERSION}-windows-arm64-binary.zip"]


def test_powershell_failure_fails_closed(tmp_path: Path) -> None:
    report = verify_windows(
        make_windows_artifacts(tmp_path / "a"),
        VERSION,
        run=lambda argv: CommandResult(1, "Get-AuthenticodeSignature is not available"),
    )
    assert report.failures and "Get-AuthenticodeSignature failed" in report.failures[0]


def test_cli_exit_status_and_annotations(tmp_path: Path, monkeypatch, capsys) -> None:
    root = make_darwin_artifacts(tmp_path / "a")
    monkeypatch.setattr(gate, "run_command", FakeMacTools())
    assert main(["macos", "--artifacts", str(root), "--version", VERSION]) == 0
    monkeypatch.setattr(gate, "run_command", FakeMacTools(signed=False))
    assert main(["macos", "--artifacts", str(root), "--version", VERSION]) == 1
    err = capsys.readouterr().err
    assert "::error title=Cua Driver release signature::" in err
    assert "must not be published or installed" in err
    assert main(["macos", "--artifacts", str(root), "--version", VERSION, "--no-annotations"]) == 1
    err = capsys.readouterr().err
    assert "::error" not in err
    assert "must not be published or installed" in err

    legacy = FakeMacTools(unsigned_names=("cua_driver_node_runtime.node",))
    monkeypatch.setattr(gate, "run_command", legacy)
    assert main(["macos", "--artifacts", str(root), "--version", VERSION]) == 1
    assert (
        main(["macos", "--artifacts", str(root), "--version", VERSION, "--legacy-bare-binaries"])
        == 0
    )


def test_cli_fails_when_no_archive_matches(tmp_path: Path) -> None:
    (tmp_path / "empty").mkdir()
    assert main(["windows", "--artifacts", str(tmp_path / "empty"), "--version", VERSION]) == 1


REPO_ROOT = Path(__file__).resolve().parents[3]
EXPECT = REPO_ROOT / ".github/scripts/expect_verification_result.sh"


@pytest.mark.parametrize(
    ("expect", "status", "exit_code", "text"),
    [
        ("pass", "0", 0, "passed as required"),
        ("pass", "1", 1, "publication and installer baking are blocked"),
        ("fail", "1", 0, "rejected as expected"),
        ("fail", "0", 1, "cannot detect a broken release"),
        ("maybe", "0", 2, "unknown expected outcome"),
    ],
)
def test_expected_outcome_helper(expect: str, status: str, exit_code: int, text: str) -> None:
    result = subprocess.run(
        ["bash", str(EXPECT), expect, status, "macOS signatures"],
        capture_output=True,
        text=True,
    )
    assert result.returncode == exit_code
    assert text in result.stdout


def _add_darwin_slim_and_arch_archives(root: Path, version: str = VERSION) -> None:
    for arch in ("arm64", "x86_64"):
        cli_stage = f"cua-driver-rs-{version}-darwin-{arch}-cli"
        with tarfile.open(root / f"{cli_stage}.tar.gz", "w:gz") as tar:
            _add(tar, f"{cli_stage}/CuaDriver.app/Contents/Info.plist", b"<plist/>")
            _add(tar, f"{cli_stage}/CuaDriver.app/Contents/MacOS/cua-driver")
            _add(tar, f"{cli_stage}/CuaDriver.app/Contents/Helpers/cua-launch-helper")
            _add(tar, f"{cli_stage}/LICENSE", b"MIT")
            _add(tar, f"{cli_stage}/THIRD_PARTY_NOTICES.md", b"notices")
        with tarfile.open(root / f"cua-driver-rs-{version}-darwin-{arch}-binary.tar.gz", "w:gz") as tar:
            for name in STANDALONE_MACHO:
                _add(tar, name)


def _add_windows_slim_archives(root: Path, version: str = VERSION) -> None:
    for arch in ("x86_64", "arm64"):
        arch_dir = root / f"cua-driver-rs-windows-{arch}"
        arch_dir.mkdir(parents=True, exist_ok=True)
        cli_stage = f"cua-driver-rs-{version}-windows-{arch}-cli"
        with zipfile.ZipFile(arch_dir / f"{cli_stage}.zip", "w") as bundle:
            bundle.writestr(f"{cli_stage}/cua-driver.exe", b"MZ")
            bundle.writestr(f"{cli_stage}/cua-driver-uia.exe", b"MZ")
            bundle.writestr(f"{cli_stage}/LICENSE", b"MIT")
            bundle.writestr(f"{cli_stage}/THIRD_PARTY_NOTICES.md", b"notices")


def test_macos_slim_and_single_arch_archives_are_verified(tmp_path: Path) -> None:
    root = make_darwin_artifacts(tmp_path / "full")
    _add_darwin_slim_and_arch_archives(root)
    report = verify_macos(root, VERSION, run=FakeMacTools())
    assert not report.failures, report.failures
    # Partial slim set must fail closed.
    (root / f"cua-driver-rs-{VERSION}-darwin-x86_64-cli.tar.gz").unlink()
    partial = verify_macos(root, VERSION, run=FakeMacTools())
    assert any("missing darwin archive" in f and "darwin-x86_64-cli.tar.gz" in f for f in partial.failures)


def test_macos_unsigned_slim_app_or_arch_sdk_fails_closed(tmp_path: Path) -> None:
    root = make_darwin_artifacts(tmp_path / "unsigned")
    _add_darwin_slim_and_arch_archives(root)
    unsigned_sdk = verify_macos(
        root, VERSION, run=FakeMacTools(unsigned_names=("libcua_driver_sdk.dylib",))
    )
    assert any("darwin-arm64-binary.tar.gz:libcua_driver_sdk.dylib" in f for f in unsigned_sdk.failures)
    unsigned_app = verify_macos(root, VERSION, run=FakeMacTools(notarized=False))
    assert any("darwin-arm64-cli.tar.gz:CuaDriver.app" in f for f in unsigned_app.failures)


def test_missing_or_misconfigured_launch_helper_fails_unless_legacy(tmp_path: Path) -> None:
    root = make_darwin_artifacts(tmp_path / "missing-helper", omit="cua-launch-helper")
    missing = verify_macos(root, VERSION, run=FakeMacTools())
    assert len(missing.failures) == 3
    assert all(
        "CuaDriver.app: Contents/Helpers/cua-launch-helper is missing" in f
        for f in missing.failures
    )
    legacy = verify_macos(root, VERSION, legacy_bare_binaries=True, run=FakeMacTools())
    assert legacy.failures == []

    full = make_darwin_artifacts(tmp_path / "wrong-helper-id")
    base = FakeMacTools()

    def wrong_helper(argv):
        if argv[0] == "codesign" and "-dvv" in argv and Path(argv[-1]).name == "cua-launch-helper":
            return CommandResult(0, SIGNED_DETAILS)
        return base(argv)

    bad = verify_macos(full, VERSION, run=wrong_helper)
    assert len(bad.failures) == 3
    assert all(
        "signing identifier is not com.trycua.driver.launch-helper" in f
        and "library validation is not enabled" in f
        for f in bad.failures
    )


EMPTY_ENTITLEMENTS_PLIST = (
    '<?xml version="1.0" encoding="UTF-8"?>\n'
    '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
    '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
    '<plist version="1.0"><dict/></plist>\n'
)
UNEXPECTED_ENTITLEMENTS_PLIST = (
    '<?xml version="1.0" encoding="UTF-8"?>\n'
    '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
    '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
    '<plist version="1.0"><dict>'
    "<key>com.apple.security.device.screen-capture</key><true/>"
    "</dict></plist>\n"
)


def test_launch_helper_must_carry_zero_entitlements(tmp_path: Path) -> None:
    root = make_darwin_artifacts(tmp_path / "entitlements")

    # No entitlements blob (empty stdout alongside stderr `Executable=...`) passes.
    no_blob = FakeMacTools(helper_entitlements="")
    assert verify_macos(root, VERSION, run=no_blob).failures == []
    ent_calls = [call for call in no_blob.calls if "--entitlements" in call]
    assert len(ent_calls) == 3
    assert all(call[:5] == ["codesign", "-d", "--entitlements", "-", "--xml"] for call in ent_calls)
    assert all(Path(call[-1]).name == "cua-launch-helper" for call in ent_calls)

    # An explicit empty plist dictionary (`{}`) also passes.
    empty_dict = FakeMacTools(helper_entitlements=EMPTY_ENTITLEMENTS_PLIST)
    assert verify_macos(root, VERSION, run=empty_dict).failures == []

    # Any entitlement on the helper is rejected.
    with_ent = FakeMacTools(helper_entitlements=UNEXPECTED_ENTITLEMENTS_PLIST)
    rejected = verify_macos(root, VERSION, run=with_ent)
    assert len(rejected.failures) == 3
    assert all(
        "Contents/Helpers/cua-launch-helper: must carry zero entitlements" in f
        and "com.apple.security.device.screen-capture" in f
        for f in rejected.failures
    )

    # Malformed XML and failed codesign queries fail closed.
    malformed = verify_macos(root, VERSION, run=FakeMacTools(helper_entitlements="<not-xml"))
    assert len(malformed.failures) == 3
    assert all("could not parse entitlements plist" in f for f in malformed.failures)

    base = FakeMacTools()

    def failing_entitlements(argv):
        if argv[0] == "codesign" and "--entitlements" in argv:
            return CommandResult(1, "codesign: internal error", stdout="")
        return base(argv)

    failed = verify_macos(root, VERSION, run=failing_entitlements)
    assert len(failed.failures) == 3
    assert all("could not read entitlements" in f for f in failed.failures)

    # `run_command` keeps stdout separate from stderr so `Executable=...` never
    # masquerades as an entitlements plist.
    res = gate.run_command(
        [sys.executable, "-c", "import sys; sys.stderr.write('Executable=/x\\n')"]
    )
    assert res.returncode == 0
    assert res.stdout == ""
    assert res.output == "Executable=/x\n"

    # End-to-end check against real `codesign` when running on macOS.
    if shutil.which("codesign") and Path("/bin/echo").is_file():
        binary = tmp_path / "cua-launch-helper"
        shutil.copyfile("/bin/echo", binary)
        binary.chmod(0o755)
        subprocess.run(
            ["codesign", "--force", "--options", "runtime,library", "--sign", "-", str(binary)],
            check=True,
            capture_output=True,
        )
        ok_report = gate.Report()
        assert gate.check_no_entitlements(binary, "helper", gate.run_command, ok_report)
        assert ok_report.failures == []

        ent_file = tmp_path / "ent.plist"
        ent_file.write_text(UNEXPECTED_ENTITLEMENTS_PLIST, encoding="utf-8")
        subprocess.run(
            [
                "codesign",
                "--force",
                "--options",
                "runtime,library",
                "--entitlements",
                str(ent_file),
                "--sign",
                "-",
                str(binary),
            ],
            check=True,
            capture_output=True,
        )
        bad_report = gate.Report()
        assert not gate.check_no_entitlements(binary, "helper", gate.run_command, bad_report)
        assert any("must carry zero entitlements" in f for f in bad_report.failures)


def test_windows_slim_cli_archives_are_verified(tmp_path: Path) -> None:
    root = make_windows_artifacts(tmp_path / "win")
    _add_windows_slim_archives(root)
    report = verify_windows(root, VERSION, run=FakeAuthenticode())
    assert not report.failures, report.failures
    unsigned = verify_windows(
        root,
        VERSION,
        run=FakeAuthenticode({"cua-driver-uia.exe": {"Status": "NotSigned", "StatusMessage": "unsigned"}}),
    )
    assert any("windows-x86_64-cli.zip" in f and "cua-driver-uia.exe" in f for f in unsigned.failures)
    # Partial slim set must fail closed.
    (root / "cua-driver-rs-windows-arm64" / f"cua-driver-rs-{VERSION}-windows-arm64-cli.zip").unlink()
    partial = verify_windows(root, VERSION, run=FakeAuthenticode())
    assert any("missing Windows archive" in f and "windows-arm64-cli.zip" in f for f in partial.failures)
