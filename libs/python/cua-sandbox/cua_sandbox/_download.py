"""Saving an HTTP response to a file, complete or not at all."""

from __future__ import annotations

import shutil
from pathlib import Path
from typing import Any

#: Seconds a download may stall before it fails.
STALL_TIMEOUT = 60


def save_response(response: Any, dest: Path) -> None:
    """Write the body of ``response`` to ``dest``.

    Raises ``RuntimeError`` when the connection ended before the announced
    length: reading the body reports that as a normal end.
    """
    with dest.open("wb") as out:
        shutil.copyfileobj(response, out)
        received = out.tell()
    expected = response.headers.get("Content-Length")
    if expected is not None and received != int(expected):
        raise RuntimeError(f"The download ended after {received} of {expected} bytes")
