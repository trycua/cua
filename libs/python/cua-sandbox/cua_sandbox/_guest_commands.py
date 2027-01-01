"""Safe shell commands for a guest: environment variables and package installs.

Names, values and package specs can come from a serialized image, so they are
data here. Names and specs are checked, everything is quoted for the shell that
reads it, and on Linux and macOS values travel in a private file instead of on a
command line.
"""

from __future__ import annotations

import base64
import codecs
import logging
import ntpath
import re
import shlex
import uuid
from typing import Any, Iterable, Sequence

logger = logging.getLogger(__name__)

_ENV_NAME_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
_CONTROL_RE = re.compile(r"[\x00-\x1f\x7f-\x9f]")

#: Longest command line ``cmd.exe`` takes.
_WINDOWS_COMMAND_MAX = 8191


# -- environment variables -----------------------------------------------------


def check_env(variables: Iterable[tuple[str, str]]) -> list[tuple[str, str]]:
    """``variables`` as a list, once every name and value is one a shell can hold.

    The errors name the variable and never show its value.
    """
    checked = list(variables)
    for name, value in checked:
        if not isinstance(name, str) or not _ENV_NAME_RE.fullmatch(name):
            raise ValueError(f"Unsafe env var name: {name!r}")
        if not isinstance(value, str):
            raise TypeError(f"env var {name} must be a string, not {type(value).__name__}")
        if "\0" in value:
            raise ValueError(f"env var {name} contains a NUL character")
    return checked


def export_lines(variables: Iterable[tuple[str, str]]) -> list[str]:
    """One POSIX ``export`` statement for each variable."""
    return [f"export {name}={shlex.quote(value)}" for name, value in check_env(variables)]


def _fits_etc_environment(value: str) -> bool:
    """Whether pam_env reads ``value`` back unchanged from ``/etc/environment``.

    The file has no escapes: a line break ends the value, ``#`` starts a comment,
    outer quotes and spaces are dropped, and a final backslash joins two lines.
    """
    return (
        not re.search(r"[\r\n#]", value)
        and value == value.strip()
        and not value.startswith(("'", '"'))
        and not value.endswith("\\")
    )


def sudo_prefix(os_type: str) -> str:
    """``sudo`` for the guest. On macOS it reads the password from standard input,
    so nothing else can be piped into the command that follows."""
    return "echo lume | sudo -S" if os_type == "macos" else "sudo"


def private_guest_path(suffix: str = "") -> str:
    """A new, unpredictable path for a temporary file in a Linux or macOS guest."""
    return f"/tmp/.cua-env-{uuid.uuid4().hex}{suffix}"


#: Run as root with: the uploaded file, the group that may read the result,
#: ``replace`` or ``append``, and how many bytes of the file are for cua-env.sh
#: (the rest is for /etc/environment).
_INSTALL_ENV_SH = r"""set -eu
umask 077
[ -d /etc/profile.d ] || mkdir -m 0755 /etc/profile.d
new="$(mktemp /etc/profile.d/.cua-env.XXXXXX)"
trap 'rm -f "$new"' EXIT
if [ "$3" = append ] && [ -s /etc/profile.d/cua-env.sh ]; then
    cat /etc/profile.d/cua-env.sh >"$new"
else
    echo "#!/bin/sh" >"$new"
fi
head -c "$4" "$1" >>"$new"
chown "0:$2" "$new"
chmod 0640 "$new"
if [ "$(wc -c <"$1")" -gt "$4" ]; then
    [ -e /etc/environment ] || (umask 022; : >/etc/environment)
    [ -z "$(tail -c 1 /etc/environment)" ] || echo >>/etc/environment
    tail -c "+$(($4 + 1))" "$1" >>/etc/environment
fi
mv -f "$new" /etc/profile.d/cua-env.sh
"""


async def write_env(
    executor: Any,
    variables: Iterable[tuple[str, str]],
    os_type: str,
    *,
    layer: bool = False,
) -> dict:
    """Persist ``variables`` in the guest of ``executor``; returns the result of the
    first command that failed, or of the last one.

    Linux and macOS get ``/etc/profile.d/cua-env.sh``, which ``run`` layers source.
    It is readable by root and the group of the guest agent only. Windows gets
    persistent variables, which are literal: ``%NAME%`` is not expanded.

    The variables of the image replace that file, and are machine-wide on Windows.
    Those of an ``env`` layer (``layer=True``) are added to it, and belong to the
    user on Windows. On Linux they are also added to ``/etc/environment``.
    """
    items = check_env(variables)
    result: dict = {"success": True, "return_code": 0}
    if not items:
        return result

    if os_type == "windows":
        scope = "User" if layer else "Machine"
        # Build them all first, so that one that is too long changes nothing.
        for command in [_set_windows_env(name, value, scope) for name, value in items]:
            result = await executor.run_command(command)
            if not result.get("success"):
                break
        return result

    exports = "".join(f"{line}\n" for line in export_lines(items)).encode()
    plain = ""
    if layer and os_type == "linux":
        for name, value in items:
            if _fits_etc_environment(value):
                plain += f"{name}={value}\n"
            else:
                logger.warning(
                    "/etc/environment cannot hold the value of %s; "
                    "it is only set in /etc/profile.d/cua-env.sh",
                    name,
                )
    path = private_guest_path()
    content = base64.b64encode(exports + plain.encode()).decode()
    result = await executor.write_file(path, content, permissions=0o600)
    if not result.get("success"):
        return result
    mode = "append" if layer else "replace"
    return await executor.run_command(
        f"{sudo_prefix(os_type)} sh -c {shlex.quote(_INSTALL_ENV_SH)} cua-env "
        f'{path} "$(id -g)" {mode} {len(exports)}; '
        f"code=$?; rm -f {path}; exit $code"
    )


