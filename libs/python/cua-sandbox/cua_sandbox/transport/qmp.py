"""QMPTransport — control a QEMU VM directly via QMP (no guest agent required).

Uses the QEMU Machine Protocol to provide mouse, keyboard, and screenshot
control without any agent installed inside the guest OS.
This enables sandboxing of stock OS images (e.g. Android-x86, raw Linux ISOs).

QMP commands used:
  - screendump          → screenshot (PNG or JPEG from PPM)
  - input-send-event    → mouse move, click, scroll
  - send-key            → keyboard input
  - query-status        → VM status checks

For shell access, this transport uses QEMU Guest Agent (QGA) over virtio-serial
when available, or raises NotImplementedError for raw VMs without an agent.
"""

from __future__ import annotations

import asyncio
import json
import logging
import math
import struct
import tempfile
import uuid
from collections.abc import Sequence
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from cua_sandbox import _qmp
from cua_sandbox.transport.base import Transport

logger = logging.getLogger(__name__)

# ── QMP key name mapping ─────────────────────────────────────────────────────
# Maps common key names to QEMU QCode values.
# Full list: https://github.com/qemu/qemu/blob/master/ui/input-keymap-qcode-to-qnum.c

_KEY_MAP: Dict[str, str] = {
    # Letters
    **{c: c for c in "abcdefghijklmnopqrstuvwxyz"},
    # Numbers
    **{str(i): str(i) for i in range(10)},
    # Special keys
    "enter": "ret",
    "return": "ret",
    "ret": "ret",
    "escape": "esc",
    "esc": "esc",
    "tab": "tab",
    "space": "spc",
    " ": "spc",
    "backspace": "backspace",
    "delete": "delete",
    "del": "delete",
    "insert": "insert",
    "ins": "insert",
    "home": "home",
    "end": "end",
    "pageup": "pgup",
    "page_up": "pgup",
    "pgup": "pgup",
    "pagedown": "pgdn",
    "page_down": "pgdn",
    "pgdn": "pgdn",
    "up": "up",
    "down": "down",
    "left": "left",
    "right": "right",
    # Modifiers
    "shift": "shift",
    "ctrl": "ctrl",
    "control": "ctrl",
    "alt": "alt",
    "meta": "meta_l",
    "super": "meta_l",
    "command": "meta_l",
    "cmd": "meta_l",
    "win": "meta_l",
    # Function keys
    **{f"f{i}": f"f{i}" for i in range(1, 13)},
    # Punctuation
    "-": "minus",
    "=": "equal",
    "[": "bracket_left",
    "]": "bracket_right",
    "\\": "backslash",
    ";": "semicolon",
    "'": "apostrophe",
    ",": "comma",
    ".": "dot",
    "/": "slash",
    "`": "grave_accent",
}

#: What each character is typed with on a US keyboard: a key, and whether Shift is held.
_TEXT_KEYS: Dict[str, Tuple[str, bool]] = {
    **{ch: (code, False) for ch, code in _KEY_MAP.items() if len(ch) == 1},
    **{ch.upper(): (ch, True) for ch in "abcdefghijklmnopqrstuvwxyz"},
    **{
        shifted: (_KEY_MAP[plain], True)
        for shifted, plain in zip('~!@#$%^&*()_+{}|:"<>?', "`1234567890-=[]\\;',./")
    },
    "\n": ("ret", False),
    "\t": ("tab", False),
}

#: Seconds QEMU may take to answer a command.
_REPLY_TIMEOUT = 30.0

#: Makes QEMU's JSON parser drop incomplete input ("Forcing the JSON parser into
#: known-good state" in QEMU's qmp-spec). It answers with an error without an id.
_RESET_PARSER = b"\xff\n"

_BUTTONS = ("left", "middle", "right")


