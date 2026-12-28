"""One-time access to a guest while an image is built in it.

cua-spacesd in a guest answers only to its token, and the host does not know the
one a base image generated for itself. Each build therefore makes a token of its
own and hands it to its guest on a read-only disc that only that VM has:

* Windows bases built by cua read it from the disc at every start of
  cua-spacesd, and never store it. Published Windows images wait for their first
  token instead, and get this one.
* Linux images take it from the disc with cloud-init, which stores it.

:func:`removal_command` puts the guest's own token setup back before the disk is
kept. No step weakens the guest's authentication.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import logging
import secrets
import time
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from cua_sandbox._atomic import staging_dir

logger = logging.getLogger(__name__)

#: The file with the token on the disc of a Windows guest.
BUILD_TOKEN_FILE = "cua-build-token"

#: The exit code of :func:`removal_command` when the token is still in the guest.
REMOVAL_FAILED = 93

#: How long a guest that answers may take to accept the token (cloud-init can
#: deliver it after cua-spacesd has started).
_ACCEPT_TIMEOUT = 300.0

_LINUX_TOKEN = "/etc/cua/env-token"

# Before write_files: keep the token of the base image, if it has one.
_LINUX_KEEP = f"""\
if [ -e {_LINUX_TOKEN} ] && [ ! -e {_LINUX_TOKEN}.cua-build ]; then
  mv {_LINUX_TOKEN} {_LINUX_TOKEN}.cua-build
fi
"""

# After write_files: cua-spacesd's group may read the token, as it may read the
# one of the base; and an image that starts cua-spacesd before cloud-init has
# written the files needs a restart to take it.
_LINUX_ACCEPT = f"""\
user=$(systemctl show -p User --value cua-spacesd.service 2>/dev/null)
if [ -n "$user" ]; then chown "root:$(id -gn "$user")" {_LINUX_TOKEN} && chmod 0640 {_LINUX_TOKEN}; fi
since() {{ systemctl show -p ActiveEnterTimestampMonotonic --value "$1" 2>/dev/null; }}
wrote=$(since cloud-init.service); up=$(since cua-spacesd.service)
if [ "${{wrote:-0}}" -gt 0 ] && [ "${{up:-0}}" -gt "${{wrote:-0}}" ]; then exit 0; fi
systemctl try-restart cua-spacesd.service
"""

_LINUX_REMOVE = f"""\
fail() {{ echo "$1" >&2; exit {REMOVAL_FAILED}; }}
token=$(cat {_LINUX_TOKEN}) && [ -n "$token" ] || fail "the build token is not where it was put"
if [ -e {_LINUX_TOKEN}.cua-build ]; then
  mv -f {_LINUX_TOKEN}.cua-build {_LINUX_TOKEN} || fail "cannot restore the token of the base image"
else
  rm -f {_LINUX_TOKEN} || fail "cannot remove the build token"
fi
rm -rf /var/lib/cloud/instances/__INSTANCE__ /var/lib/cloud/instance || fail "cannot remove the cloud-init data"
if printf "%s\\n" "$token" | grep -rqsF -f - /etc/cua /var/lib/cloud /var/log; then
  fail "the build token is still on the disk"
