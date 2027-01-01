"""Values Python hands to Rust, such as file uploads, are copied in bulk.

UniFFI's writer ran the interpreter once per byte. The binding is
post-processed (libs/cua/scripts/uniffi-python-postprocess.mjs); the bytes
written must stay the same.
"""

from __future__ import annotations

import array
import sys

import pytest

from cua import _native

PAYLOAD = bytes(range(256)) * 17


def written(write) -> bytes:
    with _native._UniffiRustBuffer.alloc_with_builder() as builder:
        write(builder)
        buffer = builder.finalize()
    try:
        return buffer.data[: buffer.len]
    finally:
        buffer.free()


@pytest.mark.parametrize(
    ("write", "expected"),
    [
        (lambda b: b.write(b""), b""),
        (lambda b: b.write(PAYLOAD), PAYLOAD),
        (lambda b: b.write(bytearray(PAYLOAD)), PAYLOAD),
        (lambda b: b.write(memoryview(PAYLOAD)[1::2]), PAYLOAD[1::2]),
        # The length prefix counts items, so each item is one byte.
        (lambda b: b.write(memoryview(array.array("I", [1, 2, 255]))), b"\x01\x02\xff"),
        (lambda b: b.write_i8(-2), b"\xfe"),
        (lambda b: b.write_u16(0x0102), b"\x01\x02"),
        (lambda b: b.write_i32(-2), b"\xff\xff\xff\xfe"),
        (lambda b: b.write_u64(0x0102030405060708), bytes(range(1, 9))),
        (lambda b: b.write_double(1.0), b"\x3f\xf0" + bytes(6)),
    ],
    ids=["empty", "bytes", "bytearray", "strided-view", "wide-view", "i8", "u16", "i32", "u64", "double"],
)
def test_writes_keep_their_wire_format(write, expected):
    assert written(write) == expected


def test_mixed_writes_survive_buffer_growth():
    def mixed(builder):
        # Crosses the initial 16-byte capacity and several later ones.
        for size in range(64):
            builder.write_i32(size)
            builder.write(PAYLOAD[:size])

    assert written(mixed) == b"".join(size.to_bytes(4, "big") + PAYLOAD[:size] for size in range(64))


@pytest.mark.parametrize(
    ("converter", "value"),
    [
        (_native._UniffiFfiConverterString, "x" * (1 << 20)),
        (_native._UniffiFfiConverterBytes, bytes(1 << 20)),
    ],
    ids=["string", "bytes"],
)
def test_a_large_write_does_not_run_python_per_byte(converter, value):
    lines = 0

    def trace(frame, event, argument):
        nonlocal lines
        lines += event == "line"
        return trace

    previous = sys.gettrace()
    sys.settrace(trace)
    try:
        buffer = converter.lower(value)
    finally:
        sys.settrace(previous)
    size = buffer.len
    buffer.free()
    assert size >= len(value)
    assert lines < 200
