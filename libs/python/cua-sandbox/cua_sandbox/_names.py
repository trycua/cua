"""Names that become file names, command arguments and VM names."""

from __future__ import annotations

import re

_SANDBOX_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")


def validate_sandbox_name(name: str) -> str:
    """Return ``name`` when it is safe in file names and command arguments."""
    if not isinstance(name, str) or not _SANDBOX_NAME.fullmatch(name):
        raise ValueError(
            f"Invalid sandbox name {name!r}: use 1 to 64 letters, digits, '.', '_' or '-', "
            "starting with a letter or digit"
        )
    return name


def validate_image_version(version: str) -> str:
    """Return ``version`` when it is safe in the file name of a cached image."""
    if not isinstance(version, str) or not _SANDBOX_NAME.fullmatch(version):
        raise ValueError(
            f"Invalid image version {version!r}: use 1 to 64 letters, digits, '.', '_' or '-', "
            "starting with a letter or digit"
        )
    return version