fi
sync
"""

_WINDOWS_REMOVE = """\
$ErrorActionPreference = 'Stop'
try {
    $file = Join-Path $env:ProgramData 'cua\\spacesd\\token'
    if (Test-Path -LiteralPath $file) {
        $bytes = [Text.Encoding]::UTF8.GetBytes("$(Get-Content -Raw -LiteralPath $file)".Trim())
        $hash = [Security.Cryptography.SHA256]::Create().ComputeHash($bytes)
        if ((($hash | ForEach-Object { $_.ToString('x2') }) -join '') -eq '__TOKEN_SHA256__') {
            Remove-Item -Force -LiteralPath $file
        }
    }
} catch {
    [Console]::Error.WriteLine($_)
    exit __FAILED__
}
exit 0
"""


@dataclass(frozen=True)
class BuildAccess:
    """The token of one build, and the disc that hands it to the guest."""

    os_type: str
    token: str = field(repr=False)
    instance_id: str
    disc: Path


@contextmanager
def build_access(os_type: str, parent: Path) -> Iterator[BuildAccess]:
    """A new token on a private disc in ``parent``. The disc is deleted at the
    end, whatever happened."""
    from cua_sandbox.builder.windows_unattend import _create_data_iso

    token = secrets.token_urlsafe(32)
    instance_id = f"cua-build-{secrets.token_hex(8)}"
    with staging_dir(parent, "cua-build-access-") as directory:
        files = directory / "files"
        files.mkdir(mode=0o700)
        if os_type == "windows":
            label = "CUABUILD"
            (files / BUILD_TOKEN_FILE).write_text(token, encoding="ascii")
        else:
            label = "CIDATA"
            (files / "meta-data").write_text(
                json.dumps({"instance-id": instance_id}), encoding="ascii"
            )
            (files / "user-data").write_text(_linux_user_data(token), encoding="ascii")
        disc = directory / "access.iso"
        _create_data_iso(files, disc, label)
        yield BuildAccess(os_type, token, instance_id, disc)


def _linux_user_data(token: str) -> str:
    # JSON is YAML too, and needs no care with quoting.
    return "#cloud-config\n" + json.dumps(
        {
            "users": [],
            # Once: after a reboot the file holds the token of the build.
            "bootcmd": [["cloud-init-per", "instance", "cua-build", "sh", "-c", _LINUX_KEEP]],
            "write_files": [
                {
                    "path": _LINUX_TOKEN,
                    "owner": "root:root",
                    "permissions": "0600",
                    "content": token,
                }
            ],
            "runcmd": [["sh", "-c", _LINUX_ACCEPT]],
        }
    )


async def connect(url: str, access: BuildAccess, *, ready_timeout: float) -> Any:
    """A client for the cua-spacesd of the build guest, once that has accepted
    the token."""
    from cua_sandbox._sdk import SpacesdNotAvailable, is_env_not_available, native

    sdk_error = native().CuaError
    deadline = time.monotonic() + ready_timeout
    answered = False
    while True:
        try:
            return await _handshake(url, access)
        except sdk_error as error:
            if not is_env_not_available(error) and not answered:
                answered = True
                deadline = min(deadline, time.monotonic() + _ACCEPT_TIMEOUT)
            if time.monotonic() >= deadline:
                if not answered:
                    raise SpacesdNotAvailable(
                        f"cua-spacesd in the build VM did not answer: {error}"
                    ) from error
                raise PermissionError(
                    "cua-spacesd in the build VM did not accept the token of this build. The "
                    "base image has to take one from cloud-init (Linux), be built by this "
                    f"version of cua, or wait for its first token (Windows): {error}"
                ) from error
            logger.debug(f"Waiting for the build VM: {error}")
        await asyncio.sleep(3)


async def _handshake(url: str, access: BuildAccess) -> Any:
    from cua_sandbox._sdk import connect_url

    client = await (await connect_url(url, access.token)).spacesd(15_000)
    if not (await client.capabilities()).initialized:
        # A driver that waits for its first token (bootstrap mode) takes it here;
        # one that has a token accepts only that one.
        await client.call_json("SystemService/Init", json.dumps({"token": access.token}))
        client = await (await connect_url(url, access.token)).spacesd(15_000)
    if access.os_type == "linux":
        # Its last stage may still restart cua-spacesd, in the middle of a step.
        await client.sh(
            "command -v cloud-init >/dev/null 2>&1 && cloud-init status --wait >/dev/null 2>&1; true",
            int(_ACCEPT_TIMEOUT * 1000),
        )
    # An answer to an authenticated call, on the connection the build uses.
    await client.sh("exit 0", 60_000)
    return client


def removal_command(access: BuildAccess) -> str:
    """The guest command that removes every stored copy of the build token.

    It exits with :data:`REMOVAL_FAILED` when one is left. cua-spacesd keeps
    running with the token until the guest is shut down.
    """
    if access.os_type == "windows":
        digest = hashlib.sha256(access.token.encode()).hexdigest()
        script = _WINDOWS_REMOVE.replace("__TOKEN_SHA256__", digest).replace(
            "__FAILED__", str(REMOVAL_FAILED)
        )
        encoded = base64.b64encode(script.encode("utf-16-le")).decode()
        return f"powershell -NoProfile -NonInteractive -EncodedCommand {encoded}"
    script = _LINUX_REMOVE.replace("__INSTANCE__", access.instance_id)
    assert "'" not in script
    return f"sudo bash -c '{script}'"