class QMPTransport(Transport):
    """Transport that controls a QEMU VM via QMP socket.

    Provides screenshot, mouse, and keyboard control without any guest agent.
    Shell commands require QEMU Guest Agent (virtio-serial) in the guest.

    ``qmp_socket`` is the path of the UNIX socket QMP listens on. Without it,
    ``qmp_port`` is the number the runtime gave the VM (its socket is looked
    up), or a real TCP port. Do not open QMP on TCP for a guest you do not
    trust: with user-mode networking the guest reaches the host's loopback,
    and QMP can run commands on the host.
    """

    def __init__(
        self,
        qmp_host: str = "127.0.0.1",
        qmp_port: int = 4444,
        *,
        qmp_socket: Optional[str | Path] = None,
        guest_agent_port: Optional[int] = None,
        screen_width: Optional[int] = None,
        screen_height: Optional[int] = None,
        environment: str = "linux",
    ):
        self._host = qmp_host
        self._port = qmp_port
        # A sandbox's number is looked up once: after the VM stops, it is just a free TCP port.
        self._socket = qmp_socket or _qmp.local_socket(qmp_host, qmp_port)
        self._ga_port = guest_agent_port
        # Measured before the first pointer event when not given.
        self._screen_w = screen_width
        self._screen_h = screen_height
        self._environment = environment
        self._reader: Optional[asyncio.StreamReader] = None
        self._writer: Optional[asyncio.StreamWriter] = None
        self._lock = asyncio.Lock()  # one command at a time, so replies cannot be mixed up
        # Whether everything QEMU sent for earlier commands has been read. If not
        # (an error without an id, of which one request can cause several, a
        # timeout, a cancelled caller), the next command resyncs first. It does not
        # reconnect: only the owner calls connect(), and the button release after a
        # failed drag needs this connection.
        self._in_step = True

    # ── Connection lifecycle ──────────────────────────────────────────────

    async def connect(self) -> None:
        if self._socket is not None:
            reader, writer = await _qmp.open_connection(self._socket)
        else:
            reader, writer = await _qmp.open_port(self._host, self._port, remote=True)
        await _qmp.read_greeting(reader, writer, timeout=10)
        self._reader, self._writer = reader, writer
        self._in_step = True
        # Negotiate capabilities
        try:
            await self._execute("qmp_capabilities")
        except BaseException:
            self._reader = self._writer = None
            writer.close()
            raise
        logger.info(f"QMP connected to {self._socket or f'{self._host}:{self._port}'}")

    async def disconnect(self) -> None:
        if self._writer:
            self._writer.close()
            try:
                await self._writer.wait_closed()
            except Exception:
                pass
            self._writer = None
            self._reader = None

    # ── Low-level QMP protocol ────────────────────────────────────────────

    async def _execute(self, command: str, arguments: Optional[Dict] = None) -> Dict:
        """Send a QMP command and return the response."""
        assert self._writer and self._reader, "QMP not connected"
        command_id = uuid.uuid4().hex
        msg: Dict[str, Any] = {"execute": command, "id": command_id}
        if arguments:
            msg["arguments"] = arguments
        payload = _encode(msg)
        async with self._lock:
            assert self._writer, "QMP not connected"
            sync_id = None if self._in_step else uuid.uuid4().hex
            if sync_id is not None:
                payload = (
                    _RESET_PARSER + _encode({"execute": "query-version", "id": sync_id}) + payload
                )
            # Until the reply to this command is read, there may be more to come for it.
            self._in_step = False
            try:
                async with asyncio.timeout(_REPLY_TIMEOUT):
                    # In one write: QEMU gets the command even if it answers the sync too late.
                    self._writer.write(payload)
                    await self._writer.drain()
                    if sync_id is not None:
                        while (await self._read_response(sync_id)).get("id") != sync_id:
                            pass  # an error without an id, from before the sync
                    reply = await self._read_response(command_id)
            except TimeoutError as exc:
                raise TimeoutError(
                    f"QEMU did not answer {command} within {_REPLY_TIMEOUT:g}s"
                ) from exc
            self._in_step = reply.get("id") == command_id
        if "error" in reply:
            raise RuntimeError(f"QMP error: {reply['error']}")
        return reply

    async def _read_response(self, command_id: str) -> Dict:
        """Read the reply to ``command_id``, or an error that has no id.

        QEMU repeats the id of a command in its reply, except in an error from
        before it read the id: input that is not JSON, or not an object. Skips
        events, replies to other commands, and anything else without an id.
        """
        assert self._reader
        while True:
            line = await self._reader.readline()
            if not line:
                raise ConnectionError("QMP connection closed")
            try:
                data = json.loads(line)
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise RuntimeError(f"Invalid QMP JSON response: {line!r}") from exc
            if "event" in data:
                continue
            if data.get("id") == command_id or ("error" in data and "id" not in data):
                return data

    # ── Transport interface ───────────────────────────────────────────────

    async def send(self, action: str, **params: Any) -> Any:
        """Dispatch interface actions to QMP commands."""
        handler = _ACTION_DISPATCH.get(action)
        if handler:
            return await handler(self, **params)
        raise NotImplementedError(
            f"QMP transport does not support action {action!r}. "
            f"Supported: {', '.join(sorted(_ACTION_DISPATCH.keys()))}"
        )

    async def _screendump(self) -> bytes:
        """The screen as a PPM file. Notes its size, which pointer events need."""
        # A private directory of its own: a concurrent screenshot does not overwrite
        # the file, and nothing is left when the transport is never closed.
        with tempfile.TemporaryDirectory(prefix="cua-qmp-") as directory:
            ppm_file = Path(directory) / "screen.ppm"
            await self._execute("screendump", {"filename": str(ppm_file)})
            # Give QEMU a moment to write the file
            await asyncio.sleep(0.1)
            if not ppm_file.exists():
                raise RuntimeError(f"screendump failed — {ppm_file} not created")
            ppm_data = ppm_file.read_bytes()
        w, h = _ppm_dimensions(ppm_data)
        if not w or not h:
            raise RuntimeError("screendump failed: QEMU wrote no PPM image")
        self._screen_w, self._screen_h = w, h
        return ppm_data

    async def screenshot(self, format: str = "png", quality: int = 95) -> bytes:
        """Capture a screenshot from a QMP screendump."""
        from cua_sandbox.transport.base import convert_screenshot

        ppm = await self._screendump()
        if format.lower() in ("jpeg", "jpg"):
            # Pillow reads QEMU's 8-bit RGB frames directly. Other layouts keep the PNG parser.
            width, height = _ppm_dimensions(ppm)
            header = b"P6\n%d %d\n255\n" % (width, height)
            if (
                width > 0
                and height > 0
                and ppm.startswith(header)
                and len(ppm) == len(header) + width * height * 3
            ):
                return convert_screenshot(ppm, format, quality)
        return convert_screenshot(_ppm_to_png(ppm), format, quality)

    async def get_screen_size(self) -> Dict[str, int]:
        w, h = _ppm_dimensions(await self._screendump())
        return {"width": w, "height": h}

    async def get_environment(self) -> str:
        return self._environment

    # ── Mouse actions ─────────────────────────────────────────────────────

    async def _position(self, x: Optional[int], y: Optional[int]) -> List[Dict]:
        """The events that put the pointer on the pixel (x, y): none without one,
        which leaves the pointer where it is."""
        if x is None or y is None:
            return []
        if self._screen_w is None or self._screen_h is None:
            await self._screendump()
        assert self._screen_w is not None and self._screen_h is not None
        return [
            {"type": "abs", "data": {"axis": "x", "value": _abs_coord(x, self._screen_w)}},
            {"type": "abs", "data": {"axis": "y", "value": _abs_coord(y, self._screen_h)}},
        ]

    async def _mouse_move(self, x: int, y: int, **_: Any) -> None:
        """Move the mouse to absolute coordinates via input-send-event."""
        await self._execute(
            "input-send-event",
            {
                "events": [
                    *await self._position(x, y),
                ]
            },
        )

    async def _mouse_click(self, x: int, y: int, button: str = "left", **_: Any) -> None:
        """Move to (x,y) then press+release a mouse button.

        Two commands: the mouse reports its buttons to the guest once per command,
        so a press that is released in the same one never happened for the guest.
        """
        try:
            await self._mouse_down(x, y, button)
            await self._mouse_up(x, y, button)
        except (asyncio.CancelledError, TimeoutError):
            # QEMU may have the press already, or run it later.
            await self._release_button(x, y, button)
            raise

    async def _mouse_double_click(self, x: int, y: int, **_: Any) -> None:
        await self._mouse_click(x, y, "left")
        await asyncio.sleep(0.05)
        await self._mouse_click(x, y, "left")

    async def _mouse_right_click(self, x: int, y: int, **_: Any) -> None:
        await self._mouse_click(x, y, "right")

    async def _mouse_down(
        self, x: Optional[int] = None, y: Optional[int] = None, button: str = "left", **_: Any
    ) -> None:
        btn = _qmp_btn(button)
        await self._execute(
            "input-send-event",
            {
                "events": [
                    *await self._position(x, y),
                    {"type": "btn", "data": {"down": True, "button": btn}},
                ]
            },
        )

    async def _mouse_up(
        self, x: Optional[int] = None, y: Optional[int] = None, button: str = "left", **_: Any
    ) -> None:
        btn = _qmp_btn(button)
        await self._execute(
            "input-send-event",
            {
                "events": [
                    *await self._position(x, y),
                    {"type": "btn", "data": {"down": False, "button": btn}},
                ]
            },
        )

    async def _mouse_scroll(
        self, x: int, y: int, scroll_x: int = 0, scroll_y: int = 3, **_: Any
    ) -> None:
        """Scroll by pressing the wheel buttons, once per notch: positive
        ``scroll_y`` is up, positive ``scroll_x`` is right."""
        # Move to position first
        await self._mouse_move(x, y)
        presses = ["wheel-up" if scroll_y > 0 else "wheel-down"] * _notches(scroll_y)
        presses += ["wheel-right" if scroll_x > 0 else "wheel-left"] * _notches(scroll_x)
        for btn_name in presses:
            await self._execute(
                "input-send-event",
                {
                    "events": [
                        {"type": "btn", "data": {"down": True, "button": btn_name}},
                        {"type": "btn", "data": {"down": False, "button": btn_name}},
                    ]
                },
            )

    async def _drag(
        self,
        path: Optional[Sequence[Sequence[int | float]]] = None,
        start_x: Optional[int | float] = None,
        start_y: Optional[int | float] = None,
        end_x: Optional[int | float] = None,
        end_y: Optional[int | float] = None,
        button: str = "left",
        **_: Any,
    ) -> None:
        """Press at the first point, move through each segment, and release at the last.

        Accepts ``path`` (the sequence of ``(x, y)`` waypoints sent by ``Mouse.drag``)
        or legacy ``start_x``/``start_y``/``end_x``/``end_y`` coordinates when ``path``
        is omitted.
        """
        points = _normalize_drag_path(path, start_x, start_y, end_x, end_y)
        sx, sy = points[0]
        ex, ey = points[-1]
        try:
            await self._mouse_down(sx, sy, button)
        except (asyncio.CancelledError, TimeoutError):
            # QEMU may have the command already, or run it later.
            await self._release_button(sx, sy, button)
            raise
        last_x, last_y = sx, sy
        try:
            await asyncio.sleep(0.05)
            # Interpolate a few intermediate points per segment for smoother drag
            steps = 10
            for (x0, y0), (x1, y1) in zip(points, points[1:]):
                for i in range(1, steps + 1):
                    ix = x0 + (x1 - x0) * i // steps
                    iy = y0 + (y1 - y0) * i // steps
                    await self._mouse_move(ix, iy)
                    last_x, last_y = ix, iy
                    await asyncio.sleep(0.01)
        except BaseException:
            await self._release_button(last_x, last_y, button)
            raise
        await self._mouse_up(ex, ey, button)

    async def _release_button(self, x: int, y: int, button: str) -> None:
        """Release the button of a click or drag that failed."""
        try:
            await self._mouse_up(x, y, button)
        except Exception:
            logger.debug("QMP: best-effort mouse_up during cleanup failed", exc_info=True)

    # ── Keyboard actions ──────────────────────────────────────────────────

    async def _type_text(self, text: str, **_: Any) -> None:
        """Type text character by character via send-key, on a US keyboard.

        Raises ``ValueError``, and types nothing, when a character has no key there.
        """
        text = text.replace("\r\n", "\n").replace("\r", "\n")
        unmapped = sum(ch not in _TEXT_KEYS for ch in text)
        if unmapped:
            raise ValueError(
                f"{unmapped} character(s) of the text are not on a US keyboard, "
                "the only one QMP can type on"
            )
        for ch in text:
            qcode, shift = _TEXT_KEYS[ch]
            keys: List[Dict] = []
            if shift:
                keys.append({"type": "qcode", "data": "shift"})
            keys.append({"type": "qcode", "data": qcode})
            await self._execute("send-key", {"keys": keys, "hold-time": 50})
            await asyncio.sleep(0.02)

    async def _hotkey(self, keys: List[str], **_: Any) -> None:
        """Press a key combination via send-key."""
        qcodes = []
        for k in keys:
            qcode = _KEY_MAP.get(k.lower())
            if qcode is None:
                raise ValueError(f"Unknown key {k!r}")
            qcodes.append({"type": "qcode", "data": qcode})
        await self._execute("send-key", {"keys": qcodes, "hold-time": 100})

    async def _key_down(self, key: str, **_: Any) -> None:
        qcode = _KEY_MAP.get(key.lower())
        if qcode is None:
            raise ValueError(f"Unknown key {key!r}")
        await self._execute(
            "input-send-event",
            {
                "events": [
                    {
                        "type": "key",
                        "data": {"down": True, "key": {"type": "qcode", "data": qcode}},
                    },
                ]
            },
        )

    async def _key_up(self, key: str, **_: Any) -> None:
        qcode = _KEY_MAP.get(key.lower())
        if qcode is None:
            raise ValueError(f"Unknown key {key!r}")
        await self._execute(
            "input-send-event",
            {
                "events": [
                    {
                        "type": "key",
                        "data": {"down": False, "key": {"type": "qcode", "data": qcode}},
                    },
                ]
            },
        )

    # ── Shell (via QEMU Guest Agent if available) ─────────────────────────

    async def _run_command(self, command: str, timeout: int = 30, **_: Any) -> Dict:
        """Execute a shell command via QEMU Guest Agent (QGA).

        Requires virtio-serial guest agent running inside the VM.
        Falls back to a helpful error if QGA is not available.
        """
        raise NotImplementedError(
            "Shell commands require QEMU Guest Agent (virtio-serial) inside the guest. "
            "QMPTransport currently supports screenshot, mouse, and keyboard only. "
            "For shell access, use an image with cua-spacesd installed."
        )


