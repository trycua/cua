#!/usr/bin/env python3
"""Verify that Cua Driver release archives are signed before and after publication.

The installer refuses a macOS app that fails ``codesign --verify``. A release
whose archive ships an unsigned or unnotarized app therefore breaks every fresh
macOS install (see #4109). This verifier runs the checks the operating systems
run, on the exact archives that a release uploads or has uploaded:

macOS (``macos``, run on a macOS runner)
    Every ``CuaDriver.app`` inside a darwin directory archive must pass
    ``codesign --verify --deep --strict``, carry a hardened-runtime Developer ID
    signature from the pinned team, be accepted by ``spctl -a -t exec`` with
    source ``Notarized Developer ID``, and have a stapled notarization ticket
    (``xcrun stapler validate``). Its designated requirement must equal
    ``expected_designated_requirement``: macOS keeps the user's Accessibility and
    Screen Recording approval against that requirement, so one that pins a
    cdhash, a version or another identifier asks every user to approve again
    after the update. Every Mach-O file outside the app, which must include
    ``cua-driver``, ``libcua_driver_sdk.dylib``, and
    ``cua_driver_node_runtime.node``, must carry the same team's
    hardened-runtime signature and be notarized. A bare file cannot be stapled,
    so its ticket is looked up online (``codesign -R=notarized
    --check-notarization``). Any ``.pkg`` or ``.dmg`` asset must be notarized
    and stapled too.

    Releases up to 0.92.0 shipped bare files that were never notarized, and
    those before #4168 also an unsigned ``cua_driver_node_runtime.node``.
    ``--legacy-bare-binaries`` skips the notarization check of bare files and
    every check of that file, for checking those older releases; candidate and
    newly published archives are always verified without it.

Windows (``windows``, run on a Windows runner)
    Every PE file (``.exe``, ``.dll``, ``.node``) inside a Windows archive must
    have a ``Valid`` timestamped Authenticode signature whose signer is the
    expected organization.

The command exits non-zero with every failure listed when any check fails.
"""

from __future__ import annotations

import argparse
import json
import plistlib
from dataclasses import dataclass, field
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile
from typing import Callable, Sequence
from xml.parsers.expat import ExpatError


RELEASE_TEAM_ID = "YCK386LBJ7"
RELEASE_BUNDLE_ID = "com.trycua.driver"
RELEASE_SIGNER = "Cua AI, Inc."
DARWIN_LABELS = ("darwin-arm64", "darwin-x86_64", "darwin-universal")
WINDOWS_ARCHES = ("x86_64", "arm64")
# Standalone Mach-O files that the release pipeline signs with the Developer ID
# identity. Every one of them ships in every darwin archive except the slim
# ``-cli`` ones.
NODE_RUNTIME = "cua_driver_node_runtime.node"
SIGNED_MACHO_FILES = ("cua-driver", "libcua_driver_sdk.dylib", NODE_RUNTIME)
APP_EXECUTABLES = ("Contents/MacOS/cua-driver",)
LAUNCH_HELPER_EXECUTABLE = "Contents/Helpers/cua-launch-helper"
LAUNCH_HELPER_IDENTIFIER = "com.trycua.driver.launch-helper"
# Thin and universal Mach-O magic numbers, in both byte orders.
MACHO_MAGICS = frozenset(
    bytes.fromhex(magic)
    for magic in (
        "feedface", "cefaedfe", "feedfacf", "cffaedfe",
        "cafebabe", "bebafeca", "cafebabf", "bfbafeca",
    )
)
PE_SUFFIXES = (".exe", ".dll", ".node")


@dataclass
class CommandResult:
    returncode: int
    output: str
    stdout: str | None = None


Runner = Callable[[Sequence[str]], CommandResult]


