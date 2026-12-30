// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// Evaluate in the bound renderer. Limit what crosses the wire, not which
// elements can match. Each open shadow root has its own CSS namespace.
(query => {
  const terms = query.toLowerCase().split("|").map(s => s.trim()).filter(Boolean);
  const matches = s => {
    if (!terms.length) return true;
    const hay = s.toLowerCase();
    return terms.some(t => hay.includes(t));
  };
  const clean = s => (s || "").replace(/\s+/g, " ").trim();
  const clip = (s, n) => {
    if (s.length <= n) return s;
    const hit = terms.length ? terms.map(t => s.toLowerCase().indexOf(t)).find(i => i >= 0) : 0;
    const start = Math.max(0, Math.min(s.length - n, (hit || 0) - Math.floor(n / 3)));
    return (start ? "…" : "") + s.slice(start, start + n).toWellFormed() + "…";
  };
  const quote = s => JSON.stringify(s);
  const {innerWidth: w, innerHeight: h} = window;
  const page = {
    url: location.href, title: clean(document.title), type: document.contentType,
    scroll: [Math.round(scrollY), document.scrollingElement?.scrollHeight || 0, w, h],
    focused: "", controls: [], bounds: [], total: 0, text: []
  };
  if (!document.body || !/^(text\/html|application\/xhtml\+xml)$/.test(page.type)) return page;

  const selector = el => {
    const root = el.getRootNode();
    const unique = s => {
      if (s.length > 100) return false;
      try {
        const nodes = root.querySelectorAll(s);
        return nodes.length === 1 && nodes[0] === el;
      } catch { return false; }
    };
    if (el.id) {
      const id = "#" + CSS.escape(el.id);
      if (unique(id)) return id;
    }
    const tag = el.localName;
    for (const attr of ["data-testid", "data-test", "name", "aria-label", "placeholder", "href", "title"]) {
      const value = el.getAttribute(attr);
      if (!value || value.length > 72 || /[\r\n]/.test(value) || /^(javascript|data):/i.test(value)) continue;
      const s = tag + "[" + attr + "=" + quote(value) + "]";
      if (unique(s)) return s;
    }
    if (unique(tag)) return tag;
    // Prefer a short, unique anchor to a chain of layout wrappers. Verify
    // every candidate in this document or shadow root, including duplicates.
    for (let node = el, depth = 0; node && depth < 5; node = node.parentElement, depth++) {
      const suffix = node === el ? "" : " " + tag;
      if (node !== el && node.id) {
        const anchored = "#" + CSS.escape(node.id) + suffix;
        if (unique(anchored)) return anchored;
      }
      for (const name of Array.from(node.classList).slice(0, 3)) {
        if (!/^[a-z_][a-z\d_-]{1,38}$/i.test(name) || /^(active|focus|selected|hover)$/i.test(name)) continue;
        const candidate = (node === el ? tag : "") + "." + name + suffix;
        if (unique(candidate)) return candidate;
      }
    }
    // A short path also disambiguates duplicate labels, hrefs and radio names.
    let path = "";
    for (let node = el; node && path.length < 100; node = node.parentElement) {
      let part = node.localName;
      if (node !== el && node.id) {
        const anchored = "#" + CSS.escape(node.id) + ">" + path;
        if (unique(anchored)) return anchored;
      }
      let index = 1;
      for (let sib = node.previousElementSibling; sib; sib = sib.previousElementSibling) {
        if (sib.localName === part) index++;
      }
      if (index > 1 || node.parentNode?.querySelectorAll(":scope > " + part).length > 1)
        part += ":nth-of-type(" + index + ")";
      path = part + (path ? ">" + path : "");
      if (unique(path)) return path;
    }
    return tag;
  };
  // Rectangles are relative to their owner document. Carry its transform
  // and clipped viewport through each same-origin frame and open shadow root.
  const rendered = el => el.checkVisibility({checkOpacity: true, checkVisibilityCSS: true});
  const roots = [{root: document.body, scope: "", x: 0, y: 0, sx: 1, sy: 1,
    left: 0, top: 0, right: w, bottom: h}];
  const rect = (ctx, r) => ({
    left: ctx.x + ctx.sx * r.left, top: ctx.y + ctx.sy * r.top,
    right: ctx.x + ctx.sx * r.right, bottom: ctx.y + ctx.sy * r.bottom
  });
  const visible = (ctx, r) => Math.max(r.left, ctx.left) < Math.min(r.right, ctx.right)
    && Math.max(r.top, ctx.top) < Math.min(r.bottom, ctx.bottom);
  const frame = (el, ctx) => {
    const root = el.contentDocument?.body;
    if (!root || !el.offsetWidth || !el.offsetHeight || !rendered(el)) return;
    const r = rect(ctx, el.getBoundingClientRect());
    if (!terms.length && !visible(ctx, r)) return;
    const sx = (r.right - r.left) / el.offsetWidth, sy = (r.bottom - r.top) / el.offsetHeight;
    const x = r.left + el.clientLeft * sx, y = r.top + el.clientTop * sy;
    roots.push({root, scope: ctx.scope + selector(el) + " >> ", x, y, sx, sy,
      left: Math.max(ctx.left, x), top: Math.max(ctx.top, y),
      right: Math.min(ctx.right, x + el.clientWidth * sx),
      bottom: Math.min(ctx.bottom, y + el.clientHeight * sy)});
  };
  const roles = new Set(["button","link","tab","textbox","searchbox","combobox","listbox",
    "checkbox","radio","menuitem","menuitemcheckbox","menuitemradio","option","switch","slider","spinbutton"]);
  const labels = new Set();
  let budget = 4900;
  for (const ctx of roots) {
    const {root, scope} = ctx;
    const focus = root.host ? root.activeElement : root.ownerDocument.activeElement;
    if (focus && focus !== root && focus.localName !== "html") page.focused = scope + selector(focus);
    for (const el of root.querySelectorAll("*")) {
      if (el.shadowRoot && rendered(el)) {
        roots.push({...ctx, root: el.shadowRoot, scope: scope + selector(el) + " >>> "});
      }
      const tag = el.localName;
      if (tag === "iframe" || tag === "frame") frame(el, ctx);
      const role = el.getAttribute("role") || (tag === "input" ? el.type : tag);
      if (!roles.has(role) && !el.matches('a[href],button,input:not([type=hidden]),textarea,select,summary,[contenteditable]:not([contenteditable=false]),[onclick],[tabindex]:not([tabindex="-1"])')) continue;
      const box = el.getBoundingClientRect();
      if (!box.width || !box.height) continue;
      const r = rect(ctx, box);
      const onScreen = visible(ctx, r);
      if ((!terms.length && !onScreen) || !rendered(el)) continue;
      if (!terms.length && budget <= 0) { page.total++; continue; }
      const label = clean(el.getAttribute("aria-label") ||
        el.ariaLabelledByElements?.map(n => n.innerText).join(" ") ||
        el.labels?.[0]?.innerText || el.getAttribute("placeholder") ||
        (tag !== "select" && tag !== "textarea" && el.innerText) ||
        (tag === "input" && /^(submit|reset|button)$/.test(el.type) && el.value) ||
        el.getAttribute("title") || el.querySelector("img[alt]")?.alt);
      const href = tag === "a" ? el.getAttribute("href") || "" : "";
      const placeholder = clean(el.getAttribute("placeholder"));
      const value = (tag === "input" && !/^(password|file|checkbox|radio)$/.test(el.type)
        || tag === "textarea") ? el.value : "";
      const options = tag === "select" ? Array.from(el.options, o => clean(o.label)) : [];
      const state = [];
      const checked = tag === "input" && /^(checkbox|radio)$/.test(el.type)
        ? (el.indeterminate ? "mixed" : String(el.checked)) : el.getAttribute("aria-checked");
      if (checked) state.push(checked === "true" ? "checked" : checked === "mixed" ? "mixed" : "unchecked");
      if (el.matches(":disabled") || el.getAttribute("aria-disabled") === "true") state.push("disabled");
      for (const flag of ["expanded","selected","pressed","required"]) {
        if (el.getAttribute("aria-" + flag) === "true") state.push(flag);
      }
      if (el.getAttribute("aria-expanded") === "false") state.push("collapsed");
      if (!onScreen) state.push("offscreen");
      const axRole = ({a:"link", text:"textbox", textarea:"textbox", search:"searchbox",
        email:"textbox", url:"textbox", tel:"textbox", number:"spinbutton", range:"slider",
        submit:"button", reset:"button", password:"textbox",
        select: el.multiple || el.size > 1 ? "listbox" : "combobox"})[role] || role;
      const hay = [tag, role, axRole, label, el.id, el.getAttribute("name"), el.getAttribute("data-testid"),
        el.getAttribute("data-test"), el.getAttribute("placeholder"), el.getAttribute("title"),
        href, value, ...state, ...options].join(" ");
      if (!matches(hay)) continue;
      page.total++;
      if (budget <= 0) continue;
      const css = scope + selector(el);
      let line = css;
      if (role !== tag) line += " [" + clip(role, 28) + "]";
      if (label && !css.includes(quote(label))) line += " " + quote(clip(label, 76));
      if (href && !css.includes("[href=") && !/^(javascript|data):/i.test(href))
        line += " href=" + quote(clip(href, 125));
      if (placeholder && placeholder !== label && !css.includes("[placeholder="))
        line += " placeholder=" + quote(clip(placeholder, 48));
      if (value && value !== label) line += " val=" + quote(clip(value, 60));
      if (options.length) {
        const selected = Array.from(el.selectedOptions, o => clip(clean(o.label), 44));
        const hits = terms.length ? options.filter(matches) : [];
        const shown = (hits.length ? hits : options).slice(0, 12).map(s => clip(s, 36));
        line += " val=" + quote(selected.slice(0, 4).join(", ")) + " opts=" + quote(shown);
        if (shown.length < options.length) line += "/" + options.length;
      }
      if (state.length) line += " [" + state.join(",") + "]";
      const center = (a, b, start, end) => Math.round((onScreen ? Math.max(a, start) + Math.min(b, end) : a + b) / 2);
      line += " @(" + center(r.left, r.right, ctx.left, ctx.right) + "," +
        center(r.top, r.bottom, ctx.top, ctx.bottom) + ")";
      page.controls.push(line);
      if (onScreen && label && label.length <= 256 && css.length <= 512) {
        const x = Math.max(r.left, ctx.left), y = Math.max(r.top, ctx.top);
        page.bounds.push({role: axRole, name: label, ref: css,
          rect: [x, y, Math.min(r.right, ctx.right) - x, Math.min(r.bottom, ctx.bottom) - y]});
      }
      budget -= line.length + 1;
      labels.add(label);
    }
  }

  const text = new Set();
  let remaining = 1750;
  const add = str => {
    const line = clean(str);
    if (!line || labels.has(line) || text.has(line) || !matches(line)) return;
    text.add(line);
    const excerpt = clip(line, Math.min(remaining, 300));
    page.text.push(excerpt);
    remaining -= excerpt.length + 1;
  };
  // Search complete rendered lines before clipping, including past the fold.
  // For an unfiltered view, start at the current viewport, not the page top.
  for (const ctx of roots) {
    if (remaining <= 0) break;
    const root = ctx.root;
    if (terms.length && !root.host) {
      for (const line of root.innerText.split(/\n+/)) {
        if (remaining <= 0) break;
        add(line);
      }
      continue;
    }
    const doc = root.ownerDocument;
    const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    const range = doc.createRange();
    let node;
    while (remaining > 0 && (node = walker.nextNode())) {
      const el = node.parentElement || root.host;
      if (!el || !node.data.trim() || el.closest("script,style,noscript,select,textarea")) continue;
      range.selectNodeContents(node);
      const box = range.getBoundingClientRect();
      if (box.width && box.height && (terms.length || visible(ctx, rect(ctx, box))) && rendered(el))
        add(node.data);
    }
  }
  return page;
})
