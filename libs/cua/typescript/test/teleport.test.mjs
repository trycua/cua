// `@trycua/cua/teleport`: the headless "Teleport an app…" state machine,
// drag payloads (the same cases as the Rust parser), window drops, the core
// JSON converters and the rendered markup. No native library, no Space, no
// host apps: every catalog and plan here is a fixture.
import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { dirname, join } from "node:path"
import { test } from "node:test"
import { fileURLToPath } from "node:url"

import {
  CUA_INSTALL_URL,
  TeleportPickerController,
  canConfirm,
  requiresCuaApp,
  classifyBrowserDrop,
  defineTeleportElements,
  entryFromCore,
  idleWindowDrop,
  initialState,
  parseDrop,
  planFromCore,
  pngDataUrl,
  progress,
  reduce,
  reduceWindowDrop,
  renderDropZone,
  renderPicker,
  runEventFromCore,
  runReportFromCore,
  sections,
  browserViewportOrigin,
  screenToClient,
} from "../dist/teleport/index.js"

const here = dirname(fileURLToPath(import.meta.url))
const drops = JSON.parse(
  readFileSync(join(here, "../../crates/cua-teleport/src/ux/testdata/drops.json"), "utf8"),
)

// Core JSON as `cua_teleport::ux` serializes it (snake_case).
const coreVscode = {
  id: "vscode",
  name: "Visual Studio Code",
  host_path: "/fixture/Visual Studio Code.app",
  host_app_id: "com.microsoft.VSCode",
  version: "1.0.0",
  icon: null,
  capability: "install_only",
  reason: null,
  moves: ["app_only", "app_with_files"],
  provider_id: null,
  install: { kind: "manifest", id: "vscode", version: "1.139.0", license: "MIT", arches: ["aarch64", "x86_64"] },
  launch: { bin: "code", args: ["--no-sandbox"], terminal: false },
  last_used_ms: null,
}
const vscode = entryFromCore(coreVscode)
const firefox = entryFromCore({
  ...coreVscode,
  id: "firefox",
  name: "Firefox",
  host_path: "/fixture/Firefox.app",
  host_app_id: "org.mozilla.firefox",
  capability: "full",
  moves: ["app_only", "app_with_files", "app_with_state"],
  provider_id: "firefox",
  install: { kind: "image" },
  launch: { bin: "firefox", args: [], terminal: false },
  last_used_ms: 5,
})
const safari = entryFromCore({
  ...coreVscode,
  id: "com.apple.Safari",
  name: "Safari",
  host_path: "/fixture/Safari.app",
  host_app_id: "com.apple.Safari",
  capability: "unsupported",
  reason: "no Linux build in the install manifest and no teleport provider for its state",
  moves: [],
  install: null,
  launch: null,
})
const catalog = [firefox, vscode, safari]

const corePlan = {
  app: coreVscode,
  space_id: "space://direct/127.0.0.1:3211",
  moves: "app_with_files",
  steps: [
    { kind: "install", ids: ["vscode"] },
    { kind: "send_files", paths: ["/tmp/project"], subdir: "Teleported" },
    { kind: "launch", bin: "code", args: ["--no-sandbox", "/root/Downloads/Teleported/project"], files: ["/root/Downloads/Teleported/project"], terminal: false },
  ],
  consent: [
    { kind: "install", key: "vscode", label: "Install Visual Studio Code 1.139.0", detail: "pinned, verified by sha256 7a8d", bytes: 0, sensitive: false },
    { kind: "folder", key: "/tmp/project", label: "/tmp/project", detail: "2 files, to /root/Downloads/Teleported/project", bytes: 18, sensitive: false },
  ],
  sensitive: false,
  total_bytes: 18,
  warnings: [],
}

test("drag payloads parse the same as the Rust core", () => {
  for (const c of drops.cases) {
    const p = parseDrop(c.items)
    assert.equal(p.kind, c.kind, JSON.stringify(c.items))
    for (const k of ["apps", "files", "urls", "ignored"]) assert.deepEqual(p[k], c[k], `${k} of ${JSON.stringify(c.items)}`)
  }
})

