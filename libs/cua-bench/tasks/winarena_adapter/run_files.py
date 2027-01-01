"""The private directory of one run (one session), from setup to evaluation.

Task files have fixed names such as ``settings.json``. Each run keeps its own
copies here, so runs in parallel never grade each other's files.
"""

import tempfile
from pathlib import Path
from typing import Any

_ATTRIBUTE = "_waa_run_files"


def run_dir(session: Any) -> Path:
    """The run's directory, created on first use.

    ``release`` removes it; if the run never gets that far, it goes away with
    the session or at interpreter exit.
    """
    directory = vars(session).get(_ATTRIBUTE)
    if directory is None:
        directory = tempfile.TemporaryDirectory(prefix="waa-run-")
        setattr(session, _ATTRIBUTE, directory)
    return Path(directory.name)


def release(session: Any) -> None:
    """Remove the run's directory."""
    directory = vars(session).pop(_ATTRIBUTE, None)
    if directory is not None:
        directory.cleanup()


def new_file(session: Any, name: str) -> Path:
    """A path called ``name`` that no other caller gets.

    It has its own directory, so a result and its reference may share a name.
    """
    base = Path(name.replace("\\", "/")).name
    if base in ("", ".", ".."):
        raise ValueError(f"not a file name: {name!r}")
    return Path(tempfile.mkdtemp(dir=run_dir(session))) / base
