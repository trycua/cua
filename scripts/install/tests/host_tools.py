"""A PATH for running install.sh the same way on every host.

The installer behaves differently when cosign, minisign, QEMU or Docker is
installed, so tests that run it get the host's other tools only, and add fakes
for the ones they exercise.
"""

import os
from pathlib import Path


def _probed(name: str) -> bool:
    return name in ("cosign", "minisign", "docker") or name.startswith("qemu")


def host_tools(directory: Path) -> Path:
    """Fills directory with links to every tool on PATH except the probed ones."""
    directory.mkdir(parents=True)
    for folder in os.environ["PATH"].split(os.pathsep):
        if not os.path.isdir(folder):
            continue
        for tool in Path(folder).iterdir():
            link = directory / tool.name
            if not _probed(tool.name) and not link.is_symlink() and os.access(tool, os.X_OK):
                link.symlink_to(tool)
    return directory


def fake_tool(directory: Path, name: str, body: str = "exit 0\n") -> None:
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / name
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(0o755)