test("a dropped path of slashes is read in linear time", () => {
  // Any page can put this on a drag; it must not freeze the app it lands on.
  const start = performance.now()
  const parsed = parseDrop([`/${"/".repeat(200_000)}x`, "/a//", "//", "C:\\dir\\"])
  assert.ok(performance.now() - start < 2_000, `took ${performance.now() - start} ms`)
  assert.deepEqual(parsed.files.slice(1), ["/a", "//", "C:\\dir"])
})

test("browser drops find the app by URI, then by file name", () => {
  const byUri = classifyBrowserDrop({ uriList: "file:///fixture/Visual%20Studio%20Code.app/" }, catalog)
  assert.equal(byUri.kind, "app")
  assert.equal(byUri.entry.id, "vscode")
  const byName = classifyBrowserDrop({ fileNames: ["Firefox.app"] }, catalog)
  assert.equal(byName.kind, "app")
  assert.equal(byName.entry.id, "firefox")
  const unknown = classifyBrowserDrop({ fileNames: ["Nope.app"] }, catalog)
  assert.equal(unknown.kind, "app")
  assert.equal(unknown.entry, null)
  assert.deepEqual(classifyBrowserDrop({ fileNames: ["notes.txt"] }, catalog), { kind: "files", names: ["notes.txt"], paths: [] })
  assert.deepEqual(classifyBrowserDrop({ text: "https://example.com" }, catalog), { kind: "url", urls: ["https://example.com"] })
  assert.deepEqual(classifyBrowserDrop({}, catalog), { kind: "empty" })
})

test("text dragged from a page is never read as a path", () => {
  for (const text of ["/etc/passwd", "file:///home/me/.ssh/id_ed25519", "/fixture/Visual Studio Code.app", "C:\\secrets.txt"]) {
    assert.deepEqual(classifyBrowserDrop({ text }, catalog), { kind: "empty" }, text)
  }
  // Nor added to what the user did drop.
  assert.deepEqual(classifyBrowserDrop({ uriList: "file:///tmp/a.txt", text: "/etc/passwd", fileNames: ["a.txt"] }, catalog), {
    kind: "files",
    names: ["a.txt"],
    paths: ["/tmp/a.txt"],
  })
  assert.deepEqual(classifyBrowserDrop({ uriList: "https://example.com/", text: "https://example.com/" }, catalog), {
    kind: "url",
    urls: ["https://example.com/"],
  })
})

test("core JSON converts to the SDK record shape", () => {
  assert.equal(vscode.installSource, "manifest")
  assert.equal(vscode.installId, "vscode")
  assert.equal(vscode.launchBin, "code")
  assert.equal(JSON.parse(vscode.json).id, "vscode")
  const plan = planFromCore(corePlan)
  assert.deepEqual(plan.steps.map((s) => s.kind), ["install", "files", "launch"])
  assert.equal(plan.steps[1].summary, "Send 1 item(s) to ~/Downloads/Teleported")
  assert.equal(plan.steps[2].summary, "Open code with 1 item(s)")
  assert.equal(plan.totalBytes, 18)
  const ev = runEventFromCore({ step: 1, steps: 3, kind: "files", phase: "progress", detail: "/tmp/project", done_bytes: 9, total_bytes: 18 })
  assert.equal(ev.doneBytes, 9)
  const r = runReportFromCore({
    app_id: "vscode",
    installed: ["vscode"],
    sent: [
      { source: "/host/a.txt", dest: "/home/cua/Downloads/Teleported/a.txt" },
      { source: "/host/a.txt", dest: "/home/cua/Downloads/Teleported/a (1).txt" },
      "/x",
      null,
      42,
      {},
      { source: "/host/missing-dest.txt" },
      { dest: 123 },
    ],
    imported: [],
    skipped: [],
    launched: true,
  })
  assert.equal(r.launched, true)
  assert.deepEqual(r.sent, [
    "/home/cua/Downloads/Teleported/a.txt",
    "/home/cua/Downloads/Teleported/a (1).txt",
    "/x",
  ])
  assert.deepEqual(runReportFromCore({ app_id: "vscode", sent: "not-a-list" }).sent, [])
})

