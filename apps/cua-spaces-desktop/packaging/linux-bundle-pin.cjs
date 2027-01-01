// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Stamps the Linux Keyvault bundle pin into `resources/native/cua` during
// `afterPack` (after Electron fuses are flipped on the app executable).
//
// Format (must stay byte-for-byte identical to
// `libs/cua/crates/cua-keyvault/src/linux_appimage.rs`):
//   [0..32]    magic ("CUA_KEYVAULT_LINUX_BUNDLE_PIN_V1")
//   [32]       version (1)
//   [33]       state (0 = unsealed, 1 = sealed)
//   [34..36]   reserved (0, 0)
//   [36..76]   app_exe (u64 LE len + 32-byte SHA-256)
//   [76..116]  resources/app.asar (u64 LE len + 32-byte SHA-256)
//   [116..156] resources/native/libcua_spaces_ffi.so (u64 LE len + 32-byte SHA-256)
//   [156..196] resources/native/cua_node_runtime.node (u64 LE len + 32-byte SHA-256)
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const { FUSE_SENTINEL, checkWire, readWire } = require("./fuses.cjs");

const PIN_MAGIC = Buffer.from("CUA_KEYVAULT_LINUX_BUNDLE_PIN_V1", "ascii");
const PIN_VERSION = 1;
const PIN_STATE_UNSEALED = 0;
const PIN_STATE_SEALED = 1;
const PIN_HEADER_LEN = 36;
const PIN_ENTRY_LEN = 40;
const PIN_ENTRY_COUNT = 4;
const PIN_SLOT_SIZE = PIN_HEADER_LEN + PIN_ENTRY_COUNT * PIN_ENTRY_LEN;
const MAX_BUNDLE_FILE_BYTES = 1024n * 1024n * 1024n;

/** The four sibling paths pinned into the Linux `cua` binary, in slot order. */
function bundleEntryPaths(executableName) {
  return [executableName, "resources/app.asar", "resources/native/libcua_spaces_ffi.so", "resources/native/cua_node_runtime.node"];
}

/** An unsealed 196-byte slot matching the initial Rust `PIN_SLOT` (for tests). */
function unsealedPinSlot() {
  const buf = Buffer.alloc(PIN_SLOT_SIZE);
  PIN_MAGIC.copy(buf, 0);
  buf[32] = PIN_VERSION;
  buf[33] = PIN_STATE_UNSEALED;
  return buf;
}

/** Streams a regular (non-symlink) file and returns `{ len, sha256 }`. */
function hashRegularFile(filePath) {
  const st = fs.lstatSync(filePath);
  if (st.isSymbolicLink() || !st.isFile()) {
    throw new Error(`expected a regular file for Linux bundle pin: ${filePath}`);
  }
  const hash = crypto.createHash("sha256");
  const chunk = Buffer.allocUnsafe(64 * 1024);
  const fd = fs.openSync(filePath, "r");
  let total = 0n;
  try {
    for (;;) {
      const n = fs.readSync(fd, chunk, 0, chunk.length, null);
      if (n === 0) break;
      total += BigInt(n);
      if (total > MAX_BUNDLE_FILE_BYTES) {
        throw new Error(`file exceeds Linux bundle pin limit (${MAX_BUNDLE_FILE_BYTES} bytes): ${filePath}`);
      }
      hash.update(chunk.subarray(0, n));
    }
  } finally {
    fs.closeSync(fd);
  }
  if (total === 0n) {
    throw new Error(`file for Linux bundle pin must not be empty: ${filePath}`);
  }
  return { len: total, sha256: hash.digest() };
}

/** Finds the single sentinel slot offset inside `buf`, throwing if absent/duplicated/invalid. */
function findPinSlot(buf) {
  const first = buf.indexOf(PIN_MAGIC);
  if (first < 0) {
    throw new Error("resources/native/cua is missing the Linux Keyvault bundle-pin slot (rebuild native layer)");
  }
  if (buf.indexOf(PIN_MAGIC, first + 1) >= 0) {
    throw new Error("resources/native/cua contains more than one Linux Keyvault bundle-pin slot");
  }
  if (first + PIN_SLOT_SIZE > buf.length) {
    throw new Error("resources/native/cua contains a truncated Linux Keyvault bundle-pin slot");
  }
  const version = buf[first + 32];
  if (version !== PIN_VERSION) {
    throw new Error(`unsupported Linux Keyvault bundle-pin slot version ${version}, expected ${PIN_VERSION}`);
  }
  return first;
}

/** Encodes a sealed 196-byte slot from the four `{ len, sha256 }` entries. */
function encodeSealedSlot(entries) {
  if (entries.length !== PIN_ENTRY_COUNT) {
    throw new Error(`expected ${PIN_ENTRY_COUNT} Linux bundle pin entries, got ${entries.length}`);
  }
  const buf = unsealedPinSlot();
  buf[33] = PIN_STATE_SEALED;
  for (let i = 0; i < PIN_ENTRY_COUNT; i += 1) {
    const start = PIN_HEADER_LEN + i * PIN_ENTRY_LEN;
    buf.writeBigUInt64LE(entries[i].len, start);
    entries[i].sha256.copy(buf, start + 8);
  }
  return buf;
}

