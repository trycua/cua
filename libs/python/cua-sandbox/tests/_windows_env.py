"""A Windows guest: no ``bash``, short command lines, and PowerShell, of which it
knows just enough to run a script file."""

from __future__ import annotations

import base64
import re
from types import SimpleNamespace
from typing import Any, Optional

from cua_sandbox._guest_commands import WINDOWS_TEMP_COMMAND

from tests._fake_env import FakeEnv, FakeProcess

ENCODED = "powershell -NoProfile -NonInteractive -EncodedCommand "
RUN_FILE = re.compile(
    r"try \{ & powershell -NoProfile -ExecutionPolicy Bypass -File '((?:[^']|'')+)' \} "
    r"finally \{ Remove-Item -LiteralPath '\1' -Force -ErrorAction SilentlyContinue \}; "
    r"exit \$LASTEXITCODE"
)


class WindowsEnv(FakeEnv):
    def __init__(self, temp: str = "C:\\Users\\O'Brien é\\AppData\\Local\\Temp\\") -> None:
        super().__init__(os_family="windows")
        self.temp = temp
        self.exit_code = 0  # of the scripts
        self.ran: list[bytes] = []  # the content of each script file that was run
        self.terminal_ran: list[bytes] = []

    def _run_file(self, code: str) -> Optional[bytes]:
        found = RUN_FILE.search(code)
        return self.files.pop(found[1].replace("''", "'"), None) if found else None

    async def sh(self, line: str, timeout_ms: Optional[int]) -> Any:
        self._record("sh", line, timeout_ms)
        if len(line) > 8191:
            return _output(1, stderr=b"The command line is too long.\r\n")
        if not line.startswith(ENCODED):
            return _output(1, stderr=f"'{line.split()[0]}' is not recognized\r\n".encode())
        if line == WINDOWS_TEMP_COMMAND:
            return _output(0, stdout=base64.b64encode(self.temp.encode()) + b"\r\n")
        code = base64.b64decode(line.removeprefix(ENCODED)).decode("utf-16-le")
        script = self._run_file(code)
        if script is None:
            return _output(1, stderr=b"no such script file\r\n")
        self.ran.append(script)
        return _output(self.exit_code, stdout=b"done\r\n")

    async def spawn(self, command: Any) -> FakeProcess:
        process = await super().spawn(command)
        assert command.program == "powershell.exe"
        script = self._run_file(command.args[-1])
        if script is not None:
            self.terminal_ran.append(script)
        return process


def _output(code: int, stdout: bytes = b"", stderr: bytes = b"") -> Any:
    end = SimpleNamespace(code=code, signal=None, timed_out=False, error=None, success=code == 0)
    return SimpleNamespace(exit=end, stdout=stdout, stderr=stderr, pty=b"")
