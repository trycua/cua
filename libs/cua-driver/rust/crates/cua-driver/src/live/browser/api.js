// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// Evaluated once in each sandbox. Only the host holds the session, window,
// tab binding and pending approval. A new attachment retires older handles.
(call) => {
  let current, fallback, mutated;
  const remember = value => {
    fallback = () => value;
    return value;
  };

  // A lookup after input shouldn't replace the post-action observation.
  const read = value => mutated ? value : remember(value);
  const open = (op, args) => {
    const { tabs } = call(op, args);
    const send = (method, args) => {
      if (current !== page) throw Error("Page changed. Use browser.page()");
      return call(method, args);
    };
    const snapshot = (opts = {}) => remember(send("snapshot", { opts }));
    const query = (find, actionsOnly = false, action = null) => {
      if (typeof find === "string") find = { text: find };
      if (!find || typeof find !== "object" ||
          Object.keys(find).some(k => !["role", "name", "text", "nth"].includes(k)))
        throw Error("Expected {role?, name?, text?, nth?}");
      const { role, name, text, nth } = find;
      for (const s of [role, name, text]) {
        if (s !== undefined && (typeof s !== "string" || !s.trim())) throw Error("Empty locator");
      }
      if (!(role || name || text)) throw Error("Specify role, name or text");
      if (nth !== undefined && !(Number.isInteger(nth) && nth >= 0)) throw Error("Invalid nth");
      const q = name || text || role;
      const state = send("snapshot", q ? { opts: { query: q } } : {});
      if (mutated && !q) remember(state);
      const { refs, content } = state;
      const lower = s => (s || "").toLowerCase();
      let rows = (actionsOnly ? refs : refs.concat(content || [])).filter(row =>
        (!role || lower(row.role) === lower(role)) &&
        (!text || [row.name, row.value].some(v => lower(v).includes(lower(text)))));
      if (name) {
        const exact = rows.filter(row => lower(row.name) === lower(name));
        rows = exact.length ? exact : rows.filter(row => lower(row.name).includes(lower(name)));
      }
      if (action) {
        const capable = rows.filter(row => !row.actions || row.actions.includes(action));
        if (capable.length) rows = capable;
      }
      return nth === undefined ? rows : rows.slice(nth, nth + 1);
    };
    const target = (t, allowFocus = false, action = null) => {
      if (typeof t === "string") return t;
      if (typeof t?.ref === "string") return t.ref;
      const rows = t == null && allowFocus
        ? send("snapshot", {}).refs.filter(row => row.states?.focused)
        : query(t, true, action);
      if (rows.length !== 1) {
        const hint = rows.length > 1
          ? ` (${rows.slice(0, 5).map(r => `[${r.ref}] ${r.role} ${JSON.stringify(r.name ?? "")}`).join(", ")})`
          : "";
        throw Error(`${rows.length} matching controls${hint}. Specify a unique locator or a current ref`);
      }
      return rows[0].ref;
    };
    const change = (method, args) => {
      const dialog = send(method, args);
      mutated = true;
      fallback = dialog?.present ? () => dialog : snapshot;
    };
    const sleep = ms => send("pause", { ms });
    const page = Object.freeze({
      tabs: () => read(send("tabs")),
      tab: id => { change("tab", { id }); return page; },
      goto: url => change("goto", { url }),
      snapshot,
      query: find => read(query(find)),
      waitFor(find, opts = {}) {
        const { timeoutMs = 3000, gone = false } = opts;
        if (typeof gone !== "boolean" || Object.keys(opts).some(k => k !== "gone" && k !== "timeoutMs"))
          throw Error("Expected {timeoutMs?, gone?:boolean}");
        if (!(Number.isInteger(timeoutMs) && timeoutMs >= 0 && timeoutMs <= 30000))
          throw Error("timeoutMs must be 0 to 30000");
        const end = Date.now() + timeoutMs;
        for (;;) {
          const rows = query(find);
          if (gone ? !rows.length : rows.length) return read(rows);
          const left = end - Date.now();
          if (left <= 0) throw Error("waitFor timed out");
          sleep(Math.min(left, 100));
        }
      },
      click: (t, opts = {}) => change("click", { ref: target(t, false, "click"), opts }),
      type: (text, t, opts = {}) => change("type", { ref: target(t, true, "type"), text, opts }),
      select: (t, opt) => change("select", { ref: target(t, false, "click"), opt }),
      scroll: (t, dir, amount = 3) => change("scroll", { ref: target(t, false, "scroll"), dir, amount }),
      key: (combo, t) => change("key", { ref: target(t, true), combo }),
      hover: t => change("hover", { ref: target(t, false, "pointer") }),
      upload: (t, files) => change("upload", { ref: target(t, false, "upload"), files }),
      dialog: (action, promptText) => action === "inspect"
        ? remember(send("dialog", { action })) : change("dialog", { action, promptText }),
      download: (t, opts = {}) => remember(send("download", { ref: target(t, false, "click"), opts })),
      sleep,
    });
    current = page;
    mutated = false;
    if (tabs) remember({ chooseTab: tabs });
    else if (op !== "page") fallback = snapshot;
    return page;
  };

  return {
    browser: {
      list: () => read(call("list")),
      attach: (ref, opts = {}) => open("attach", { ref, opts }),
      launch: (name, opts = {}) => open("launch", { name, opts }),
      page: () => current || open("page"),
    },
    // Keep implicit observations within the same deadline and call budget.
    finish: value => value === undefined || value === current ? fallback?.() : value,
  };
}