/** Decodes a pin slot buffer (or the single slot inside a binary), or null when unsealed/invalid. */
function readLinuxBundlePin(buf) {
  const offset = findPinSlot(buf);
  const slot = buf.subarray(offset, offset + PIN_SLOT_SIZE);
  if (slot[33] !== PIN_STATE_SEALED || slot[34] !== 0 || slot[35] !== 0) return null;
  const entries = [];
  for (let i = 0; i < PIN_ENTRY_COUNT; i += 1) {
    const start = PIN_HEADER_LEN + i * PIN_ENTRY_LEN;
    const len = slot.readBigUInt64LE(start);
    const sha256 = Buffer.from(slot.subarray(start + 8, start + PIN_ENTRY_LEN));
    entries.push({ len, sha256: sha256.toString("hex") });
  }
  return {
    appExe: entries[0],
    appAsar: entries[1],
    ffiLib: entries[2],
    nodeRt: entries[3],
  };
}

/** Streams a regular (non-symlink) binary and reads its Electron fuse wire, or null. */
function readFuseWireFromFile(filePath, chunkSize = 1024 * 1024) {
  const st = fs.lstatSync(filePath);
  if (st.isSymbolicLink() || !st.isFile()) {
    throw new Error(`expected a regular file for Linux bundle pin: ${filePath}`);
  }
  const maxTail = 2 + 255;
  const keep = FUSE_SENTINEL.length - 1;
  const chunk = Buffer.allocUnsafe(chunkSize);
  const fd = fs.openSync(filePath, "r");
  let carry = Buffer.alloc(0);
  let total = 0n;
  try {
    for (;;) {
      const n = fs.readSync(fd, chunk, 0, chunk.length, null);
      if (n === 0) return readWire(carry);
      total += BigInt(n);
      if (total > MAX_BUNDLE_FILE_BYTES) {
        throw new Error(`file exceeds Linux bundle pin limit (${MAX_BUNDLE_FILE_BYTES} bytes): ${filePath}`);
      }
      const view = carry.length > 0 ? Buffer.concat([carry, chunk.subarray(0, n)]) : chunk.subarray(0, n);
      const at = view.indexOf(FUSE_SENTINEL);
      if (at >= 0) {
        const wire = readWire(view.subarray(at));
        if (wire) return wire;
        // Sentinel appeared near the end of `view`; retain from `at` so the
        // version, length, and fuse bytes arrive with the next chunk.
        carry = Buffer.from(view.subarray(at));
        if (carry.length >= FUSE_SENTINEL.length + maxTail) return null;
      } else {
        carry = view.length > keep ? Buffer.from(view.subarray(view.length - keep)) : Buffer.from(view);
      }
    }
  } finally {
    fs.closeSync(fd);
  }
}

/** Throws unless `filePath` already carries the expected release Electron fuses. */
function assertReleaseElectronFuses(filePath, chunkSize) {
  const problems = checkWire(readFuseWireFromFile(filePath, chunkSize));
  if (problems.length > 0) {
    throw new Error(
      `refusing to stamp Linux Keyvault bundle pin: ${path.basename(filePath)} does not have release Electron fuses flipped (${problems.join("; ")})`,
    );
  }
}

/**
 * Stamps the pinned bundle digests into `<appOutDir>/resources/native/cua`.
 * Idempotent when already sealed with identical digests; refuses to overwrite
 * a slot sealed with different digests. Unless `options.checkFuses === false`
 * (or `CUA_SPACES_NO_FUSES === "1"`), asserts that `executableName` already has
 * its release Electron fuses flipped before hashing it.
 */
function stampLinuxBundlePin(appOutDir, executableName, options = {}) {
  const checkFuses = options.checkFuses ?? process.env.CUA_SPACES_NO_FUSES !== "1";
  const cuaPath = path.join(appOutDir, "resources", "native", "cua");
  const buf = fs.readFileSync(cuaPath);
  const offset = findPinSlot(buf);
  if (checkFuses) {
    assertReleaseElectronFuses(path.join(appOutDir, executableName));
  }
  const entries = bundleEntryPaths(executableName).map((rel) => hashRegularFile(path.join(appOutDir, ...rel.split("/"))));
  const sealed = encodeSealedSlot(entries);
  const current = buf.subarray(offset, offset + PIN_SLOT_SIZE);
  const state = current[33];
  if (state === PIN_STATE_SEALED) {
    if (current.equals(sealed)) return readLinuxBundlePin(sealed);
    throw new Error("resources/native/cua is already sealed with a different Linux Keyvault bundle pin");
  }
  if (state !== PIN_STATE_UNSEALED) {
    throw new Error(`unexpected Linux Keyvault bundle-pin state ${state}`);
  }
  const fd = fs.openSync(cuaPath, "r+");
  try {
    const written = fs.writeSync(fd, sealed, 0, sealed.length, offset);
    if (written !== sealed.length) {
      throw new Error(`short write stamping Linux Keyvault bundle pin (${written}/${sealed.length})`);
    }
  } finally {
    fs.closeSync(fd);
  }
  return readLinuxBundlePin(sealed);
}

module.exports = {
  PIN_MAGIC,
  PIN_VERSION,
  PIN_STATE_UNSEALED,
  PIN_STATE_SEALED,
  PIN_SLOT_SIZE,
  assertReleaseElectronFuses,
  bundleEntryPaths,
  unsealedPinSlot,
  readLinuxBundlePin,
  stampLinuxBundlePin,
};