test("the picker walks pick, options, consent, run, done", () => {
  let s = initialState("Dev Space")
  s = reduce(s, { type: "loaded", entries: catalog })
  assert.equal(s.step, "pick")
  assert.equal(s.selectedId, "firefox")
  assert.deepEqual(sections(s).map((x) => [x.title, x.entries.map((e) => e.id)]), [
    ["Recent", ["firefox"]],
    ["Apps", ["vscode"]],
    ["Not available", ["com.apple.Safari"]],
  ])
  // Search narrows and moves the selection to a visible, enabled row.
  s = reduce(s, { type: "query", query: "visual" })
  assert.equal(s.selectedId, "vscode")
  // An unsupported row cannot be chosen.
  assert.equal(reduce(s, { type: "choose", id: "com.apple.Safari" }), s)
  s = reduce(s, { type: "choose" })
  assert.equal(s.step, "options")
  assert.equal(s.move, "app_only")
  s = reduce(s, { type: "move", move: "app_with_files" })
  assert.equal(reduce(s, { type: "plan" }).step, "options", "files are required")
  s = reduce(s, { type: "files", files: ["/tmp/project", "/tmp/project"] })
  assert.deepEqual(s.files, ["/tmp/project"])
  assert.equal(reduce(s, { type: "move", move: "app_with_state" }).move, "app_with_files", "not offered")
  s = reduce(s, { type: "plan" })
  assert.equal(s.step, "planning")
  s = reduce(s, { type: "planned", plan: planFromCore(corePlan) })
  assert.equal(s.step, "consent")
  assert.ok(canConfirm(s))
  s = reduce(s, { type: "confirm" })
  s = reduce(s, { type: "progress", event: { step: 1, steps: 3, kind: "files", phase: "progress", detail: "", doneBytes: 9, totalBytes: 18 } })
  assert.equal(Math.round(progress(s) * 100), 50)
  s = reduce(s, { type: "finished", report: { appId: "vscode", installed: ["vscode"], sent: ["/x"], imported: [], skipped: [], launched: true } })
  assert.equal(s.step, "done")
})

test("secrets need an acknowledgement; errors go back where they came from", () => {
  let s = reduce(initialState("S"), { type: "preselect", entry: firefox })
  assert.equal(s.step, "options")
  s = reduce(s, { type: "move", move: "app_with_state" })
  s = reduce(s, { type: "plan" })
  s = reduce(s, { type: "failed", message: "boom" })
  assert.equal(s.step, "error")
  assert.equal(reduce(s, { type: "back" }).step, "options")
  s = reduce(reduce(s, { type: "back" }), { type: "plan" })
  const secret = planFromCore({ ...corePlan, sensitive: true, consent: [{ kind: "secret", key: "cookies.sqlite", label: "Cookies", detail: "", bytes: 1, sensitive: true }] })
  s = reduce(s, { type: "planned", plan: secret })
  assert.equal(canConfirm(s), false)
  assert.equal(reduce(s, { type: "confirm" }).step, "consent")
  s = reduce(s, { type: "acknowledge", value: true })
  assert.equal(reduce(s, { type: "confirm" }).step, "running")
  // Preselecting an unsupported app explains why.
  const e = reduce(initialState("S"), { type: "preselect", entry: safari })
  assert.equal(e.step, "error")
  assert.match(e.error, /no Linux build/)
  // A catalog that arrives after planning began keeps the flow.
  let p = reduce(reduce(initialState("S"), { type: "preselect", entry: vscode }), { type: "plan" })
  p = reduce(p, { type: "loaded", entries: catalog })
  assert.equal(p.step, "planning")
  assert.equal(p.entries.length, 3)
  // A drop with files defaults to "with files".
  assert.equal(reduce(initialState("S"), { type: "preselect", entry: vscode, files: ["/a"] }).move, "app_with_files")
})

