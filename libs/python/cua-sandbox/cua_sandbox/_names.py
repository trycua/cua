"""Names that become file names, command arguments and VM names."""

from __future__ import annotations

import re

_SANDBOX_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
_WINDOWS_RESERVED = frozenset(
    {
        "CON",
        "PRN",
        "AUX",
        "NUL",
        *(f"COM{i}" for i in range(10)),
        *(f"LPT{i}" for i in range(10)),
    }
)


def _validate(value: str, label: str) -> str:
    if (
        not isinstance(value, str)
        or not _SANDBOX_NAME.fullmatch(value)
        or value.endswith(".")
        or ".." in value
    ):
        raise ValueError(
            f"Invalid {label} {value!r}: use 1 to 64 letters, digits, '.', '_' or '-', "
            "starting with a letter or digit, without '..' or a trailing '.'"
        )
    if value.split(".", 1)[0].upper() in _WINDOWS_RESERVED:
        raise ValueError(
            f"Invalid {label} {value!r}: Windows reserved device names are not allowed"
        )
    return value


def validate_sandbox_name(name: str) -> str:
    """Return ``name`` when it is safe in file names and command arguments."""
    return _validate(name, "sandbox name")


def validate_image_version(version: str) -> str:
    """Return ``version`` when it is safe in the file name of a cached image."""
    return _validate(version, "image version")
