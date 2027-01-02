#!/usr/bin/env python3
"""Call a cua-driver daemon's typed primitives over its socket or named pipe.

Agents get `apps`, `computer` and `browser`. Tests need the primitives under
them, such as `get_config` and `get_window_state`, which the driver serves to
SDK clients only. This speaks the same JSON lines the SDK does.

    python3 driver_primitives.py <socket> <tool> [<json arguments>]

prints the tool's structured result, or its text when it has none, and exits 1
when the tool failed. `--sessions` in place of a tool lists the sessions of
every SDK and MCP client.
"""

import json
import os
import socket
import sys
import threading
import uuid


class DriverError(RuntimeError):
    """The daemon refused the request or went away."""


class Primitives:
    """One connection, and the driver session that ends with it."""

    def __init__(self, path, timeout=120):
        self.timeout = timeout
        self.session = f"ci-{os.getpid()}-{uuid.uuid4().hex[:8]}"
        if sys.platform == "win32":
            self._socket = None
            self._stream = open(path, "r+b", buffering=0)  # noqa: SIM115
        else:
            self._socket = socket.socket(socket.AF_UNIX)
            self._socket.settimeout(timeout)
            self._socket.connect(path)
            self._stream = self._socket.makefile("rwb")
        self._pending = b""
        self._exchange({"method": "session_begin"}, timeout)

    def close(self):
        self._stream.close()
        if self._socket is not None:
            self._socket.close()

    def disconnect(self):
        """Hang up at once, even while another thread waits for an answer."""
        if self._socket is None:
            raise NotImplementedError("a named pipe cannot be cut off mid-call")
        self._socket.shutdown(socket.SHUT_RDWR)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def _read_line(self, timeout):
        if self._socket is not None:
            self._socket.settimeout(timeout)
            line = self._stream.readline()
        else:
            # A pipe opened as a file has no read timeout of its own.
            found = []

            def read():
                data = self._pending
                while b"\n" not in data:
                    chunk = self._stream.read(65536)
                    if not chunk:
                        break
                    data += chunk
                found.append(data)

            reader = threading.Thread(target=read, daemon=True)
            reader.start()
            reader.join(timeout)
            if not found:
                raise TimeoutError(f"the driver did not answer within {timeout}s")
            line, newline, self._pending = found[0].partition(b"\n")
            line += newline
        if not line.endswith(b"\n"):
            raise DriverError("the driver closed the connection")
        return line

    def _exchange(self, request, timeout):
        request = {**request, "session_id": self.session}
        self._stream.write(json.dumps(request).encode() + b"\n")
        self._stream.flush()
        return json.loads(self._read_line(timeout))

    def list_tools(self):
        return self._exchange({"method": "list"}, self.timeout)["result"]["tools"]

    def sessions(self):
        return self._exchange({"method": "sessions_list"}, self.timeout)["result"]

    def call(self, tool, arguments=None, timeout=None):
        """The MCP-shaped tool result. A refused tool has `isError` set."""
        request = {
            "method": "call",
            "name": tool,
            "args": arguments or {},
            # A refusal then comes back as a result instead of an error line.
            "observation_origin": "mcp_proxy",
        }
        reply = self._exchange(request, timeout or self.timeout)
        if not reply["ok"]:
            raise DriverError(reply.get("error") or "the driver refused the call")
        return reply["result"]


def text_of(result):
    return "\n".join(part["text"] for part in result.get("content", []) if "text" in part)


def main(argv):
    if len(argv) not in (3, 4):
        print(__doc__, file=sys.stderr)
        return 64
    try:
        arguments = json.loads(argv[3]) if len(argv) == 4 else {}
        with Primitives(argv[1]) as driver:
            if argv[2] == "--sessions":
                print(json.dumps(driver.sessions()))
                return 0
            result = driver.call(argv[2], arguments)
    except (OSError, ValueError, DriverError) as error:
        print(f"{argv[2]}: {error}", file=sys.stderr)
        return 1
    if result.get("isError"):
        print(text_of(result), file=sys.stderr)
        return 1
    structured = result.get("structuredContent")
    print(text_of(result) if structured is None else json.dumps(structured, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