test("the controller drives a host end to end", async () => {
  const calls = []
  const host = {
    catalog: async () => catalog,
    plan: async (entry, options) => {
      calls.push(["plan", entry.id, options])
      return planFromCore(corePlan)
    },
    run: async (plan, consent, onEvent) => {
      calls.push(["run", plan.app.id, consent])
      onEvent({ step: 0, steps: 3, kind: "install", phase: "started", detail: "", doneBytes: 0, totalBytes: 0 })
      return { appId: "vscode", installed: ["vscode"], sent: [], imported: [], skipped: [], launched: true }
    },
    chooseFiles: async () => ["/tmp/project"],
  }
  const c = new TeleportPickerController(host, { spaceName: "Dev" })
  let changes = 0
  const stop = c.subscribe(() => changes++)
  await c.load()
  c.choose("vscode")
  c.dispatch({ type: "move", move: "app_with_files" })
  await c.chooseFiles()
  await c.plan()
  assert.equal(c.state.step, "consent")
  await c.confirm()
  assert.equal(c.state.step, "done")
  assert.deepEqual(calls[0], ["plan", "vscode", { moves: "app_with_files", files: ["/tmp/project"] }])
  assert.deepEqual(calls[1], ["run", "vscode", { approved: true, acknowledgeSensitive: false, saveToKeyvault: false, acknowledgeRelayPlaintext: false }])
  assert.ok(changes >= 6)
  stop()
  // A failing catalog surfaces an error.
  const bad = new TeleportPickerController({ ...host, catalog: async () => { throw new Error("no apps") } }, { spaceName: "Dev" })
  await bad.load()
  assert.equal(bad.state.step, "error")
  assert.equal(bad.state.error, "no apps")
})

test("files chosen for one app are not added to another", async () => {
  let picked
  const host = { catalog: async () => catalog, chooseFiles: () => new Promise((resolve) => (picked = resolve)) }
  const c = new TeleportPickerController(host, { spaceName: "Dev" })
  await c.load()
  c.choose("vscode")
  const choosing = c.chooseFiles()
  c.dispatch({ type: "back" })
  c.choose("firefox")
  picked(["/private/vscode-project"])
  await choosing
  assert.equal(c.state.entry.id, "firefox")
  assert.deepEqual(c.state.files, [])
})

/** A promise and its two ends. */
function deferred() {
  const d = {}
  d.promise = new Promise((resolve, reject) => Object.assign(d, { resolve, reject }))
  return d
}

test("a plan for one app is not shown for another", async () => {
  const plans = []
  const ran = []
  const host = {
    catalog: async () => catalog,
    plan: (entry) => {
      const d = deferred()
      plans.push({ entry, ...d })
      return d.promise
    },
    run: async (plan) => {
      ran.push(plan.app.id)
      return runReportFromCore({ app_id: plan.app.id })
    },
  }
  const forApp = (entry) => ({ ...planFromCore(corePlan), app: entry })
  const c = new TeleportPickerController(host, { spaceName: "Dev", preselect: { entry: vscode } })
  const first = c.plan()
  c.dispatch({ type: "preselect", entry: firefox })
  const second = c.plan()
  plans[0].resolve(forApp(vscode))
  await first
  assert.equal(c.state.step, "planning", "still waiting for Firefox's plan")
  plans[1].resolve(forApp(firefox))
  await second
  assert.equal(c.state.plan.app.id, "firefox")
  await c.confirm()
  assert.deepEqual(ran, ["firefox"])

  // A late failure does not end the other app's flow either.
  const failing = new TeleportPickerController(host, { spaceName: "Dev", preselect: { entry: vscode } })
  const planning = failing.plan()
  failing.dispatch({ type: "preselect", entry: firefox })
  plans.at(-1).reject(new Error("boom"))
  await planning
  assert.equal(failing.state.step, "options")
  assert.equal(failing.state.error, null)
})

test("a run's events and report stay with its app", async () => {
  const runs = []
  const host = {
    catalog: async () => catalog,
    plan: async (entry) => ({ ...planFromCore(corePlan), app: entry }),
    run: (plan, _consent, onEvent) => {
      const d = deferred()
      runs.push({ plan, onEvent, ...d })
      return d.promise
    },
  }
  const event = { step: 0, steps: 1, kind: "install", phase: "started", detail: "", doneBytes: 0, totalBytes: 0 }
  const c = new TeleportPickerController(host, { spaceName: "Dev", preselect: { entry: vscode } })
  await c.plan()
  const first = c.confirm()
  c.dispatch({ type: "preselect", entry: firefox })
  await c.plan()
  const second = c.confirm()
  assert.equal(c.state.step, "running")
  runs[0].onEvent(event)
  runs[0].resolve(runReportFromCore({ app_id: "vscode" }))
  await first
  assert.equal(c.state.step, "running", "Firefox is still going")
  assert.deepEqual(c.state.events, [])
  runs[1].resolve(runReportFromCore({ app_id: "firefox" }))
  await second
  assert.equal(c.state.step, "done")
  assert.equal(c.state.report.appId, "firefox")
})

