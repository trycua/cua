#!/usr/bin/env node

import { spawnSync } from "node:child_process"
import {
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs"
import { tmpdir } from "node:os"
import { dirname, isAbsolute, join, resolve } from "node:path"
import { fileURLToPath } from "node:url"

const scriptDirectory = dirname(fileURLToPath(import.meta.url))
const driverRoot = resolve(scriptDirectory, "..")
const rustRoot = join(driverRoot, "rust")
const pythonRoot = join(driverRoot, "python")
const typescriptRoot = join(driverRoot, "typescript")
const check = process.argv.includes("--check")

function run(command, args, cwd, env = {}) {
  const result = spawnSync(command, args, { cwd, stdio: "inherit", env: { ...process.env, ...env } })
  if (result.error) throw result.error
  if (result.status !== 0) {
    throw new Error(`${command} exited with status ${result.status}`)
  }
}

function buildNativeLibrary() {
  const result = spawnSync(
    "cargo",
    [
      "build", "--locked", "--release", "-p", "cua-driver-sdk",
      "--message-format=json-render-diagnostics",
    ],
    {
      cwd: rustRoot,
      encoding: "utf8",
      stdio: ["inherit", "pipe", "inherit"],
      maxBuffer: 16 * 1024 * 1024,
      env: {
        ...process.env,
        CARGO_PROFILE_RELEASE_STRIP: "none",
        CARGO_PROFILE_RELEASE_LTO: "off",
        CARGO_PROFILE_RELEASE_CODEGEN_UNITS: "16",
      },
    },
  )
  if (result.error) throw result.error
  if (result.status !== 0) throw new Error(`cargo exited with status ${result.status}`)

  // Use this build's artifact, not a guessed target directory or a stale library.
  // Cargo already resolves config files, environment overrides and target triples.
  const libraries = new Set()
  for (const line of result.stdout.split("\n")) {
    // Procedural macros can write ordinary text alongside Cargo's JSON messages.
    if (!line.startsWith("{")) continue
    const artifact = JSON.parse(line)
    if (
      artifact.reason !== "compiler-artifact"
      || artifact.target.name !== "cua_driver_sdk"
      || !artifact.target.crate_types.includes("cdylib")
    ) {
      continue
    }
    for (const file of artifact.filenames) {
      if (/\.(?:dylib|dll|so)$/u.test(file)) libraries.add(resolve(rustRoot, file))
    }
  }
  if (libraries.size !== 1) {
    throw new Error("expected one built cua-driver-sdk dynamic library in Cargo output")
  }
  return [...libraries][0]
}

function normalizeWhitespace(source) {
  const output = source
    .replaceAll("\r\n", "\n")
    .split("\n")
    .map((line) => line.replace(/[ \t]+$/u, ""))
    .join("\n")
  return output.endsWith("\n") ? output : `${output}\n`
}

function replaceExact(text, before, after, count = 1) {
  if (text.split(before).length - 1 !== count) {
    throw new Error(`unexpected UniFFI template: ${before}`)
  }
  return text.replaceAll(before, after)
}

// UniFFI 0.31 writes strings and byte arrays into a RustBuffer one byte at a time
// in interpreted Python, which takes over 100 ms for a full-size screenshot.
function normalizePythonBufferWrites(source) {
  if (!source.includes("class _UniffiRustBufferBuilder:")) return source
  return replaceExact(source,
    `    @contextlib.contextmanager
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
`,
    `    def _pack_into(self, size, format, value):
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
        # One bulk copy. Assigning through \`rbuf.data[i]\` runs the interpreter once per byte.
        ctypes.memmove(ctypes.addressof(rbuf.data.contents) + rbuf.len, data, size)
        rbuf.len += size
`)
}

function normalizePython(source) {
  const output = normalizePythonBufferWrites(normalizeWhitespace(source))
  const unsafe = "eventloop.call_soon(_uniffi_cancel_task, task)"
  const safe = "eventloop.call_soon_threadsafe(_uniffi_cancel_task, task)"
  if (!output.includes("def _uniffi_future_dropped_callback(handle):")) return output
  const matches = output.split(unsafe).length - 1
  const corrected = output.split(safe).length - 1
  if (matches + corrected !== 1) {
    throw new Error("expected one UniFFI Python foreign-future cancellation scheduler")
  }
  // UniFFI 0.31 can drop a foreign future on a Rust worker thread.
  return normalizePythonServiceTransport(
    normalizePythonRemoteChannels(normalizePythonPermissionUI(output.replace(unsafe, safe))),
  )
}

// Each UI belongs to the loop that supplied it. The prompt arrives on a
// Rust worker, where get_running_loop() would raise and strand the request.
function normalizePythonPermissionUI(source) {
  if (!source.includes("class PermissionUi(")) return source
  let output = replaceExact(source,
    "_UniffiFfiConverterTypePermissionUi.write(value, buf)",
    "_UniffiFfiConverterTypePermissionUi.write((asyncio.get_running_loop(), value), buf)")
  output = replaceExact(output,
    "uniffi_obj = _UniffiFfiConverterTypePermissionUi._handle_map.get(uniffi_handle)",
    "eventloop, uniffi_obj = _UniffiFfiConverterTypePermissionUi._handle_map.get(uniffi_handle)")
  output = replaceExact(output,
    "_uniffi_trait_interface_call_async(make_call,",
    "_uniffi_trait_interface_call_async(eventloop, make_call,", 2)
  const start = output.indexOf("def _uniffi_trait_interface_call_async(")
  const end = output.indexOf("def _uniffi_trait_interface_call_async_with_error(", start)
  if (start < 0 || end < 0) throw new Error("missing UniFFI prompt callback helper")
  const prompt = output.slice(start, end)
  const before = prompt.indexOf("            call_result = await make_call()")
  const after = prompt.indexOf("    eventloop = _uniffi_get_event_loop()")
  if (before < 0 || after <= before) throw new Error("unexpected UniFFI permission callback")
  // A dismissed prompt or a malformed reply must resolve the foreign future.
  const checked = prompt.slice(0, before) + `            call_result = await make_call()
            _UniffiFfiConverterTypeAskReply.check_lower(call_result)
        except (Exception, asyncio.CancelledError):
            call_result = AskReply.DENY()
        handle_success(call_result)
` + prompt.slice(after)
  const helper = replaceExact(checked,
    "    eventloop = _uniffi_get_event_loop()\n    task = asyncio.run_coroutine_threadsafe(make_call_and_call_callback(), eventloop)",
    `    coroutine = make_call_and_call_callback()
    try:
        task = asyncio.run_coroutine_threadsafe(coroutine, eventloop)
    except RuntimeError:
        coroutine.close()
        eventloop, task = None, None
        handle_success(AskReply.DENY())`)
  return output.slice(0, start) + helper + output.slice(end)
}

function normalizePythonServiceTransport(source) {
  if (!source.includes("class DriverServiceTransport():")) return source
  const lower = "            return _UniffiFfiConverterTypeDriverServiceTransport._handle_map.insert(value)"
  if (source.split(lower).length !== 2) {
    throw new Error("unexpected UniFFI service transport lowering template")
  }
  let output = source.replace(lower, `            eventloop = asyncio.get_running_loop()
            with _UNIFFI_REMOTE_CHANNEL_LOOP_LOCK:
                owner = getattr(value, "_uniffi_foreign_driver_event_loop", eventloop)
                if owner is not eventloop:
                    raise RuntimeError("Driver service transport belongs to a different asyncio event loop")
                value._uniffi_foreign_driver_event_loop = eventloop
            return _UniffiFfiConverterTypeDriverServiceTransport._handle_map.insert(value)`)
  const start = output.indexOf("class _UniffiTraitImplDriverServiceTransportImpl:")
  const end = output.indexOf("class _UniffiFfiConverterTypeDriverServiceTransport:", start)
  if (start < 0 || end < 0) throw new Error("missing service transport vtable")
  const before = "        _uniffi_trait_interface_call_async_with_error(\n            make_call,"
  const vtable = output.slice(start, end)
  if (vtable.split(before).length !== 2) {
    throw new Error("unexpected UniFFI service transport callback template")
  }
  output = output.slice(0, start) + vtable.replace(before,
    "        _uniffi_remote_channel_call_async(\n            uniffi_obj._uniffi_foreign_driver_event_loop,\n            make_call,") + output.slice(end)
  return output
}

function normalizePythonRemoteChannels(source) {
  if (!source.includes("class ForeignDriverEnvelopeChannel():")) return source
  if (source.includes("def _uniffi_remote_channel_call_async(")) {
    if (source.split("def _uniffi_remote_channel_call_async(").length !== 2
        || source.split("        _uniffi_remote_channel_call_async(").length !== 6
        || source.split("            with _UNIFFI_REMOTE_CHANNEL_LOOP_LOCK:").length !== 2) {
      throw new Error("unexpected normalized UniFFI remote callback template")
    }
    return source
  }
  // Each foreign carrier belongs to the loop on which it enters Rust. Rust
  // lifecycle threads must not depend on the process-global callback loop.
  let output = replaceExact(source,
    "            return _UniffiFfiConverterTypeForeignDriverEnvelopeChannel._handle_map.insert(value)",
    `            eventloop = asyncio.get_running_loop()
            with _UNIFFI_REMOTE_CHANNEL_LOOP_LOCK:
                owner = getattr(value, "_uniffi_foreign_driver_event_loop", eventloop)
                if owner is not eventloop:
                    raise RuntimeError("remote Driver channel belongs to a different asyncio event loop")
                value._uniffi_foreign_driver_event_loop = eventloop
            return _UniffiFfiConverterTypeForeignDriverEnvelopeChannel._handle_map.insert(value)`)
  const start = output.indexOf("def _uniffi_trait_interface_call_async_with_error(")
  const end = output.indexOf("\n_UNIFFI_FOREIGN_FUTURE_HANDLE_MAP =", start)
  if (start < 0 || end < 0) throw new Error("missing UniFFI async callback helper")
  let helper = output.slice(start, end)
  helper = replaceExact(helper,
    "def _uniffi_trait_interface_call_async_with_error(make_call,",
    "def _uniffi_remote_channel_call_async(eventloop, make_call,")
  helper = replaceExact(helper,
    "    eventloop = _uniffi_get_event_loop()\n    task = asyncio.run_coroutine_threadsafe(make_call_and_call_callback(), eventloop)",
    `    coroutine = make_call_and_call_callback()
    try:
        task = asyncio.run_coroutine_threadsafe(coroutine, eventloop)
    except RuntimeError:
        coroutine.close()
        handle = _UNIFFI_FOREIGN_FUTURE_HANDLE_MAP.insert((None, None))
        uniffi_out_dropped_callback[0] = _UniffiForeignFutureDroppedCallbackStruct(handle, _uniffi_future_dropped_callback)
        handle_error(
            _UniffiRustCallStatus.CALL_ERROR,
            lower_error(error_type.Failed("remote Driver channel asyncio event loop is closed")),
        )
        return`)
  output = output.slice(0, end) + "\n_UNIFFI_REMOTE_CHANNEL_LOOP_LOCK = threading.Lock()\n\n" + helper + output.slice(end)
  const vtableStart = output.indexOf("class _UniffiTraitImplForeignDriverEnvelopeChannelImpl:")
  const vtableEnd = output.indexOf("class _UniffiFfiConverterTypeForeignDriverEnvelopeChannel:", vtableStart)
  if (vtableStart < 0 || vtableEnd < 0) throw new Error("missing remote channel vtable")
  const vtable = replaceExact(output.slice(vtableStart, vtableEnd),
    "        _uniffi_trait_interface_call_async_with_error(\n            make_call,",
    "        _uniffi_remote_channel_call_async(\n            uniffi_obj._uniffi_foreign_driver_event_loop,\n            make_call,", 5)
  output = output.slice(0, vtableStart) + vtable + output.slice(vtableEnd)
  return replaceExact(output,
    "    eventloop.call_soon_threadsafe(_uniffi_cancel_task, task)",
    `    if eventloop is None:
        return
    try:
        eventloop.call_soon_threadsafe(_uniffi_cancel_task, task)
    except RuntimeError:
        # The loop owner may have closed it after the callback completed.
        pass`)
}

function normalizeTypeScript(name, source) {
  let output = normalizeWhitespace(source)
  // NodeNext requires emitted relative ESM imports to carry their .js suffix.
  output = output.replace(
    /(from\s+["']\.\/[A-Za-z0-9_-]+)(["'])/g,
    "$1.js$2",
  )
  if (name.endsWith("-ffi.ts")) {
    const needle = 'import lib from "@ubjs/node";'
    const matches = output.split(needle).length - 1
    if (matches !== 1) {
      throw new Error(`expected one Node runtime import in ${name}, found ${matches}`)
    }
    output = output.replace(needle, 'import lib from "./node-runtime.js";')
  }
  if (name === "cua_driver_sdk.ts") {
    // UBRN also emits an Interface synonym for each Like type. Publish only
    // the Like types used by the SDK and its generated implementations.
    output = output.replace(
      /\/\*\*\n \* @deprecated Use `(\w+)Like` instead\.\n \*\/\nexport type \1Interface = \1Like;\n/g,
      "",
    )
  }
  if (name === "cua_driver_contract-ffi.ts") {
    const needle = 'crateName: "cua_driver_contract"'
    const matches = output.split(needle).length - 1
    if (matches !== 1) {
      throw new Error(`expected one contract Node library selector, found ${matches}`)
    }
    // The contract namespace is linked into the SDK cdylib. UBRN 0.31.0-3
    // cannot configure a shared cdylib name for an external component.
    output = output.replace(needle, 'crateName: "cua_driver_sdk"')
  }
  return output
}

function inventoryContents(paths) {
  return [
    "# Generated by scripts/generate-uniffi-bindings.mjs; one owned path per line.",
    ...paths.slice().sort(),
    "",
  ].join("\n")
}

function assertOwnedPath(path) {
  const parts = path.split(/[\\/]/)
  if (
    isAbsolute(path) ||
    parts.some((part) => part === "" || part === "." || part === "..")
  ) {
    throw new Error(`invalid generated ownership path: ${path}`)
  }
  return path
}

function applyGroup(root, inventoryName, files) {
  const inventory = join(root, inventoryName)
  const previous = existsSync(inventory)
    ? readFileSync(inventory, "utf8")
        .split("\n")
        .filter((line) => line && !line.startsWith("#"))
        .map(assertOwnedPath)
    : []
  const expected = Object.keys(files).map(assertOwnedPath).sort()
  const planned = { ...files, [inventoryName]: inventoryContents(expected) }

  if (check) {
    const differences = previous.filter((path) => !expected.includes(path))
    for (const [path, contents] of Object.entries(planned)) {
      const destination = join(root, path)
      if (!existsSync(destination) || readFileSync(destination, "utf8") !== contents) {
        differences.push(path)
      }
    }
    if (differences.length) {
      throw new Error(`stale UniFFI generated files under ${root}: ${differences.join(", ")}`)
    }
    return
  }

  for (const stale of previous.filter((path) => !expected.includes(path))) {
    const destination = join(root, stale)
    if (existsSync(destination)) {
      if (lstatSync(destination).isSymbolicLink()) {
        throw new Error(`refusing to prune generated symlink ${destination}`)
      }
      unlinkSync(destination)
    }
  }
  for (const [path, contents] of Object.entries(planned)) {
    const destination = join(root, path)
    if (existsSync(destination) && lstatSync(destination).isSymbolicLink()) {
      throw new Error(`refusing to overwrite generated symlink ${destination}`)
    }
    mkdirSync(dirname(destination), { recursive: true })
    const temporary = `${destination}.tmp.${process.pid}`
    writeFileSync(temporary, contents)
    renameSync(temporary, destination)
  }
}

const temporaryRoot = mkdtempSync(join(tmpdir(), "cua-driver-uniffi-"))
try {
  // uniffi-bindgen reads the interface from the library's symbol table, so this build
  // must not strip it. The release profile strips symbols and uses fat LTO to shrink
  // the shipped wheels; neither changes the generated bindings, so override both here
  // (strip off, no LTO, parallel codegen) to keep the check fast and readable.
  const library = buildNativeLibrary()
  if (!existsSync(library)) throw new Error(`missing built SDK library ${library}`)

  const pythonOutput = join(temporaryRoot, "python")
  run(
    "cargo",
    [
      "run",
      "--locked",
      "-p",
      "cua-driver-bindgen",
      "--bin",
      "cua-driver-bindgen",
      "--",
      "generate",
      "--library",
      library,
      "--language",
      "python",
      "--out-dir",
      pythonOutput,
      "--no-format",
    ],
    rustRoot,
  )

  const typescriptOutput = join(temporaryRoot, "typescript")
  const ubrnManifest = join(
    typescriptRoot,
    "node_modules",
    "uniffi-bindgen-react-native",
    "crates",
    "ubrn_cli",
    "Cargo.toml",
  )
  if (!existsSync(ubrnManifest)) {
    throw new Error("missing pinned UBRN generator; run npm ci in libs/cua-driver/typescript")
  }
  // The npm launcher requires a shell on Windows and joins arguments without
  // quoting. Invoke its Cargo entrypoint directly to preserve paths with spaces.
  run(
    "cargo",
    [
      "run",
      "--quiet",
      "--manifest-path",
      ubrnManifest,
      "--",
      "generate",
      "napi",
      "bindings",
      "--library",
      library,
      "--ts-dir",
      typescriptOutput,
      "--lib-package-base",
      "@trycua/cua-driver",
      "--lib-node-triple",
      "--no-format",
    ],
    rustRoot,
  )

  applyGroup(pythonRoot, ".cua-driver-uniffi-generated-files", {
    "src/cua_driver/_native.py": normalizePython(
      readFileSync(join(pythonOutput, "cua_driver_sdk.py"), "utf8"),
    ),
    "src/cua_driver/_native_contract.py": normalizePython(
      readFileSync(join(pythonOutput, "cua_driver_contract.py"), "utf8"),
    ),
  })

  const typescriptFiles = {}
  for (const name of readdirSync(typescriptOutput).filter((name) => name.endsWith(".ts"))) {
    typescriptFiles[`src/native/${name}`] = normalizeTypeScript(
      name,
      readFileSync(join(typescriptOutput, name), "utf8"),
    )
  }
  applyGroup(typescriptRoot, ".cua-driver-uniffi-generated-files", typescriptFiles)
  console.log(check ? "UniFFI bindings are up to date." : "Generated UniFFI bindings.")
} finally {
  if (process.argv.includes("--keep-temp")) {
    console.log(`Retained generator scratch output: ${temporaryRoot}`)
  } else {
    rmSync(temporaryRoot, { recursive: true, force: true })
  }
}
