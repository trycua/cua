"""Parse OCI image references into (registry, org, name, reference).

The grammar is the one of the OCI distribution spec. A part that passes is a
plain name: it never holds a ``..`` segment, an empty segment or a control
character, so it is safe in a URL and as a directory name.
"""

from __future__ import annotations

import re

_HOST_LABEL = r"[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?"
_REGISTRY = re.compile(rf"{_HOST_LABEL}(?:\.{_HOST_LABEL})*(?::[0-9]{{1,5}})?")
_NAME_PART = r"[a-z0-9]+(?:(?:\.|_|__|-+)[a-z0-9]+)*"
_ORG = re.compile(_NAME_PART)
_NAME = re.compile(rf"{_NAME_PART}(?:/{_NAME_PART})*")
_TAG = re.compile(r"[A-Za-z0-9_][A-Za-z0-9._-]{0,127}")
_DIGEST = re.compile(r"sha256:[0-9a-f]{64}|sha512:[0-9a-f]{128}")
_MAX_REPOSITORY = 255


def is_digest(reference: str) -> bool:
    """Whether ``reference`` is a valid digest rather than a tag."""
    return _DIGEST.fullmatch(reference) is not None


def validate_parts(registry: str, org: str, name: str, reference: str) -> None:
    """Raise ``ValueError`` unless every part follows the OCI grammar."""
    for what, pattern, value in (
        ("registry", _REGISTRY, registry),
        ("namespace", _ORG, org),
        ("name", _NAME, name),
    ):
        if not pattern.fullmatch(value):
            raise ValueError(f"Invalid image reference: {value!r} is not a valid {what}")
    if not _TAG.fullmatch(reference) and not is_digest(reference):
        raise ValueError(f"Invalid image reference: {reference!r} is not a valid tag or digest")
    if len(f"{org}/{name}") > _MAX_REPOSITORY:
        raise ValueError(
            f"Invalid image reference: the repository is longer than {_MAX_REPOSITORY} characters"
        )


def parse_ref(ref: str) -> tuple[str, str, str, str]:
    """Parse a full or short image reference; ``ValueError`` if it is not valid.

    The last item is the tag, or the digest when there is one: a digest names
    the exact content, so a tag next to it adds nothing.

    Handles:
      ghcr.io/trycua/macos-sequoia-cua:latest -> (ghcr.io, trycua, macos-sequoia-cua, latest)
      acme/desktop:v2                         -> (ghcr.io, acme, desktop, v2)
      linux:24.04                             -> (ghcr.io, trycua, linux, 24.04)
      linux                                   -> (ghcr.io, trycua, linux, latest)
      localhost:5000/acme/desktop             -> (localhost:5000, acme, desktop, latest)
      acme/desktop@sha256:<hex>               -> (ghcr.io, acme, desktop, sha256:<hex>)
      acme/desktop:v2@sha256:<hex>            -> (ghcr.io, acme, desktop, sha256:<hex>)
    """
    tagged, at, digest = ref.partition("@")
    if at and not is_digest(digest):
        raise ValueError(f"Invalid image reference: {digest!r} is not a valid digest")

    # A colon before the last slash belongs to the registry's port.
    directory, slash, last = tagged.rpartition("/")
    last, colon, tag = last.partition(":")
    if not colon:
        tag = "latest"
    elif not _TAG.fullmatch(tag):
        raise ValueError(f"Invalid image reference: {tag!r} is not a valid tag")

    parts = f"{directory}{slash}{last}".split("/")

    if len(parts) >= 3:
        registry = parts[0]
        org = parts[1]
        name = "/".join(parts[2:])
    elif len(parts) == 2:
        registry = "ghcr.io"
        org = parts[0]
        name = parts[1]
    else:
        registry = "ghcr.io"
        org = "trycua"
        name = parts[0]

    # Docker Hub: docker.io -> registry-1.docker.io (the actual API host)
    if registry == "docker.io":
        registry = "registry-1.docker.io"

    reference = digest or tag
    validate_parts(registry, org, name, reference)
    return registry, org, name, reference


def format_ref(registry: str, org: str, name: str, reference: str) -> str:
    """The full reference that :func:`parse_ref` splits into these parts."""
    separator = "@" if is_digest(reference) else ":"
    return f"{registry}/{org}/{name}{separator}{reference}"