# ── Action dispatch table ─────────────────────────────────────────────────

_ACTION_DISPATCH: Dict[str, Any] = {
    # Mouse
    "left_click": QMPTransport._mouse_click,
    "right_click": QMPTransport._mouse_right_click,
    "double_click": QMPTransport._mouse_double_click,
    "move_cursor": QMPTransport._mouse_move,
    "scroll": QMPTransport._mouse_scroll,
    "mouse_down": QMPTransport._mouse_down,
    "mouse_up": QMPTransport._mouse_up,
    "drag": QMPTransport._drag,
    # Keyboard
    "type_text": QMPTransport._type_text,
    "hotkey": QMPTransport._hotkey,
    "key_down": QMPTransport._key_down,
    "key_up": QMPTransport._key_up,
    # Shell
    "run_command": QMPTransport._run_command,
}


# ── PPM → PNG conversion (pure-Python, no Pillow dependency) ──────────────


def _ppm_dimensions(data: bytes) -> Tuple[int, int]:
    """Parse width and height from a PPM (P6) header."""
    try:
        # P6\n<width> <height>\n<maxval>\n<pixels>
        header_end = data.index(b"\n", data.index(b"\n") + 1)
        parts = data[:header_end].split()
        return int(parts[1]), int(parts[2])
    except (ValueError, IndexError):
        return 0, 0