test("files stay behind when only the app is moved", async () => {
  const asked = []
  const host = {
    catalog: async () => catalog,
    plan: async (_entry, options) => {
      asked.push(options)
      return planFromCore(corePlan)
    },
  }
  const c = new TeleportPickerController(host, { spaceName: "Dev", preselect: { entry: vscode, files: ["/tmp/a"] } })
  c.dispatch({ type: "move", move: "app_only" })
  await c.plan()
  assert.deepEqual(asked, [{ moves: "app_only", files: [] }])
})

test("a file chooser that fails is shown, and back returns to the options", async () => {
  const host = { catalog: async () => catalog, chooseFiles: async () => { throw new Error("no file access") } }
  const c = new TeleportPickerController(host, { spaceName: "Dev" })
  await c.load()
  c.choose("vscode")
  c.dispatch({ type: "files", files: ["/a"] })
  await c.chooseFiles()
  assert.equal(c.state.step, "error")
  assert.equal(c.state.error, "no file access")
  c.dispatch({ type: "back" })
  assert.equal(c.state.step, "options")
  assert.deepEqual(c.state.files, ["/a"])
})

test("a catalog that fails late does not hide a running teleport", async () => {
  let failCatalog
  let finish
  const host = {
    catalog: () => new Promise((_, reject) => (failCatalog = reject)),
    plan: async () => planFromCore(corePlan),
    run: () => new Promise((resolve) => (finish = resolve)),
  }
  const c = new TeleportPickerController(host, { spaceName: "Dev", preselect: { entry: vscode, files: ["/tmp/a"] } })
  const loading = c.load()
  await c.plan()
  c.dispatch({ type: "acknowledge", value: true })
  c.dispatch({ type: "acknowledge-relay-plaintext", value: true })
  const running = c.confirm()
  assert.equal(c.state.step, "running")
  failCatalog(new Error("catalog down"))
  await loading
  assert.equal(c.state.step, "running")
  finish(runReportFromCore({ app_id: "vscode" }))
  await running
  assert.equal(c.state.step, "done")
})

test("back from a failed catalog loads it again", async () => {
  let tries = 0
  const host = {
    catalog: async () => {
      if (++tries === 1) throw new Error("no apps")
      return [vscode]
    },
  }
  const c = new TeleportPickerController(host, { spaceName: "Dev" })
  await c.load()
  assert.equal(c.state.step, "error")
  c.dispatch({ type: "back" })
  await new Promise((r) => setImmediate(r))
  assert.equal(tries, 2)
  assert.equal(c.state.step, "pick")
})

