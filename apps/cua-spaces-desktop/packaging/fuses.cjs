// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Electron fuses for packaged builds (https://github.com/electron/fuses).
// electron-builder flips them in the packaged Electron binary right before
// signing (`electronFuses` in electron-builder.config.cjs). `pnpm dev` and
// `pnpm start` run the stock Electron from node_modules and are unaffected.
// scripts/check-fuses.mjs reads them back from a packaged build.

/** electron-builder's `electronFuses` names, with the fuse wire index of each. */
const RELEASE_FUSES = {
  // ELECTRON_RUN_AS_NODE would turn the app into a plain Node runtime.
  runAsNode: { index: 0, on: false },
  // Cookies on disk encrypted with the OS key store (Keychain, DPAPI, libsecret).
  enableCookieEncryption: { index: 1, on: true },
  // NODE_OPTIONS and NODE_EXTRA_CA_CERTS.
  enableNodeOptionsEnvironmentVariable: { index: 2, on: false },
  // --inspect, --inspect-brk and SIGUSR1.
  enableNodeCliInspectArguments: { index: 3, on: false },
  // app.asar checked against the hash electron-builder embeds (Info.plist on
  // macOS, an INTEGRITY resource on Windows). Linux has no check: the fuse is
  // set but does nothing there.
  enableEmbeddedAsarIntegrityValidation: { index: 4, on: true },
  // Only resources/app.asar, never a loose resources/app folder.
  onlyLoadAppFromAsar: { index: 5, on: true },
  // The app is served from cua-spaces://, never file://.
  grantFileProtocolExtraPrivileges: { index: 7, on: false },
};

// @electron/fuses' sentinel; the wire follows it: version, length, one byte per fuse.
const FUSE_SENTINEL = Buffer.from("dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX");
const FUSE_STATE = { 0x30: "off", 0x31: "on", 0x72: "removed", 0x90: "inherit" };

/** `electronFuses` for electron-builder. `resetAdHocSignature`: re-sign an
 * unsigned macOS build ad hoc after the flip, so it still launches. */
function electronFuses({ resetAdHocSignature }) {
  const out = { resetAdHocDarwinSignature: resetAdHocSignature };
  for (const [name, { on }] of Object.entries(RELEASE_FUSES)) out[name] = on;
  return out;
}

/** The fuse wire in `buf`: `{ version, states }` (one word per fuse), or null. */
function readWire(buf) {
  const at = buf.indexOf(FUSE_SENTINEL);
  if (at < 0 || at + FUSE_SENTINEL.length + 2 > buf.length) return null;
  const version = buf[at + FUSE_SENTINEL.length];
  const length = buf[at + FUSE_SENTINEL.length + 1];
  const start = at + FUSE_SENTINEL.length + 2;
  if (start + length > buf.length) return null;
  const states = [...buf.subarray(start, start + length)].map((b) => FUSE_STATE[b] ?? `0x${b.toString(16)}`);
  return { version, states };
}

/** Problems with one build's wire (empty when it is as RELEASE_FUSES says). */
function checkWire(wire) {
  if (!wire) return ["no fuse wire found"];
  if (wire.version !== 1) return [`fuse wire version ${wire.version}, expected 1`];
  const problems = [];
  for (const [name, { index, on }] of Object.entries(RELEASE_FUSES)) {
    const want = on ? "on" : "off";
    const got = wire.states[index] ?? "missing";
    if (got !== want) problems.push(`${name}: ${got}, expected ${want}`);
  }
  return problems;
}

module.exports = { FUSE_SENTINEL, RELEASE_FUSES, electronFuses, readWire, checkWire };
