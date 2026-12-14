#!/usr/bin/env python3
"""Stage the Cua Driver skill for OpenClaw and ClawHub.

The canonical SKILL.md follows the Agent Skills specification, where
`metadata` maps strings to strings. OpenClaw reads its manifest from
`metadata.openclaw` and needs that child to be a mapping, so this copies the
skill unchanged and adds only that mapping to the staged SKILL.md.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import shutil

OPENCLAW_METADATA = """\
  openclaw:
    requires:
      bins:
        - cua-driver
    envVars:
      - name: CUA_DRIVER_EMBEDDED
        required: false
        description: Set to 1 when a macOS host app launches the driver in embedded mode.
      - name: CUA_DRIVER_HOST_BUNDLE_ID
        required: false
        description: Bundle identifier of the macOS host app in embedded mode.
      - name: CUA_DRIVER_PATH
        required: false
        description: Optional path to a cua-driver binary used by an embedding host.
      - name: CUA_DRIVER_RS_ENABLE_WAYLAND
        required: false
        description: Set to 1 to enable the native Wayland backend.
      - name: CUA_DRIVER_RS_MCP_HTTP_PORT
        required: false
        description: Optional port for the local MCP HTTP endpoint.
      - name: CUA_DRIVER_RS_MCP_HTTP_TOKEN
        required: false
        description: Required host-generated bearer token when the local MCP HTTP endpoint is enabled.
    homepage: https://cua.ai/docs/cua-driver
"""


def openclaw_skill(text: str) -> str:
    """Return SKILL.md with the OpenClaw manifest appended to its metadata block."""
    if not text.startswith("---\n"):
        raise ValueError("SKILL.md must start with YAML frontmatter")
    end = text.find("\n---\n", 3)
    if end < 0:
        raise ValueError("SKILL.md frontmatter is not terminated")
    lines = text[4 : end + 1].splitlines(keepends=True)
    try:
        start = lines.index("metadata:\n")
    except ValueError as error:
        raise ValueError("SKILL.md frontmatter has no top-level metadata block") from error
    stop = start + 1
    while stop < len(lines) and lines[stop].startswith(" "):
        if lines[stop].startswith("  openclaw:"):
            raise ValueError("canonical SKILL.md must not carry metadata.openclaw")
        stop += 1
    lines.insert(stop, OPENCLAW_METADATA)
    return "---\n" + "".join(lines) + text[end + 1 :]


def stage(source: Path, destination: Path) -> None:
    if destination.exists():
        raise ValueError(f"destination already exists: {destination}")
    shutil.copytree(source, destination)
    skill = destination / "SKILL.md"
    skill.write_text(openclaw_skill(skill.read_text(encoding="utf-8")), encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--destination", type=Path, required=True)
    args = parser.parse_args(argv)
    stage(args.source, args.destination)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