test("a Keyvault requires_cua_app refusal becomes the Install Cua prompt", async () => {
  // Every shape the refusal reaches a client in: the SDK error text, the
  // teleport_app tool result, and the Keyvault's own RequiresCuaApp record.
  const shapes = [
    new Error("teleport refused: requires_cua_app: teleport goes through the Cua Keyvault, which needs the Cua app"),
    { moved: false, error: { code: "requires_cua_app", message: "no Keyvault" } },
    { installed: false, install_url: "https://cua.ai/download", open_url: "cua://keyvault", message: "Teleport requires the Cua app" },
  ]
  for (const shape of shapes) {
    const p = requiresCuaApp(shape)
    assert.ok(p, JSON.stringify(shape))
    assert.equal(p.title, "Install Cua to teleport your session")
    assert.match(p.message, /keeps your logins in its Keyvault and asks you before sharing them/)
    assert.equal(p.url, CUA_INSTALL_URL)
  }
  // Installed but not running: open it instead.
  const open = requiresCuaApp("requires_cua_app: Cua is installed but not running")
  assert.equal(open.installed, true)
  assert.equal(open.url, "cua://keyvault")
  // Other failures stay raw; the link never comes from the error.
  assert.equal(requiresCuaApp(new Error("denied")), null)
  assert.equal(requiresCuaApp({ error: { code: "disabled" } }), null)
  assert.equal(requiresCuaApp({ code: "requires_cua_app", install_url: "https://evil.example" }).url, CUA_INSTALL_URL)

  // The controller shows the prompt instead of the raw error, and back clears it.
  const host = {
    catalog: async () => catalog,
    plan: async () => planFromCore({ ...corePlan, moves: "app_only", steps: [corePlan.steps[0]], consent: [corePlan.consent[0]] }),
    run: async () => {
      throw Object.assign(new Error("requires_cua_app: teleport goes through the Cua Keyvault"), { tag: "TeleportRefused" })
    },
  }
  const c = new TeleportPickerController(host, { spaceName: "Dev" })
  await c.load()
  c.choose("firefox")
  await c.plan()
  await c.confirm()
  assert.equal(c.state.step, "error")
  assert.equal(c.state.installPrompt?.title, "Install Cua to teleport your session")
  const html = renderPicker(c, new Map())
  assert.match(html, /Install Cua to teleport your session/)
  assert.match(html, /href="https:\/\/cua\.ai\/install"/)
  assert.doesNotMatch(html, /requires_cua_app/)
  c.dispatch({ type: "back" })
  assert.equal(c.state.step, "consent")
  assert.equal(c.state.installPrompt, null)
  // Any other failure keeps the raw message and no prompt.
  const other = reduce(initialState("S"), { type: "failed", message: "boom" })
  assert.equal(other.installPrompt, null)
  assert.match(renderPicker({ state: other }, new Map()), /boom/)
})

test("window drops show the preview and commit over a Space", () => {
  const win = { windowId: 7, appName: "Visual Studio Code", title: "main.rs" }
  let r = reduceWindowDrop(idleWindowDrop, { phase: "start", x: 0, y: 0, window: win, app: vscode })
  assert.equal(r.capture, 7)
  assert.ok(r.state.active)
  r = reduceWindowDrop(r.state, { phase: "thumbnail", url: "data:image/png;base64,AA==" })
  r = reduceWindowDrop(r.state, { phase: "over", id: "space://direct/1" })
  const html = renderDropZone(r.state, "Dev")
  assert.match(html, /data:image\/png;base64,AA==/)
  assert.match(html, /Release to teleport to Dev/)
  const end = reduceWindowDrop(r.state, { phase: "end", x: 1, y: 1 })
  assert.equal(end.commit.targetId, "space://direct/1")
  assert.equal(end.commit.app.id, "vscode")
  assert.equal(end.state.active, false)
  // Unsupported apps and releases outside a Space commit nothing.
  assert.equal(reduceWindowDrop(idleWindowDrop, { phase: "start", x: 0, y: 0, window: win, app: safari }).state.active, false)
  const out = reduceWindowDrop(reduceWindowDrop(idleWindowDrop, { phase: "start", x: 0, y: 0, window: win, app: vscode }).state, { phase: "end", x: 0, y: 0 })
  assert.equal(out.commit, null)
  assert.deepEqual(screenToClient(110, 220, { x: 10, y: 20 }), { x: 100, y: 200 })
  assert.deepEqual(browserViewportOrigin({ screenX: 0, screenY: 0, outerWidth: 1000, innerWidth: 1000, outerHeight: 900, innerHeight: 800 }), { x: 0, y: 100 })
  assert.equal(pngDataUrl(new Uint8Array([1, 2, 3])), "data:image/png;base64,AQID")
})

test("the rendered picker escapes names and disables unsupported apps", () => {
  const evil = entryFromCore({ ...coreVscode, id: "x", name: "<img onerror=1>", capability: "unsupported", moves: [], reason: "nope" })
  const c = new TeleportPickerController({ catalog: async () => [evil], plan: async () => { throw new Error() }, run: async () => { throw new Error() } }, { spaceName: "A&B" })
  c.dispatch({ type: "loaded", entries: [evil, vscode] })
  const html = renderPicker(c, new Map())
  assert.ok(!html.includes("<img onerror"))
  assert.match(html, /&lt;img onerror=1&gt;/)
  assert.match(html, /Teleport an app to A&amp;B/)
  assert.match(html, /data-id="x"[^>]*disabled/)
})

// -- <cua-teleport-picker> ---------------------------------------------------