def run_command(argv: Sequence[str]) -> CommandResult:
    completed = subprocess.run(
        list(argv),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    if completed.stdout and completed.stderr and not completed.stdout.endswith("\n"):
        output = f"{completed.stdout}\n{completed.stderr}"
    else:
        output = completed.stdout + completed.stderr
    return CommandResult(completed.returncode, output, stdout=completed.stdout)


@dataclass
class Report:
    checked: list[str] = field(default_factory=list)
    failures: list[str] = field(default_factory=list)

    def ok(self, message: str) -> None:
        self.checked.append(message)
        print(f"ok: {message}")

    def fail(self, message: str) -> None:
        self.failures.append(message)
        print(f"FAIL: {message}")


def _indent(output: str) -> str:
    return "\n".join(f"    {line}" for line in output.strip().splitlines())


def _team_pattern(team_id: str) -> re.Pattern[str]:
    return re.compile(
        rf"^origin=Developer ID Application: .+ \({re.escape(team_id)}\)$",
        re.MULTILINE,
    )


def check_developer_id_signature(
    path: Path,
    label: str,
    team_id: str,
    run: Runner,
    report: Report,
    *,
    deep: bool,
    identifier: str | None = None,
    require_library_validation: bool = False,
) -> bool:
    """codesign --verify plus identity details shared by apps and bare Mach-O."""
    verify = ["codesign", "--verify", "--strict", "--verbose=2"]
    if deep:
        verify.insert(2, "--deep")
    result = run([*verify, str(path)])
    if result.returncode != 0:
        report.fail(f"{label}: codesign --verify failed\n{_indent(result.output)}")
        return False

    details = run(["codesign", "-dvv", str(path)])
    problems = []
    if details.returncode != 0:
        problems.append("codesign -dvv failed")
    if not re.search(rf"^TeamIdentifier={re.escape(team_id)}$", details.output, re.MULTILINE):
        problems.append(f"team identifier is not {team_id}")
    if not re.search(
        rf"^Authority=Developer ID Application: .+ \({re.escape(team_id)}\)$",
        details.output,
        re.MULTILINE,
    ):
        problems.append("leaf authority is not a Developer ID Application certificate")
    if not re.search(r"^CodeDirectory .*flags=0x[0-9a-f]+\([^)]*\bruntime\b", details.output, re.MULTILINE):
        problems.append("hardened runtime is not enabled")
    if require_library_validation and not re.search(
        r"^CodeDirectory .*flags=0x[0-9a-f]+\([^)]*\blibrary-validation\b",
        details.output,
        re.MULTILINE,
    ):
        problems.append("library validation is not enabled")
    if identifier is not None and not re.search(
        rf"^Identifier={re.escape(identifier)}$", details.output, re.MULTILINE
    ):
        problems.append(f"signing identifier is not {identifier}")
    if re.search(r"^CodeDirectory .*\badhoc\b", details.output, re.MULTILINE):
        problems.append("signature is ad hoc")
    if problems:
        report.fail(f"{label}: " + "; ".join(problems) + f"\n{_indent(details.output)}")
        return False
    report.ok(f"{label}: Developer ID signature from {team_id}")
    return True


def check_no_entitlements(
    path: Path, label: str, run: Runner, report: Report
) -> bool:
    """The executable carries zero embedded entitlements."""
    result = run(["codesign", "-d", "--entitlements", "-", "--xml", str(path)])
    if result.returncode != 0:
        report.fail(f"{label}: could not read entitlements\n{_indent(result.output)}")
        return False
    # codesign prints `Executable=...` to stderr and writes the XML plist (or
    # nothing, when no entitlements blob is present) to stdout.
    raw = result.output if result.stdout is None else result.stdout
    if not raw.strip():
        actual: object = {}
    else:
        try:
            actual = plistlib.loads(raw.encode("utf-8"))
        except (
            plistlib.InvalidFileException,
            ExpatError,
            UnicodeDecodeError,
            ValueError,
        ) as error:
            report.fail(
                f"{label}: could not parse entitlements plist ({error})\n{_indent(result.output)}"
            )
            return False
    if actual != {}:
        report.fail(f"{label}: must carry zero entitlements, got {actual!r}")
        return False
    report.ok(f"{label}: zero entitlements")
    return True


def expected_designated_requirement(team_id: str = RELEASE_TEAM_ID) -> str:
    """The requirement codesign derives for a Developer ID app, as macOS prints it.

    It names the bundle identifier and the signing team and nothing else, so
    every release signed by that team satisfies the requirement an earlier
    release stored in the user's privacy database. The two OID fields are Apple's
    "Developer ID Certification Authority" and "Developer ID Application" marks.
    """
    return (
        f'identifier "{RELEASE_BUNDLE_ID}" and anchor apple generic'
        " and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */"
        " and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */"
        f" and certificate leaf[subject.OU] = {team_id}"
    )


def check_designated_requirement(
    path: Path, label: str, team_id: str, run: Runner, report: Report
) -> bool:
    """The app's designated requirement is the stable, version-free one."""
    result = run(["codesign", "-d", "-r-", str(path)])
    match = re.search(r"^designated => (.+)$", result.output, re.MULTILINE)
    if result.returncode != 0 or not match:
        report.fail(f"{label}: could not read the designated requirement\n{_indent(result.output)}")
        return False
    expected = expected_designated_requirement(team_id)
    actual = " ".join(match.group(1).replace(f'"{team_id}"', team_id).split())
    if actual != expected:
        report.fail(
            f"{label}: designated requirement is not the stable one, so macOS would ask"
            " for Accessibility and Screen Recording again after the update\n"
            f"    expected: {expected}\n    actual:   {actual}"
        )
        return False
    report.ok(f"{label}: designated requirement is stable ({RELEASE_BUNDLE_ID}, team {team_id})")
    return True


def check_notarized(
    path: Path, label: str, team_id: str, run: Runner, report: Report, *, assessment: str
) -> None:
    """Gatekeeper acceptance as a notarized Developer ID item plus a stapled ticket."""
    argv = ["spctl", "-a", "-vvv", "-t", assessment]
    if assessment == "open":
        argv += ["--context", "context:primary-signature"]
    result = run([*argv, str(path)])
    problems = []
    if result.returncode != 0 or not re.search(r": accepted$", result.output, re.MULTILINE):
        problems.append(f"spctl -t {assessment} did not accept it")
    if not re.search(r"^source=Notarized Developer ID$", result.output, re.MULTILINE):
        problems.append("Gatekeeper source is not 'Notarized Developer ID'")
    if not _team_pattern(team_id).search(result.output):
        problems.append(f"Gatekeeper origin is not the {team_id} Developer ID")
    if problems:
        report.fail(f"{label}: " + "; ".join(problems) + f"\n{_indent(result.output)}")
    else:
        report.ok(f"{label}: Gatekeeper accepts it as Notarized Developer ID ({team_id})")

    stapled = run(["xcrun", "stapler", "validate", str(path)])
    if stapled.returncode != 0:
        report.fail(f"{label}: no valid stapled notarization ticket\n{_indent(stapled.output)}")
    else:
        report.ok(f"{label}: stapled notarization ticket is valid")


def check_bare_notarized(path: Path, label: str, run: Runner, report: Report) -> None:
    """Apple has a notarization ticket for this exact bare Mach-O file."""
    result = run(["codesign", "-vvv", "-R=notarized", "--check-notarization", str(path)])
    if result.returncode != 0:
        report.fail(f"{label}: not notarized\n{_indent(result.output)}")
    else:
        report.ok(f"{label}: notarized")


def _bare_macho_files(root: Path) -> set[str]:
    """Relative paths of every Mach-O file under ``root`` outside CuaDriver.app."""
    found = set()
    for path in root.rglob("*"):
        relative = path.relative_to(root)
        if "CuaDriver.app" in relative.parts or path.is_symlink() or not path.is_file():
            continue
        with path.open("rb") as handle:
            if handle.read(4) in MACHO_MAGICS:
                found.add(relative.as_posix())
    return found


LSREGISTER = (
    "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/"
    "LaunchServices.framework/Versions/A/Support/lsregister"
)


def _forget_extracted_apps(scratch: Path, run: Runner) -> None:
    """Unregister every app bundle extracted under ``scratch`` from LaunchServices.

    ``codesign`` and ``spctl`` make macOS learn a bundle's path and bundle id.
    A released CuaDriver.app extracted into a temp dir and then deleted would
    stay registered, and ``open -a CuaDriver`` (or a permission row in System
    Settings) can later resolve to that dead copy. Best effort; the files are
    deleted by the caller.
    """
    for app in sorted(scratch.rglob("*.app")):
        try:
            run([LSREGISTER, "-u", str(app)])
        except OSError:
            return  # no lsregister here (not macOS); nothing was registered


def _extract_tar(archive: Path, destination: Path, run: Runner) -> bool:
    # System tar matches what the installer runs and preserves bundle metadata.
    result = run(["tar", "-xzf", str(archive), "-C", str(destination)])
    return result.returncode == 0


def _verify_app_bundle(
    app: Path,
    name: str,
    team_id: str,
    run: Runner,
    report: Report,
    *,
    legacy_bare_binaries: bool,
) -> None:
    if not app.is_dir():
        report.fail(f"{name}: CuaDriver.app is missing")
        return
    label = f"{name}:CuaDriver.app"
    if check_developer_id_signature(app, label, team_id, run, report, deep=True):
        check_designated_requirement(app, label, team_id, run, report)
        check_notarized(app, label, team_id, run, report, assessment="exec")
    for executable in APP_EXECUTABLES:
        inner = app / executable
        if inner.is_file():
            check_developer_id_signature(
                inner, f"{label}/{executable}", team_id, run, report, deep=False
            )
        else:
            report.fail(f"{label}: {executable} is missing")
    if not legacy_bare_binaries:
        helper = app / LAUNCH_HELPER_EXECUTABLE
        if helper.is_file():
            helper_label = f"{label}/{LAUNCH_HELPER_EXECUTABLE}"
            if check_developer_id_signature(
                helper,
                helper_label,
                team_id,
                run,
                report,
                deep=False,
                identifier=LAUNCH_HELPER_IDENTIFIER,
                require_library_validation=True,
            ):
                check_no_entitlements(helper, helper_label, run, report)
        else:
            report.fail(f"{label}: {LAUNCH_HELPER_EXECUTABLE} is missing")


def verify_macos(
    artifacts: Path,
    version: str,
    team_id: str = RELEASE_TEAM_ID,
    *,
    legacy_bare_binaries: bool = False,
    run: Runner | None = None,
    workdir: Path | None = None,
) -> Report:
    run = run or run_command
    report = Report()
    archives = sorted(artifacts.rglob(f"cua-driver-rs-{version}-darwin-*.tar.gz"))
    by_name = {archive.name: archive for archive in archives}
    expected = [f"cua-driver-rs-{version}-{label}.tar.gz" for label in DARWIN_LABELS]
    expected.append(f"cua-driver-rs-{version}-darwin-universal-binary.tar.gz")
    slim_and_arch = [
        f"cua-driver-rs-{version}-darwin-arm64-cli.tar.gz",
        f"cua-driver-rs-{version}-darwin-x86_64-cli.tar.gz",
        f"cua-driver-rs-{version}-darwin-arm64-binary.tar.gz",
        f"cua-driver-rs-{version}-darwin-x86_64-binary.tar.gz",
    ]
    if any(name in by_name for name in slim_and_arch):
        expected.extend(slim_and_arch)
    unexpected = sorted(set(by_name) - set(expected))
    for name in unexpected:
        report.fail(f"unexpected darwin archive {name}")
    for name in expected:
        if name not in by_name:
            report.fail(f"missing darwin archive {name}")

    scratch = Path(tempfile.mkdtemp(prefix="cua-driver-signatures-", dir=workdir))
    try:
        for name in expected:
            archive = by_name.get(name)
            if archive is None:
                continue
            destination = scratch / name.removesuffix(".tar.gz")
            destination.mkdir(parents=True)
            if not _extract_tar(archive, destination, run):
                report.fail(f"{name}: could not be extracted")
                continue
            if name.endswith("-binary.tar.gz"):
                root = destination
                required: tuple[str, ...] = SIGNED_MACHO_FILES
            elif name.endswith("-cli.tar.gz"):
                root = destination / name.removesuffix(".tar.gz")
                required = ()
                _verify_app_bundle(
                    root / "CuaDriver.app",
                    name,
                    team_id,
                    run,
                    report,
                    legacy_bare_binaries=legacy_bare_binaries,
                )
            else:
                root = destination / name.removesuffix(".tar.gz")
                required = SIGNED_MACHO_FILES
                _verify_app_bundle(
                    root / "CuaDriver.app",
                    name,
                    team_id,
                    run,
                    report,
                    legacy_bare_binaries=legacy_bare_binaries,
                )
            for file_name in sorted(_bare_macho_files(root) | set(required)):
                if legacy_bare_binaries and file_name == NODE_RUNTIME:
                    continue
                target = root / file_name
                if not target.is_file():
                    report.fail(f"{name}: {file_name} is missing")
                    continue
                label = f"{name}:{file_name}"
                signed = check_developer_id_signature(
                    target, label, team_id, run, report, deep=False
                )
                if signed and not legacy_bare_binaries:
                    check_bare_notarized(target, label, run, report)
    finally:
        _forget_extracted_apps(scratch, run)
        shutil.rmtree(scratch, ignore_errors=True)

    for installer in sorted(artifacts.rglob("*.pkg")):
        check_notarized(installer, installer.name, team_id, run, report, assessment="install")
    for image in sorted(artifacts.rglob("*.dmg")):
        check_notarized(image, image.name, team_id, run, report, assessment="open")
    return report


POWERSHELL_AUTHENTICODE = r"""
$ErrorActionPreference = 'Stop'
$paths = Get-Content -LiteralPath $args[0] | Where-Object { $_ }
$rows = foreach ($path in $paths) {
    $signature = Get-AuthenticodeSignature -LiteralPath $path
    [pscustomobject]@{
        Path = $path
        Status = $signature.Status.ToString()
        StatusMessage = $signature.StatusMessage
        Subject = if ($signature.SignerCertificate) { $signature.SignerCertificate.Subject } else { '' }
        Timestamped = [bool]$signature.TimeStamperCertificate
    }
}
ConvertTo-Json -InputObject @($rows) -Depth 3
"""


def authenticode_signatures(paths: Sequence[Path], run: Runner, scratch: Path) -> list[dict]:
    listing = scratch / "authenticode-paths.txt"
    listing.write_text("\n".join(str(path) for path in paths) + "\n", encoding="utf-8")
    script = scratch / "authenticode.ps1"
    script.write_text(POWERSHELL_AUTHENTICODE, encoding="utf-8")
    shell = shutil.which("pwsh") or shutil.which("powershell") or "pwsh"
    result = run([shell, "-NoProfile", "-NonInteractive", "-File", str(script), str(listing)])
    if result.returncode != 0:
        raise RuntimeError(f"Get-AuthenticodeSignature failed:\n{_indent(result.output)}")
    return json.loads(result.output)


def verify_windows(
    artifacts: Path,
    version: str,
    signer: str = RELEASE_SIGNER,
    *,
    run: Runner | None = None,
    workdir: Path | None = None,
) -> Report:
    run = run or run_command
    report = Report()
    expected = []
    for arch in WINDOWS_ARCHES:
        expected += [
            f"cua-driver-rs-{version}-windows-{arch}.zip",
            f"cua-driver-rs-{version}-windows-{arch}-binary.zip",
        ]
    slim = [f"cua-driver-rs-{version}-windows-{arch}-cli.zip" for arch in WINDOWS_ARCHES]
    by_name = {
        archive.name: archive
        for archive in artifacts.rglob(f"cua-driver-rs-{version}-windows-*.zip")
    }
    if any(name in by_name for name in slim):
        expected.extend(slim)
    unexpected = sorted(set(by_name) - set(expected))
    for name in unexpected:
        report.fail(f"unexpected Windows archive {name}")
    subject = re.compile(rf"(^|,\s*)CN=\"?{re.escape(signer)}\"?(,|$)")

    scratch = Path(tempfile.mkdtemp(prefix="cua-driver-authenticode-", dir=workdir))
    try:
        pe_files: list[tuple[str, Path]] = []
        for name in expected:
            archive = by_name.get(name)
            if archive is None:
                report.fail(f"missing Windows archive {name}")
                continue
            destination = scratch / name.removesuffix(".zip")
            with zipfile.ZipFile(archive) as bundle:
                bundle.extractall(destination)
            found = sorted(
                path for path in destination.rglob("*")
                if path.is_file() and path.suffix.lower() in PE_SUFFIXES
            )
            if not any(path.name.lower() == "cua-driver.exe" for path in found):
                report.fail(f"{name}: cua-driver.exe is missing")
            pe_files += [(f"{name}:{path.relative_to(destination).as_posix()}", path) for path in found]

        if pe_files:
            try:
                rows = authenticode_signatures([path for _, path in pe_files], run, scratch)
            except (RuntimeError, json.JSONDecodeError) as error:
                report.fail(str(error))
                rows = []
            by_path = {str(row.get("Path")): row for row in rows}
            for label, path in pe_files:
                row = by_path.get(str(path))
                if row is None:
                    if rows:
                        report.fail(f"{label}: no Authenticode result")
                    continue
                problems = []
                if row.get("Status") != "Valid":
                    problems.append(f"status {row.get('Status')}: {row.get('StatusMessage')}")
                if not subject.search(str(row.get("Subject", ""))):
                    problems.append(f"unexpected signer {row.get('Subject') or '<none>'}")
                if not row.get("Timestamped"):
                    problems.append("signature is not timestamped")
                if problems:
                    report.fail(f"{label}: " + "; ".join(problems))
                else:
                    report.ok(f"{label}: valid timestamped Authenticode signature from {signer}")
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    return report


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    subcommands = parser.add_subparsers(dest="platform", required=True)
    macos = subcommands.add_parser("macos", help="verify darwin archives (run on macOS)")
    macos.add_argument("--team-id", default=RELEASE_TEAM_ID)
    macos.add_argument(
        "--legacy-bare-binaries",
        action="store_true",
        help="check a release up to 0.92.0: do not require notarized bare files, and skip "
        f"{NODE_RUNTIME}, which releases published before #4168 left unsigned",
    )
    windows = subcommands.add_parser("windows", help="verify Windows archives (run on Windows)")
    windows.add_argument("--signer", default=RELEASE_SIGNER)
    for command in (macos, windows):
        command.add_argument("--artifacts", type=Path, required=True)
        command.add_argument("--version", required=True)
        command.add_argument(
            "--no-annotations",
            action="store_true",
            help="omit GitHub error annotations (for negative controls that must fail)",
        )
    args = parser.parse_args(argv)

    if not args.artifacts.is_dir():
        print(f"error: artifact directory {args.artifacts} does not exist", file=sys.stderr)
        return 2
    if args.platform == "macos":
        report = verify_macos(
            args.artifacts,
            args.version,
            args.team_id,
            legacy_bare_binaries=args.legacy_bare_binaries,
        )
    else:
        report = verify_windows(args.artifacts, args.version, args.signer)

    if not report.checked and not report.failures:
        report.fail("no signature checks ran")
    if report.failures:
        print(
            f"\n{len(report.failures)} signature check(s) failed for Cua Driver "
            f"{args.version} ({args.platform}); this release must not be published or installed.",
            file=sys.stderr,
        )
        if not args.no_annotations:
            for failure in report.failures:
                print(
                    f"::error title=Cua Driver release signature::{failure.splitlines()[0]}",
                    file=sys.stderr,
                )
        return 1
    print(f"\nAll {len(report.checked)} {args.platform} signature checks passed for {args.version}.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
