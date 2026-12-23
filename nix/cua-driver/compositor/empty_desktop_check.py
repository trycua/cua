"""Install check: desktop pointer input on an empty desktop is delivered.

With no window under the point, a desktop-scope click (`d`), wheel (`e`)
or drag (`n` motions around a `p` press and release) reaches no client, the
same as a click on a bare X11 root window. The compositor must acknowledge
each with `ok` instead of refusing it. A refusal breaks desktop-scope
input on the empty headless desktop (#7966).

Usage: empty_desktop_check.py <control socket path>
"""

import socket
import sys
import time

HELLO = "cua-inject v1"
COMMANDS = (
    # Left click at the output centre (BTN_LEFT is evdev 272).
    "d 640 512 1 272",
    # One vertical wheel line at the same point.
    "e 640 512 0 15.0",
    # A desktop drag: move, press, move, release.
    "n 600 500",
    "p 600 500 272 1",
    "n 700 540",
    "p 700 540 272 0",
)


def connect(path):
    for _ in range(100):
        try:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.connect(path)
            return sock
        except OSError:
            sock.close()
            time.sleep(0.1)
    sys.exit(f"control socket {path} never accepted a connection")


def main():
    sock = connect(sys.argv[1])
    sock.settimeout(5)
    lines = sock.makefile("r")
    for command, want in ((HELLO, HELLO),) + tuple((c, "ok") for c in COMMANDS):
        sock.sendall(f"{command}\n".encode())
        reply = lines.readline().strip()
        if reply != want:
            sys.exit(f"{command!r} on the empty desktop answered {reply!r}, want {want!r}")
    print("empty-desktop desktop input acknowledged")


main()