/** Just enough DOM to run the element: its shadow root records the markup and
 * delivers events to the listeners the element registered. */
class FakeElement extends EventTarget {
  isConnected = false
  shadowRoot = null
  attributes = {}
  getAttribute(name) {
    return this.attributes[name] ?? null
  }
  attachShadow() {
    const listeners = {}
    this.shadowRoot = {
      innerHTML: "",
      activeElement: null,
      querySelector: () => null,
      addEventListener: (type, fn) => (listeners[type] = fn),
      fire: (type, target) => listeners[type]({ target }),
    }
    return this.shadowRoot
  }
}

/** The control rendered with this `data-act`, as { checked, disabled }, or null. */
function control(el, act) {
  const tag = el.shadowRoot.innerHTML.match(new RegExp(`<(?:input|button)[^>]*data-act="${act}"[^>]*>`))?.[0]
  return tag ? { checked: / checked/.test(tag), disabled: / disabled/.test(tag) } : null
}

/** Uses a rendered, enabled control the way a person would. */
function press(el, act, checked) {
  const found = control(el, act)
  assert.ok(found, `${act} is rendered`)
  if (found.disabled) return
  const target = { dataset: { act }, checked, closest: (sel) => (sel === "[data-act]" ? target : null) }
  el.shadowRoot.fire(checked === undefined ? "click" : "change", target)
}

const settle = () => new Promise((resolve) => setImmediate(resolve))

/** The picker element, opened on the consent screen for `plan`. */
async function pickerAtConsent(t, plan, spaceName = "Dev") {
  const before = globalThis.HTMLElement
  globalThis.HTMLElement = FakeElement
  t.after(() => {
    if (before === undefined) delete globalThis.HTMLElement
    else globalThis.HTMLElement = before
  })
  const defined = new Map()
  defineTeleportElements({ get: (name) => defined.get(name), define: (name, cls) => defined.set(name, cls) })
  const runs = []
  const el = new (defined.get("cua-teleport-picker"))()
  el.attributes["space-name"] = spaceName
  el.preselect = { entry: vscode }
  el.host = {
    catalog: async () => catalog,
    plan: async () => planFromCore({ ...corePlan, ...plan }),
    run: async (_plan, consent) => {
      runs.push(consent)
      return { appId: "vscode", installed: ["vscode"], sent: [], imported: [], skipped: [], launched: true }
    },
  }
  el.isConnected = true
  el.connectedCallback()
  await settle()
  press(el, "plan")
  await settle()
  assert.equal(el.controller.state.step, "consent")
  return { el, runs }
}

test("the picker element asks before sending through a relay that is not end-to-end encrypted", async (t) => {
  const { el, runs } = await pickerAtConsent(t, { relay_unsealed: true }, "<b>Old</b>")
  assert.match(el.shadowRoot.innerHTML, /&lt;b&gt;Old&lt;\/b&gt; is too old for end-to-end encryption/)
  assert.ok(!el.shadowRoot.innerHTML.includes("<b>Old"))
  assert.deepEqual(control(el, "ack-relay"), { checked: false, disabled: false })
  assert.equal(control(el, "ack"), null)

  // Unchecked: the button is disabled, and confirming anyway sends nothing.
  assert.equal(control(el, "confirm").disabled, true)
  await el.controller.confirm()
  assert.equal(el.controller.state.step, "consent")
  assert.deepEqual(runs, [])

  // Unchecking takes the consent back.
  press(el, "ack-relay", true)
  assert.equal(control(el, "ack-relay").checked, true)
  assert.equal(control(el, "confirm").disabled, false)
  press(el, "ack-relay", false)
  assert.equal(control(el, "ack-relay").checked, false)
  assert.equal(control(el, "confirm").disabled, true)

  press(el, "ack-relay", true)
  press(el, "confirm")
  await settle()
  assert.equal(el.controller.state.step, "done")
  assert.deepEqual(runs, [
    { approved: true, acknowledgeSensitive: false, saveToKeyvault: false, acknowledgeRelayPlaintext: true },
  ])
})

