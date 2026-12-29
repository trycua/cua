"""Verified downloads for app installers.

The scripts built here run inside the session: they download one https file
into a new private directory, compare its SHA-256 with the pinned one and only
then run the install step. A file that does not match is removed, never
unpacked or executed, and the install raises.
"""

from __future__ import annotations

import base64
import re
import shlex
from typing import Any
from urllib.parse import urlsplit


def _checked(url: str, sha256: str) -> str:
    """The file name in ``url``, once ``url`` and ``sha256`` are well formed."""
    if not re.fullmatch(r"[0-9a-f]{64}", sha256):
        raise ValueError(f"sha256 must be 64 lowercase hex digits, got {sha256!r}")
    parts = urlsplit(url)
    name = parts.path.rsplit("/", 1)[-1]
    if parts.scheme != "https" or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name):
        raise ValueError(f"not an https file URL: {url!r}")
    return name


def posix_install(url: str, sha256: str, then: str, *, cleanup: str = ":") -> str:
    """A shell command that downloads ``url``, verifies it and runs ``then``.

    ``then`` is sh code: ``$file`` is the verified download and ``$work`` its
    private directory. ``cleanup`` always runs before both are removed.
    """
    name = _checked(url, sha256)
    script = f"""set -eu
work=$(mktemp -d)
file="$work"/{name}
trap '{cleanup}; rm -f "$file"; rmdir "$work"' EXIT
url={shlex.quote(url)}
if command -v curl >/dev/null 2>&1; then
  curl -fsSL --proto '=https' --retry 3 -o "$file" "$url"
else
  wget -q -O "$file" "$url"
fi
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$file")
else
  actual=$(shasum -a 256 "$file")
fi
actual=${{actual%% *}}
if [ "$actual" != {sha256} ]; then
  echo "sha256 mismatch for $url: expected {sha256}, got $actual" >&2
  exit 1
fi
{then}
"""
    return f"sh -c {shlex.quote(script)}"


def windows_install(url: str, sha256: str, then: str) -> str:
    """:func:`posix_install` for Windows; ``then`` is PowerShell code."""
    name = _checked(url, sha256)
    quoted_url = url.replace("'", "''")
    script = f"""$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$url = '{quoted_url}'
$work = Join-Path $env:TEMP ([Guid]::NewGuid().ToString())
$file = Join-Path $work '{name}'
$code = 0
try {{
  New-Item -ItemType Directory -Path $work | Out-Null
  Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $file
  $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLowerInvariant()
  if ($actual -ne '{sha256}') {{
    throw "sha256 mismatch for ${{url}}: expected {sha256}, got $actual"
  }}
{then}
}} catch {{
  [Console]::Error.WriteLine($_.Exception.Message)
  $code = 1
}} finally {{
  Remove-Item -LiteralPath $file -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath $work -Force -ErrorAction SilentlyContinue
}}
exit $code
"""
    # Encoded, so that neither cmd.exe nor PowerShell reinterprets a quote.
    encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
    return (
        f"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {encoded}"
    )


async def run_install(session: Any, command: str, what: str, *, timeout: float = 1800) -> None:
    """Run an install command in ``session``; raise if it did not succeed."""
    result = await session.run_command(command, check=False, timeout=timeout)
    # ``return_code`` is always 0 in non-strict sessions; ``exit_code`` is real.
    code = result.get("exit_code", result.get("return_code", 0))
    if code != 0:
        text = "\n".join(p for p in (result.get("stdout"), result.get("stderr")) if p).strip()
        raise RuntimeError(f"{what} install failed: {text[-800:] or f'exit code {code}'}")