def _ppm_to_png(ppm_data: bytes) -> bytes:
    """Convert a PPM P6 file to PNG using zlib (no external deps)."""
    import zlib

    # Parse PPM header
    idx = 0
    # Magic
    assert ppm_data[:2] == b"P6", "Not a PPM P6 file"
    idx = ppm_data.index(b"\n", idx) + 1
    # Skip comments
    while ppm_data[idx : idx + 1] == b"#":
        idx = ppm_data.index(b"\n", idx) + 1
    # Width Height
    line_end = ppm_data.index(b"\n", idx)
    dims = ppm_data[idx:line_end].split()
    width, height = int(dims[0]), int(dims[1])
    idx = line_end + 1
    # Max value
    line_end = ppm_data.index(b"\n", idx)
    idx = line_end + 1
    # Pixel data (RGB, 3 bytes per pixel)
    pixels = ppm_data[idx:]

    # Build PNG
    def _png_chunk(chunk_type: bytes, data: bytes) -> bytes:
        c = chunk_type + data
        crc = struct.pack(">I", zlib.crc32(c) & 0xFFFFFFFF)
        return struct.pack(">I", len(data)) + c + crc

    # IHDR
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)  # 8-bit RGB
    # IDAT — build raw image data with filter byte 0 per row
    raw = bytearray()
    stride = width * 3
    for y in range(height):
        raw.append(0)  # filter: None
        raw.extend(pixels[y * stride : (y + 1) * stride])
    compressed = zlib.compress(bytes(raw))

    png = b"\x89PNG\r\n\x1a\n"
    png += _png_chunk(b"IHDR", ihdr)
    png += _png_chunk(b"IDAT", compressed)
    png += _png_chunk(b"IEND", b"")
    return png