test("the picker element needs each acknowledgement on its own when a plan has both", async (t) => {
  const { el, runs } = await pickerAtConsent(t, { relay_unsealed: true, sensitive: true })
  press(el, "ack", true)
  assert.equal(control(el, "ack-relay").checked, false)
  assert.equal(control(el, "confirm").disabled, true)
  press(el, "ack-relay", true)
  press(el, "ack", false)
  assert.equal(control(el, "confirm").disabled, true)
  press(el, "ack", true)
  press(el, "confirm")
  await settle()
  assert.equal(el.controller.state.step, "done")
  assert.equal(runs[0].acknowledgeSensitive, true)
  assert.equal(runs[0].acknowledgeRelayPlaintext, true)
})

test("the picker element shows no relay warning for a sealed connection", async (t) => {
  const { el, runs } = await pickerAtConsent(t, { relay_unsealed: false })
  assert.equal(control(el, "ack-relay"), null)
  assert.doesNotMatch(el.shadowRoot.innerHTML, /end-to-end encryption/)
  press(el, "confirm")
  await settle()
  assert.equal(el.controller.state.step, "done")
  assert.equal(runs[0].acknowledgeRelayPlaintext, false)
})

// -- the one drop zone -------------------------------------------------------

import {
  DROP_ZONE_CAPTION,
  DROP_ZONE_SEND_FILE,
  DROP_ZONE_TELEPORT_APP,
  dropZoneStatusLine,
  idleDropZone,
  isInsideZone,
  renderTeleportDropZone,
  sendingLabel,
} from "../dist/teleport/index.js"

test("the drop zone is one caption and two actions", () => {
  const html = renderTeleportDropZone({})
  assert.equal((html.match(/<p class="caption">/g) ?? []).length, 1)
  assert.ok(html.includes(DROP_ZONE_CAPTION))
  assert.ok(html.includes(`data-act="send-file">${DROP_ZONE_SEND_FILE}`))
  assert.ok(html.includes(`data-act="teleport-app">${DROP_ZONE_TELEPORT_APP}`))
  assert.ok(!html.includes("data-drop-target"))
  assert.ok(!html.includes('role="status"'))
  assert.ok(renderTeleportDropZone({ over: true }).includes('data-drop-target="true"'))
  assert.ok(!renderTeleportDropZone({ canSendFile: false }).includes("send-file"))
})

test("the drop zone says concretely what it did", () => {
  assert.equal(dropZoneStatusLine(idleDropZone), null)
  assert.equal(sendingLabel(["/tmp/a/report.pdf"]), "report.pdf")
  assert.equal(sendingLabel(["a", "b", "c"]), "3 files")
  assert.equal(dropZoneStatusLine({ kind: "sending", label: "report.pdf" }), "Sending report.pdf…")
  assert.equal(
    dropZoneStatusLine({ kind: "sent", files: [{ name: "report.pdf", bytes: 2048, dest: "~/Downloads" }] }),
    "report.pdf (2.0 KB) verified in ~/Downloads",
  )
  assert.equal(
    dropZoneStatusLine({ kind: "sent", files: [{ name: "a", bytes: 1024, dest: "d" }, { name: "b", bytes: 1024, dest: "d" }] }),
    "2 files (2.0 KB) verified",
  )
  const failed = renderTeleportDropZone({ status: { kind: "failed", message: "<no space>" } })
  assert.ok(failed.includes('data-kind="failed"'))
  assert.ok(failed.includes("&lt;no space&gt;"), "escaped")
  const busy = renderTeleportDropZone({ status: { kind: "sending", label: "x" } })
  assert.ok(busy.includes('data-busy="true"'))
  assert.equal((busy.match(/ disabled/g) ?? []).length, 2)
})

test("the drop zone hit-test", () => {
  const el = { getBoundingClientRect: () => ({ left: 10, top: 20, right: 110, bottom: 70, width: 100, height: 50 }) }
  assert.equal(isInsideZone(el, { x: 10, y: 20 }), true)
  assert.equal(isInsideZone(el, { x: 60, y: 45 }), true)
  assert.equal(isInsideZone(el, { x: 111, y: 45 }), false)
  assert.equal(isInsideZone(null, { x: 0, y: 0 }), false)
  const hidden = { getBoundingClientRect: () => ({ left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 }) }
  assert.equal(isInsideZone(hidden, { x: 0, y: 0 }), false)
})
