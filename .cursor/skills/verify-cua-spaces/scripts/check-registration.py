"""Validate the isolated spaces-desk registration in cua spaces ls --json."""

import json
import sys


def check(spaces, space_id, name):
    if len(spaces) != 1:
        raise ValueError(f"expected one isolated Space, found {len(spaces)}")
    space = spaces[0]
    for field, expected in (("id", space_id), ("name", name), ("provider", "direct")):
        if space.get(field) != expected:
            raise ValueError(f"expected {field}={expected!r}, got {space.get(field)!r}")
    if not space.get("spacesd_version"):
        raise ValueError("missing spacesd version")
    if "desktop_stream" not in space.get("features", []):
        raise ValueError("missing desktop_stream")


if __name__ == "__main__":
    try:
        check(json.load(sys.stdin)["spaces"], *sys.argv[1:])
    except (KeyError, ValueError) as error:
        sys.exit(f"invalid registration: {error}")
    print("registered:", sys.argv[1])
