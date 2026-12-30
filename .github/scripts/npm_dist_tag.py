#!/usr/bin/env python3
"""Choose the npm dist-tag for publishing a version of one package.

npm refuses to implicitly apply `latest` when a higher version is already
published (E403 "Cannot implicitly apply the latest tag ..."). That happens
legitimately when two releases publish out of order, e.g. 0.63.1 finishing
before 0.63.0. The tag must therefore be derived from the registry state:

  - prerelease version                    -> `next`
  - higher than the current `latest`      -> `latest`
  - lower than the current `latest`       -> `backport-<major>.<minor>`
    (a late release of an older line never moves `latest` backwards)

Usage: npm_dist_tag.py <package> <version>
Prints the tag. Exit 2 on an invalid version, 1 when the registry gives no
answer: only its own "not found" means there is no `latest` yet. Taking an
outage for that would let a late release move `latest` backwards.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
import time

SEMVER = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$")


def parse(version: str) -> tuple[tuple[int, int, int], str | None]:
    match = SEMVER.match(version)
    if not match:
        raise ValueError(f"not a semver version: {version!r}")
    core = (int(match[1]), int(match[2]), int(match[3]))
    return core, match[4]


def dist_tag(version: str, current_latest: str | None) -> str:
    core, prerelease = parse(version)
    if prerelease:
        return "next"
    if not current_latest:
        return "latest"
    latest_core, latest_pre = parse(current_latest)
    if latest_pre or core > latest_core:
        return "latest"
    if core == latest_core:
        return "latest"
    return f"backport-{core[0]}.{core[1]}"


def current_latest(package: str, attempts: int = 4) -> str | None:
    """The version `latest` names on the registry, or None for a new package."""
    for attempt in range(1, attempts + 1):
        result = subprocess.run(
            ["npm", "view", package, "dist-tags.latest", "--json"], capture_output=True, text=True
        )
        try:
            answer = json.loads(result.stdout) if result.stdout.strip() else None
        except ValueError:
            answer = None
        if result.returncode == 0:
            if isinstance(answer, str) and answer:
                return answer
        elif isinstance(answer, dict) and (answer.get("error") or {}).get("code") == "E404":
            return None
        if attempt < attempts:
            time.sleep(attempt * 3)
    raise RuntimeError(f"cannot read the latest version of {package}: {result.stderr.strip()}")


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    package, version = argv[1:]
    try:
        parse(version)
        print(dist_tag(version, current_latest(package)))
    except ValueError as error:
        print(error, file=sys.stderr)
        return 2
    except RuntimeError as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
