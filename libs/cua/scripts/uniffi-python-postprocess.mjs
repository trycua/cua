/**
 * Post-processing of the UniFFI Python binding (src/cua/_native.py).
 *
 * UniFFI's object template frees the Rust handle in `__del__` through the
 * module globals `_uniffi_rust_call` and `_UniffiLib`. At interpreter exit
 * CPython clears module globals before the last objects are collected, so
 * every live handle printed
 * `Exception ignored in: <function Cua.__del__> ... AttributeError: 'NoneType'
 * object has no attribute 'uniffi_cua_sdk_fn_free_cua'`.
 *
 * The rewrite binds the free function and the call helper as default
 * arguments (evaluated once, at class creation) and skips the free while the
 * interpreter is finalizing: the process is exiting and the OS reclaims the
 * handle, and calling into Rust while Python tears down is not safe.
 *
 * UniFFI also writes strings and byte arrays into a RustBuffer one byte at a
 * time in interpreted Python, which blocks the event loop for hundreds of
 * milliseconds on a file upload of a few megabytes. The rewrite copies each
 * value with one memmove; the bytes written are the same.
 *
 * Every `__del__` and the buffer writer of the generated module must match the
 * template; a UniFFI upgrade that changes them fails generation instead of
 * silently regressing.
 */

const FINALIZER =
  /( {4})def __del__\(self\):\n\1 {4}# In case of partial initialization of instances\.\n\1 {4}handle = getattr\(self, "_handle", None\)\n\1 {4}if handle is not None:\n\1 {8}_uniffi_rust_call\(_UniffiLib\.(uniffi_[A-Za-z0-9_]+_fn_free_[A-Za-z0-9_]+), handle\)\n/g

const BUFFER_WRITER = `    @contextlib.contextmanager
    def _reserve(self, num_bytes):
        if self.rbuf.len + num_bytes > self.rbuf.capacity:
            self.rbuf = _UniffiRustBuffer.reserve(self.rbuf, num_bytes)
        yield None
        self.rbuf.len += num_bytes

    def _pack_into(self, size, format, value):
        with self._reserve(size):
            # XXX TODO: I feel like I should be able to use \`struct.pack_into\` here but can't figure it out.
            for i, byte in enumerate(struct.pack(format, value)):
                self.rbuf.data[self.rbuf.len + i] = byte

    def write(self, value):
        with self._reserve(len(value)):
            for i, byte in enumerate(value):
                self.rbuf.data[self.rbuf.len + i] = byte
`

const BULK_BUFFER_WRITER = `    def _pack_into(self, size, format, value):
        self.write(struct.pack(format, value))

    def write(self, value):
        size = len(value)
        data = value if isinstance(value, bytes) else bytes(value)
        if len(data) != size:
            # A view with multi-byte items: callers prefix the item count, so write one byte per item.
            data = bytes(iter(value))
        rbuf = self.rbuf
        if rbuf.len + size > rbuf.capacity:
            rbuf = self.rbuf = _UniffiRustBuffer.reserve(rbuf, size)
        # One bulk copy (cua post-process, libs/cua/scripts/uniffi-python-postprocess.mjs).
        ctypes.memmove(ctypes.addressof(rbuf.data.contents) + rbuf.len, data, size)
        rbuf.len += size
`

function copyBuffersInBulk(source) {
  const parts = source.split(BUFFER_WRITER)
  if (parts.length !== 2 || parts.join("").includes("._reserve(")) {
    throw new Error(
      `UniFFI Python buffer writer changed shape: found ${parts.length - 1} matches, expected 1; ` +
        "update libs/cua/scripts/uniffi-python-postprocess.mjs",
    )
  }
  return parts.join(BULK_BUFFER_WRITER)
}

export function postprocessPython(source) {
  const total = source.split("def __del__(").length - 1
  let rewritten = 0
  const output = source.replace(FINALIZER, (_match, indent, free) => {
    rewritten += 1
    const body = `${indent}    `
    return [
      `${indent}def __del__(`,
      `${body}    self,`,
      `${body}    _uniffi_free=_UniffiLib.${free},`,
      `${body}    _uniffi_call=_uniffi_rust_call,`,
      `${body}    _uniffi_finalizing=sys.is_finalizing,`,
      `${indent}):`,
      `${body}# In case of partial initialization of instances.`,
      `${body}handle = getattr(self, "_handle", None)`,
      `${body}# At interpreter exit the module globals are gone: skip the free (cua`,
      `${body}# post-process, libs/cua/scripts/uniffi-python-postprocess.mjs).`,
      `${body}if handle is not None and not _uniffi_finalizing():`,
      `${body}    _uniffi_call(_uniffi_free, handle)`,
      "",
    ].join("\n")
  })
  if (total === 0 || rewritten !== total) {
    throw new Error(
      `UniFFI Python finalizers changed shape: rewrote ${rewritten} of ${total} __del__ methods; ` +
        "update libs/cua/scripts/uniffi-python-postprocess.mjs",
    )
  }
  if (!/^import sys$/m.test(output)) {
    throw new Error("the generated Python binding no longer imports sys")
  }
  return copyBuffersInBulk(output)
}