# ── Helpers ───────────────────────────────────────────────────────────────


def _encode(message: Dict[str, Any]) -> bytes:
    """``message`` as a line of JSON. ``ValueError`` for NaN and infinity, which JSON lacks."""
    return json.dumps(message, allow_nan=False).encode() + b"\n"


def _coerce_coord(value: Any, label: str) -> int:
    """Validate and coerce a numeric drag coordinate to an int."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"Invalid drag {label}: expected a finite number, got {value!r}")
    if isinstance(value, float) and not math.isfinite(value):
        raise ValueError(f"Invalid drag {label}: expected a finite number, got {value!r}")
    return int(round(value))


def _normalize_drag_path(
    path: Optional[Sequence[Sequence[int | float]]],
    start_x: Optional[int | float],
    start_y: Optional[int | float],
    end_x: Optional[int | float],
    end_y: Optional[int | float],
) -> List[Tuple[int, int]]:
    """Validate and normalize drag waypoints into integer ``(x, y)`` pairs."""
    legacy = (start_x, start_y, end_x, end_y)
    if path is None:
        if any(v is None for v in legacy):
            raise ValueError("drag requires 'path' or all four of start_x, start_y, end_x, end_y")
        return [
            (_coerce_coord(start_x, "start_x"), _coerce_coord(start_y, "start_y")),
            (_coerce_coord(end_x, "end_x"), _coerce_coord(end_y, "end_y")),
        ]
    if any(v is not None for v in legacy):
        raise ValueError(
            "drag cannot mix 'path' with legacy start_x/start_y/end_x/end_y coordinates"
        )
    if not isinstance(path, Sequence) or isinstance(path, (str, bytes, bytearray)):
        raise ValueError(
            f"Invalid drag path: expected a sequence of (x, y) points, got {type(path).__name__}"
        )
    if len(path) < 2:
        raise ValueError("drag requires at least 2 points in 'path'")
    points: List[Tuple[int, int]] = []
    for idx, point in enumerate(path):
        if (
            not isinstance(point, Sequence)
            or isinstance(point, (str, bytes, bytearray))
            or len(point) != 2
        ):
            raise ValueError(
                f"Invalid drag point at index {idx}: expected a 2-element (x, y) sequence, "
                f"got {point!r}"
            )
        points.append(
            (
                _coerce_coord(point[0], f"path[{idx}][0]"),
                _coerce_coord(point[1], f"path[{idx}][1]"),
            )
        )
    return points


def _abs_coord(pixel: int | float, screen_max: int) -> int:
    """Convert pixel coordinate to QMP absolute input value (0–32767)."""
    return max(0, min(32767, int(pixel * 32767 // max(screen_max, 1))))


def _qmp_btn(button: str) -> str:
    """``button``, or ``ValueError`` when the mouse has none of that name."""
    if button not in _BUTTONS:
        raise ValueError(f"Unknown mouse button {button!r}: use one of {', '.join(_BUTTONS)}")
    return button


def _notches(amount: int | float) -> int:
    """How often the wheel turns for a scroll of ``amount``: at least once unless it is 0."""
    return max(1, round(abs(amount))) if amount else 0
