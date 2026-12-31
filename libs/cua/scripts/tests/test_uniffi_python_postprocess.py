"""Contract tests for libs/cua/scripts/uniffi-python-postprocess.mjs."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "uniffi-python-postprocess.mjs"

# What the pinned UniFFI emits, cut down to the parts the post-process rewrites.
GENERATED = """\
import sys

class _UniffiRustBufferBuilder:
    @contextlib.contextmanager
    def _reserve(self, num_bytes):
        if self.rbuf.len + num_bytes > self.rbuf.capacity:
            self.rbuf = _UniffiRustBuffer.reserve(self.rbuf, num_bytes)
        yield None
        self.rbuf.len += num_bytes

    def _pack_into(self, size, format, value):
        with self._reserve(size):
            # XXX TODO: I feel like I should be able to use `struct.pack_into` here but can't figure it out.
            for i, byte in enumerate(struct.pack(format, value)):
                self.rbuf.data[self.rbuf.len + i] = byte

    def write(self, value):
        with self._reserve(len(value)):
            for i, byte in enumerate(value):
                self.rbuf.data[self.rbuf.len + i] = byte

    def write_i8(self, v):
        self._pack_into(1, ">b", v)

class Cua:
    def __del__(self):
        # In case of partial initialization of instances.
        handle = getattr(self, "_handle", None)
        if handle is not None:
            _uniffi_rust_call(_UniffiLib.uniffi_cua_sdk_fn_free_cua, handle)
"""


def postprocess(source: str) -> subprocess.CompletedProcess[str]:
    code = (
        f"import {{ postprocessPython }} from {json.dumps(SCRIPT.as_uri())}\n"
        "import fs from 'node:fs'\n"
        "process.stdout.write(postprocessPython(fs.readFileSync(0, 'utf8')))"
    )
    return subprocess.run(
        ["node", "--input-type=module", "-e", code],
        input=source,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )


def test_buffer_writes_become_one_bulk_copy():
    result = postprocess(GENERATED)
    assert result.returncode == 0, result.stderr
    assert result.stdout.count("ctypes.memmove(") == 1
    assert "enumerate(" not in result.stdout
    assert "_reserve(" not in result.stdout
    assert '    def write_i8(self, v):\n        self._pack_into(1, ">b", v)\n' in result.stdout


@pytest.mark.parametrize(
    ("old", "new"),
    [
        ("        yield None\n", "        yield\n"),
        ("enumerate(value)", "enumerate(bytes(value))"),
        ("class Cua:", "    def write_raw(self, v):\n        with self._reserve(1):\n            pass\n\nclass Cua:"),
    ],
    ids=["reserve", "write", "another-reserve-caller"],
)
def test_a_changed_buffer_writer_fails_generation(old, new):
    assert old in GENERATED
    result = postprocess(GENERATED.replace(old, new))
    assert result.returncode != 0
    assert "buffer writer changed shape" in result.stderr