# -- packages ------------------------------------------------------------------

#: Their specs never contain spaces. Python requirements and paths can.
_NO_SPACES = {"apt", "brew", "choco", "winget"}


def check_packages(manager: str, packages: Iterable[str]) -> list[str]:
    """``packages`` as a list, once each is one package spec for ``manager``.

    It has to be a single argument that the package manager does not read as an
    option. The shell syntax in it is left to the quoting.
    """
    checked = list(packages)
    for spec in checked:
        problem = None
        if not isinstance(spec, str) or not spec.strip():
            problem = "it is empty or not a string"
        elif _CONTROL_RE.search(spec):
            problem = "it contains a control character"
        elif spec.lstrip().startswith("-"):
            problem = "it would be read as an option"
        elif manager in _NO_SPACES and re.search(r"\s", spec):
            problem = "it contains a space; pass each package as its own argument"
        elif manager == "apt" and spec.endswith("-"):
            problem = "apt-get would remove the package"
        if problem:
            raise ValueError(f"Invalid {manager} package {spec!r}: {problem}")
    return checked


# -- Windows -------------------------------------------------------------------


class PowerShellExpression(str):
    """An argument for :func:`powershell_run` that PowerShell evaluates. Only for
    fixed text, never for anything from an image."""


def powershell_quote(value: str) -> str:
    """``value`` as a PowerShell literal string: nothing in it is expanded.

    PowerShell ends such a string at a typographic single quote too.
    """
    return "'" + re.sub("(['\u2018\u2019\u201a\u201b])", r"\1\1", value) + "'"


def powershell_command(script: str) -> str:
    """The command line that runs ``script`` in Windows PowerShell.

    The script is base64, so no other shell on the way (``cmd.exe`` expands
    ``%NAME%`` even inside quotes) can change it.
    """
    script = f"$ProgressPreference = 'SilentlyContinue'; $ErrorActionPreference = 'Stop'; {script}"
    encoded = base64.b64encode(script.encode("utf-16-le")).decode()
    command = f"powershell -NoProfile -NonInteractive -EncodedCommand {encoded}"
    if len(command) > _WINDOWS_COMMAND_MAX:
        raise ValueError(
            f"The Windows command is too long: {len(command)} characters, "
            f"the limit is {_WINDOWS_COMMAND_MAX}"
        )
    return command


def powershell_run(*commands: Sequence[str]) -> str:
    """The command line that runs each program with its arguments, in order, and
    stops with the exit code of the first one that fails."""
    return powershell_command(
        "; ".join(
            f"& {' '.join(_native_argument(arg) for arg in command)}; "
            "if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }"
            for command in commands
        )
    )


#: Prints the folder for temporary files. In base64, because a user name that is
#: not ASCII would arrive in the code page of the console.
WINDOWS_TEMP_COMMAND = powershell_command(
    "[Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([IO.Path]::GetTempPath()))"
)


def windows_script_path(temp_output: str) -> str:
    """A new, unpredictable path for a script, in the folder that
    :data:`WINDOWS_TEMP_COMMAND` printed."""
    folder = base64.b64decode(temp_output.strip(), validate=True).decode("utf-8")
    return ntpath.join(folder, f"cua-{uuid.uuid4().hex}.ps1")


def powershell_file_content(script: str) -> bytes:
    """``script`` as a file. Without the byte order mark, Windows PowerShell reads
    it in the code page of the machine."""
    return codecs.BOM_UTF8 + script.removeprefix("\ufeff").encode("utf-8")


def powershell_run_file(path: str) -> str:
    """The PowerShell code that runs the script at ``path``, deletes it and exits
    with its exit code.

    A script goes in a file because one of a few kilobytes is already longer than a
    Windows command line. By default Windows refuses to run script files.
    """
    file = powershell_quote(path)
    return (
        f"try {{ & powershell -NoProfile -ExecutionPolicy Bypass -File {file} }} "
        f"finally {{ Remove-Item -LiteralPath {file} -Force -ErrorAction SilentlyContinue }}; "
        "exit $LASTEXITCODE"
    )


def _native_argument(argument: str) -> str:
    if isinstance(argument, PowerShellExpression):
        return argument
    # Windows PowerShell passes double quotes on unescaped, and the program then
    # drops them: escape them the way the C runtime reads them.
    return powershell_quote(re.sub(r'(\\*)"', r'\1\1\\"', argument))


def _set_windows_env(name: str, value: str, scope: str) -> str:
    # The error of an uncaught exception would show the script, and the value in it.
    return powershell_command(
        f"try {{ [Environment]::SetEnvironmentVariable('{name}', {powershell_quote(value)}, "
        f"'{scope}') }} catch {{ [Console]::Error.WriteLine('Cannot set {name}: ' + "
        "$_.Exception.GetBaseException().Message); exit 1 }"
    )
