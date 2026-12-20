// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// The method names and return types come from the same declarations as preflight.
// Only Rust holds window identities, tab capabilities and the input view.
(methods) => (call) => {
  const make = (kind, info = {}) => {
    const { handle, ...object } = info;
    for (const [name, returnsWin] of Object.entries(methods[kind])) {
      Object.defineProperty(object, name, {
        value: (...args) => {
          const result = call(name, { handle, args });
          return returnsWin ? make("Win", result) : result;
        },
      });
    }
    if (kind === "Cua") object.clipboard = make("Clip");
    return Object.freeze(object);
  };
  return make("Cua");
}
