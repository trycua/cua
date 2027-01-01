"""Commands: the synchronous `sandbox.commands`."""

from __future__ import annotations

from typing import Callable, Dict, Iterable, List, Literal, Optional, Union, overload

from e2b._errors import map_error
from e2b.exceptions import InvalidArgumentException
from e2b.sandbox.commands.command_handle import CommandResult
from e2b.sandbox.commands.main import ProcessInfo
from e2b.sandbox_async.commands.command import Commands as AsyncCommands
from e2b.sandbox_async.commands.command import _bounded
from e2b.sandbox_sync._loop import Loop, proxy, send_chunks
from e2b.sandbox_sync.commands.command_handle import CommandHandle

Username = str
STREAM_INPUT_TIMEOUT = 60.0


class Commands:
    """Executes commands in the sandbox."""

    def __init__(self, inner: AsyncCommands):
        self._c = inner

    list = proxy("_c", AsyncCommands.list)
    kill = proxy("_c", AsyncCommands.kill)
    send_stdin = proxy("_c", AsyncCommands.send_stdin)
    close_stdin = proxy("_c", AsyncCommands.close_stdin)

    @overload
    def run(
        self,
        cmd: str,
        background: Union[Literal[False], None] = None,
        envs: Optional[Dict[str, str]] = None,
        user: Optional[Username] = None,
        cwd: Optional[str] = None,
        on_stdout: Optional[Callable[[str], None]] = None,
        on_stderr: Optional[Callable[[str], None]] = None,
        stdin: Optional[bool] = None,
        timeout: Optional[float] = 60,
        request_timeout: Optional[float] = None,
    ) -> CommandResult: ...

    @overload
    def run(
        self,
        cmd: str,
        background: Literal[True],
        envs: Optional[Dict[str, str]] = None,
        user: Optional[Username] = None,
        cwd: Optional[str] = None,
        on_stdout: Optional[Callable[[str], None]] = None,
        on_stderr: Optional[Callable[[str], None]] = None,
        stdin: Optional[bool] = None,
        timeout: Optional[float] = 60,
        request_timeout: Optional[float] = None,
    ) -> CommandHandle: ...

    def run(
        self,
        cmd: str,
        background: Union[bool, None] = None,
        envs: Optional[Dict[str, str]] = None,
        user: Optional[Username] = None,
        cwd: Optional[str] = None,
        on_stdout: Optional[Callable[[str], None]] = None,
        on_stderr: Optional[Callable[[str], None]] = None,
        stdin: Optional[bool] = None,
        timeout: Optional[float] = 60,
        request_timeout: Optional[float] = None,
    ):
        """Runs `cmd` with `/bin/bash -l -c`. Foreground: waits and returns a
        `CommandResult` (a non-zero exit raises `CommandExitException`).
        Background: returns a `CommandHandle`. The callbacks run on your
        thread, in background inside the handle's `wait()` or iteration, so
        they can use the sandbox."""
        if not background and on_stdout is None and on_stderr is None:
            return Loop.run(
                self._c.run(
                    cmd,
                    None,
                    envs,
                    user,
                    cwd,
                    stdin=stdin,
                    timeout=timeout,
                    request_timeout=request_timeout,
                )
            )
        handle = CommandHandle._attach(
            self._c._start(cmd, envs, user, cwd, bool(stdin), timeout, request_timeout),
            on_stdout=on_stdout,
            on_stderr=on_stderr,
        )
        if background:
            return handle
        try:
            return handle.wait()
        except BaseException:
            # A callback raised, or Ctrl-C: nobody is left to read the output.
            if not handle._h._wait.done():
                handle.disconnect()
            raise

    def connect(
        self,
        pid: int,
        timeout: Optional[float] = 60,
        request_timeout: Optional[float] = None,
    ) -> CommandHandle:
        """Attaches to a running command (new output only). `timeout` seconds
        (0: none) end the connection, not the command: reading the handle then
        raises `TimeoutException`."""

        async def attach():
            try:
                return await _bounded(self._c._m.attach(pid), request_timeout)
            except Exception as e:  # noqa: BLE001
                raise map_error(e, process=pid)

        return CommandHandle._attach(attach(), timeout=timeout)

    def stream_input(
        self,
        pid: int,
        data: Iterable[Union[str, bytes]],
        *,
        timeout: Optional[float] = STREAM_INPUT_TIMEOUT,
    ) -> None:
        """Sends `data` (an iterable of chunks) to the command's stdin in
        order; returns once all of it was delivered."""
        if isinstance(data, (str, bytes, bytearray, memoryview)):
            raise InvalidArgumentException(
                "`data` must be an iterable of str or bytes chunks, not a single "
                "chunk; wrap it in a list, e.g. `stream_input(pid, [data])`."
            )

        send_chunks(lambda: self._c.stream_input(pid, timeout=timeout), data)


__all__ = ["Commands"]
