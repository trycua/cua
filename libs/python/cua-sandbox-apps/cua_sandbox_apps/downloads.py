"""Pinned downloads of install scripts.

An install method with a ``download_hash`` promises that its ``download_url``
has that SHA-256. The install script is what runs in the sandbox, on its own,
so the check is a fixed part of the script: :func:`download_block` is the only
code that fetches the file, and :func:`check_install_script` refuses a script
that lacks the block or fetches the file in another way.
"""

from __future__ import annotations

import re
import shlex
from typing import Optional

from .schema import PinnedDownload

_SH_BLOCK = r"""# Pinned download: sets CUA_DOWNLOAD_FILE, or stops the script. Do not edit.
cua_fetch_download() {
    CUA_DOWNLOAD_URL=@URL@
    CUA_DOWNLOAD_SHA256=@SHA256@
    CUA_DOWNLOAD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/cua-download.XXXXXX")" || exit 1
    CUA_DOWNLOAD_FILE="$CUA_DOWNLOAD_DIR/"@NAME@
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --proto-redir '=https' -fsSL --retry 5 \
            -o "$CUA_DOWNLOAD_FILE" "$CUA_DOWNLOAD_URL" || exit 1
    else
        wget -q -O "$CUA_DOWNLOAD_FILE" "$CUA_DOWNLOAD_URL" || exit 1
    fi
    if command -v sha256sum >/dev/null 2>&1; then
        CUA_DOWNLOAD_GOT="$(sha256sum <"$CUA_DOWNLOAD_FILE")" || exit 1
    else
        CUA_DOWNLOAD_GOT="$(shasum -a 256 <"$CUA_DOWNLOAD_FILE")" || exit 1
    fi
    CUA_DOWNLOAD_GOT="${CUA_DOWNLOAD_GOT%% *}"
    if [ "$CUA_DOWNLOAD_GOT" != "$CUA_DOWNLOAD_SHA256" ]; then
        rm -f "$CUA_DOWNLOAD_FILE"
        echo "$CUA_DOWNLOAD_URL: SHA-256 $CUA_DOWNLOAD_GOT is not the pinned $CUA_DOWNLOAD_SHA256; not installing it" >&2
        exit 1
    fi
}
# End of the pinned download.
"""

_PS1_BLOCK = r"""# Pinned download: sets $CuaDownloadFile, or stops the script. Do not edit.
function Get-CuaDownload {
    $Url = @URL@
    $Sha256 = @SHA256@
    try {
        $Dir = Join-Path $env:TEMP ('cua-download-' + [guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path $Dir -ErrorAction Stop | Out-Null
        $File = Join-Path $Dir @NAME@
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri $Url -OutFile $File -UseBasicParsing -ErrorAction Stop
        $Got = (Get-FileHash -LiteralPath $File -Algorithm SHA256 -ErrorAction Stop).Hash
        if ($Got -ne $Sha256) {
            Remove-Item -LiteralPath $File -Force
            throw "SHA-256 $Got is not the pinned $Sha256; not installing it"
        }
    } catch {
        [Console]::Error.WriteLine("${Url}: $_")
        exit 1
    }
    $script:CuaDownloadFile = $File
}
# End of the pinned download.
"""


def pinned_download(app_entry: dict, target_os: str) -> Optional[PinnedDownload]:
    """The download that ``app_entry`` pins for ``target_os``, or None.

    Raises ``ValueError`` when it has a hash that cannot be checked.
    """
    methods = app_entry.get("install_methods") or {}
    method = PinnedDownload.model_validate(methods.get(target_os) or {})
    return method if method.download_hash else None


def download_block(pin: PinnedDownload, target_os: str) -> str:
    """The part of an install script that downloads and checks ``pin``."""
    if not pin.download_url or not pin.download_hash:
        raise ValueError("a pinned download needs a download_url and a download_hash")
    # Installers go by the extension, and the name is safe in every shell.
    name = re.sub(r"[^A-Za-z0-9._-]", "_", pin.download_url.split("?")[0].rsplit("/", 1)[-1])
    name = name.lstrip(".-") or "download"
    if target_os == "windows":
        block, quote = _PS1_BLOCK, lambda value: "'" + value.replace("'", "''") + "'"
    else:
        block, quote = _SH_BLOCK, shlex.quote
    values = {"@URL@": pin.download_url, "@SHA256@": pin.download_hash, "@NAME@": name}
    return re.sub("|".join(values), lambda match: quote(values[match.group()]), block)


def check_install_script(script: str, pin: PinnedDownload, target_os: str) -> None:
    """Raise ``ValueError`` unless ``script`` installs the checked download."""
    before, block, after = script.replace("\r\n", "\n").partition(download_block(pin, target_os))
    if not block:
        raise ValueError("it does not contain the pinned download block, unchanged")
    call, variable = (
        ("Get-CuaDownload", "$CuaDownloadFile")
        if target_os == "windows"
        else ("cua_fetch_download", "CUA_DOWNLOAD_FILE")
    )
    called = re.search(rf"^[ \t]*{call}[ \t]*$", after, re.MULTILINE)
    if not called:
        raise ValueError(f"it does not call {call} on a line of its own")
    if variable not in after[called.end() :]:
        raise ValueError(f"it does not install {variable}")
    if pin.download_url in before + after:
        raise ValueError(f"it fetches {pin.download_url} outside the pinned download block")
