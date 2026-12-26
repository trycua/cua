#!/usr/bin/env python3
"""Exercise a Cua Perception release artifact through a Cua Driver.

The release gate runs this script on each target runner with the Driver that
the canonical installer resolves. It proves the user path end to end:

1. no bundle is installed and ``perception parse`` refuses with ``not_installed``;
2. ``perception install --local`` installs the exact archive bytes;
3. ``perception parse`` runs the installed worker on a real PNG; and
4. ``perception remove`` restores the absent state.

``--catalog`` checks the archive its signed catalog names. The workflow verifies
that signature against the trust root before it runs this script, and the Driver
verifies it again when a user installs the published release. Pull request dry
runs pass the ``--unsigned-archive`` they built instead.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tarfile
from pathlib import Path
from typing import Any, Sequence

EXTENSION_ID = "cua-perception"
VISUAL_REGIONS_SCHEMA = "cua.visual_regions_v1"


class InstallCheckError(RuntimeError):
    """Raised when the installed Driver does not honor the release contract."""


def require(condition: bool, message: str) -> None:
    if not condition:
        raise InstallCheckError(message)


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


class Driver:
    def __init__(self, executable: Path, home: Path) -> None:
        # Resolve so a relative path never falls back to a Driver on PATH.
        self.executable = executable.resolve(strict=True)
        self.environment = dict(os.environ)
        self.environment.update({
            "CUA_DRIVER_RS_HOME": str(home),
            "CUA_DRIVER_RS_TELEMETRY_ENABLED": "false",
            "CUA_TELEMETRY_ENABLED": "false",
        })

    def run(self, arguments: Sequence[str], *, expect_success: bool = True) -> subprocess.CompletedProcess[str]:
        completed = subprocess.run(
            [str(self.executable), *arguments],
            capture_output=True,
            text=True,
            env=self.environment,
            timeout=900,
            check=False,
        )
        if expect_success and completed.returncode != 0:
            raise InstallCheckError(
                f"cua-driver {' '.join(arguments)} exited {completed.returncode}: "
                f"{completed.stderr.strip()[-2000:]}"
            )
        return completed

    def json(self, arguments: Sequence[str], *, expect_success: bool = True) -> dict[str, Any]:
        completed = self.run(arguments, expect_success=expect_success)
        try:
            value = json.loads(completed.stdout)
        except json.JSONDecodeError as error:
            raise InstallCheckError(
                f"cua-driver {' '.join(arguments)} did not print one JSON document: {error}"
            ) from error
        require(isinstance(value, dict), f"cua-driver {' '.join(arguments)} JSON is not an object")
        return value


def check_manifest(archive: Path, *, version: str, target: str, source_sha: str) -> None:
    with tarfile.open(archive, "r:gz") as package:
        manifest = json.load(package.extractfile("extension.json"))
    require(manifest.get("id") == EXTENSION_ID, "the archive is not a Cua Perception bundle")
    require(manifest.get("version") == version, f"archive version {manifest.get('version')!r} != {version}")
    require(manifest.get("target") == target, f"archive target {manifest.get('target')!r} != {target}")
    require(
        manifest.get("corresponding_source_revision") == source_sha,
        "archive corresponding-source revision differs from the release commit",
    )
    files = {item["path"] for item in manifest["files"]}
    require(bool(manifest.get("models")), "the archive lists no models")
    require(bool(manifest.get("components")), "the archive lists no licensed components")
    for name, item in [
        *((f"model {model['path']} license", model["license_file"]) for model in manifest["models"]),
        *((f"component {part['name']} notice", part["notice_file"]) for part in manifest["components"]),
        ("corresponding source", manifest["corresponding_source_file"]),
    ]:
        require(item["path"] in files, f"the archive has no {name}")


def check_absent(driver: Driver, image: Path, capture: Path) -> None:
    status = driver.json(["perception", "status", "--json"])
    require(status.get("installed") is False, "a bundle is already installed in the isolated home")
    refusal = driver.json(
        ["perception", "parse", "--image", str(image), "--capture", str(capture), "--json"],
        expect_success=False,
    )
    require(refusal.get("ok") is False, "parse without a bundle did not fail closed")
    require(
        refusal.get("error", {}).get("code") == "not_installed",
        f"parse without a bundle returned {refusal.get('error')!r}, not not_installed",
    )


def check_status(status: dict[str, Any], *, version: str, target: str, archive_sha256: str) -> None:
    require(status.get("installed") is True, "no bundle is installed after install")
    require(status.get("version") == version, f"installed version {status.get('version')!r} != {version}")
    require(status.get("target") == target, f"installed target {status.get('target')!r} != {target}")
    require(status.get("source") == "local", f"installed source is {status.get('source')!r}")
    require(status.get("archive_sha256") == archive_sha256, "the Driver installed different archive bytes")


def check_parse(result: dict[str, Any], *, version: str, image_sha256: str) -> None:
    require(result.get("schema") == VISUAL_REGIONS_SCHEMA, f"parse schema is {result.get('schema')!r}")
    parser = result.get("parser", {})
    require(parser.get("extension_id") == EXTENSION_ID, "parse came from a different extension")
    require(parser.get("extension_version") == version, "parse came from a different extension version")
    local_input = result.get("local_input", {})
    require(local_input.get("action_eligible") is False, "local image parse claimed action eligibility")
    require(local_input.get("action_authority") == "none", "local image parse claimed action authority")
    require(local_input.get("sha256") == image_sha256, "parse hashed a different image")
    regions = result.get("regions")
    require(isinstance(regions, list) and regions, "parse returned no regions for the fixture")
    for region in regions:
        bounds = region.get("bounds", {})
        require(
            all(isinstance(bounds.get(key), int) and bounds[key] >= 0 for key in ("x", "y", "width", "height")),
            f"region {region.get('id')!r} has invalid bounds",
        )
        confidence = region.get("confidence")
        require(
            isinstance(confidence, (int, float)) and 0 <= confidence <= 1,
            f"region {region.get('id')!r} has invalid confidence",
        )


def run_check(arguments: argparse.Namespace) -> dict[str, Any]:
    archive = arguments.unsigned_archive
    payload: dict[str, Any] = {}
    if arguments.catalog is not None:
        payload = json.loads(arguments.catalog.read_text(encoding="utf-8"))["payload"]
        require(payload["version"] == arguments.version, "catalog version differs from the release")
        require(payload["target"] == arguments.target, "catalog target differs from the runner target")
        require(
            payload["corresponding_source_revision"] == arguments.source_sha,
            "catalog source revision differs from the release commit",
        )
        archive = arguments.catalog.parent / payload["archive"]
        require(archive.is_file(), f"catalog archive is missing beside the catalog: {payload['archive']}")
    archive_sha256 = file_sha256(archive)
    require(
        payload.get("archive_sha256", archive_sha256) == archive_sha256,
        "catalog archive digest differs",
    )
    check_manifest(
        archive, version=arguments.version, target=arguments.target, source_sha=arguments.source_sha,
    )
    require(not arguments.home.exists(), f"isolated Driver home already exists: {arguments.home}")
    arguments.home.mkdir(parents=True)
    capture = arguments.home.parent / f"{arguments.home.name}-capture.json"
    capture.write_text(
        json.dumps({"source": {"kind": "primary_desktop", "display_id": "primary"}}) + "\n",
        encoding="utf-8",
    )
    driver = Driver(arguments.driver, arguments.home)
    image_sha256 = file_sha256(arguments.image)

    version_output = driver.run(["--version"]).stdout.strip()
    check_absent(driver, arguments.image, capture)
    driver.run(["perception", "install", "--local", str(archive)])
    status = driver.json(["perception", "status", "--json"])
    check_status(
        status, version=arguments.version, target=arguments.target, archive_sha256=archive_sha256,
    )
    parse = driver.json([
        "perception", "parse", "--image", str(arguments.image), "--capture", str(capture), "--json",
    ])
    check_parse(parse, version=arguments.version, image_sha256=image_sha256)
    driver.run(["perception", "remove"])
    removed = driver.json(["perception", "status", "--json"])
    require(removed.get("installed") is False, "the bundle is still installed after remove")

    return {
        "driver_version": version_output,
        "extension_version": arguments.version,
        "target": arguments.target,
        "source_sha": arguments.source_sha,
        "catalog_version": payload.get("catalog_version"),
        "archive_sha256": archive_sha256,
        "parse_region_count": len(parse["regions"]),
        "parse_timing": parse.get("timing"),
        "checks": ["absent-not-installed", "install", "real-parse", "remove"],
    }


def parse_arguments(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--driver", required=True, type=Path)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--catalog", type=Path, help="signed catalog beside its archive")
    source.add_argument(
        "--unsigned-archive", type=Path,
        help="unsigned archive a pull request dry run built",
    )
    parser.add_argument("--version", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--image", required=True, type=Path)
    parser.add_argument("--home", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    arguments = parse_arguments(sys.argv[1:] if argv is None else argv)
    try:
        evidence = run_check(arguments)
    except InstallCheckError as error:
        print(f"::error title=Cua Perception install check::{error}", file=sys.stderr)
        return 1
    arguments.evidence.write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(evidence, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
