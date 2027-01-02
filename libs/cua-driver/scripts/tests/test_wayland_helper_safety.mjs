import assert from 'node:assert/strict';
import { register } from 'node:module';
import { readFile } from 'node:fs/promises';

const extension = new URL('../../wayland-helper/winrects@cua/extension.js', import.meta.url);
const counts = {};
const bump = key => { counts[key] = (counts[key] ?? 0) + 1; return 1; };
const stub = new Proxy(function () {}, {
  get: () => stub,
  apply: () => stub,
  construct: () => stub,
});
// GDK's modifier masks, which Clutter reuses.
const ModifierType = {
  SHIFT_MASK: 1, LOCK_MASK: 2, CONTROL_MASK: 4, MOD1_MASK: 8, MOD2_MASK: 16, MOD3_MASK: 32, MOD4_MASK: 64, MOD5_MASK: 128,
};
const WindowType = { NORMAL: 0, DROPDOWN_MENU: 9, POPUP_MENU: 10, TOOLTIP: 11, COMBO: 13 };
const keymap = { caps: false, num: true, get_caps_lock_state: () => keymap.caps, get_num_lock_state: () => keymap.num };
globalThis.helperMocks = {
  Gio: {
    _promisify() {},
    DBusExportedObject: { wrapJSObject: () => {
      bump('wrap');
      return { export: () => bump('export'), unexport: () => bump('unexport') };
    } },
    DBus: { session: {} }, BusType: { SESSION: 0 }, BusNameOwnerFlags: { REPLACE: 0 },
    bus_own_name: () => bump('own'), bus_unown_name: () => bump('unown'),
  },
  GLib: {
    get_monotonic_time: () => (globalThis.helperClock ?? 0) * 1_000_000,
    timeout_add: () => bump('timer'), source_remove: () => bump('remove'),
  },
  Shell: { Screenshot: class {} },
  St: new Proxy({}, { get: () => class { constructor() { bump('actor'); return stub; } } }),
  Clutter: {
    ActorAlign: stub, AnimationMode: stub, ModifierType,
    get_default_backend: () => ({ get_default_seat: () => ({ get_keymap: () => keymap }) }),
  },
  Meta: { WindowType, MaximizeFlags: { HORIZONTAL: 1, VERTICAL: 2, BOTH: 3 } }, Cogl: stub,
  keyboard: { _xkbOptions: [], _current: { groupIndex: 1 } },
  cairo: new Proxy(function () {}, {
    get: () => globalThis.helperMocks.cairo,
    construct: () => { bump('cairo'); return stub; },
  }),
  Main: {
    layoutManager: stub,
    overview: { visible: false, hide() { this.visible = false; } },
    activateWindow(win, time) { win.activate(time); },
  },
};
register(`data:text/javascript,${encodeURIComponent(`
export async function resolve(specifier, context, next) {
  if (specifier.startsWith('gi://') || specifier.startsWith('resource:///') || specifier === 'cairo')
    return { url: 'mock:' + specifier + (specifier.endsWith('/config.js') ? new URL(context.parentURL).search : ''), shortCircuit: true };
  return next(specifier, context);
}
export async function load(url, context, next) {
  if (url.startsWith('mock:')) {
    const name = url.slice(5);
    let source;
    if (name.endsWith('/extension.js')) source = 'export class Extension {}';
    else if (name.includes('/config.js')) source = 'export const PACKAGE_VERSION = globalThis.shellVersion';
    else if (name.endsWith('/main.js')) source = 'export const layoutManager = globalThis.helperMocks.Main.layoutManager; export const overview = globalThis.helperMocks.Main.overview; export const activateWindow = (...a) => globalThis.helperMocks.Main.activateWindow(...a);';
    else if (name.endsWith('/keyboardManager.js')) source = 'export const getKeyboardManager = () => globalThis.helperMocks.keyboard';
    else source = 'export default globalThis.helperMocks[' + JSON.stringify(name.replace('gi://', '')) + ']';
    return { format: 'module', source, shortCircuit: true };
  }
  const result = await next(url, context);
  if (new URL(url).pathname.endsWith('/extension.js')) return { ...result, format: 'module' };
  return result;
}
`)}`);

for (const version of ['51', '51.1', '52', '50', '50.1', '50.beta', '50.rc', '45', '46', '47', '48', '49']) {
  globalThis.shellVersion = version;
  const { default: Extension } = await import(`${extension}?${version}`);
  const helper = new Extension();
  for (const key of Object.keys(counts)) delete counts[key];
  if (Number.parseInt(version, 10) >= 51) {
    assert.throws(() => helper.enable(), {
      message: 'winrects@cua is unsupported on GNOME Shell 51 or newer for session safety',
    });
    assert.deepEqual(counts, {});
    helper.disable();
    assert.deepEqual(counts, {});
  } else {
    helper.enable();
    assert.equal(helper.GetVersion(), 16);
    assert.equal(counts.export, 1);
    assert.equal(counts.own, 1);
    assert.equal(counts.actor, 5);
    assert.equal(counts.timer, 1);
    helper.disable();
    assert.equal(counts.unexport, 1);
    assert.equal(counts.unown, 1);
    assert.equal(counts.remove, 1);
  }
}
const metadata = JSON.parse(await readFile(new URL('metadata.json', extension)));
assert.deepEqual(metadata['shell-version'], ['45', '46', '47', '48', '49', '50']);
assert.equal(metadata.version, 16);

// API 14: what a key press goes through, and which windows are popups.
{
  const { default: Extension } = await import(`${extension}?keyboard`);
  const helper = new Extension();
  const manager = globalThis.helperMocks.keyboard;
  let modifiers = ModifierType.LOCK_MASK | ModifierType.MOD2_MASK;
  const window = (id, type) => ({
    get_stable_sequence: () => id, get_pid: () => 7, get_title: () => `w${id}`, get_window_type: () => type,
    get_frame_rect: () => ({ x: 0, y: 0, width: 9, height: 9 }),
  });
  const windows = Object.values(WindowType).map((type, id) => window(id, type));
  const nodeGlobal = globalThis.global;
  globalThis.global = {
    get_pointer: () => [0, 0, modifiers],
    get_window_actors: () => windows.map(meta_window => ({ meta_window, visible: true })),
    display: { focus_window: null, sort_windows_by_stacking: list => list },
  };
  const keyboard = () => JSON.parse(helper.GetKeyboard());
  assert.deepEqual(keyboard(), { layout: 1, caps: false, num: true, modifier_held: false }, 'a lock is not a held key');
  for (const held of ['SHIFT_MASK', 'CONTROL_MASK', 'MOD1_MASK', 'MOD4_MASK', 'MOD5_MASK']) {
    modifiers = ModifierType[held];
    assert.equal(keyboard().modifier_held, true, held);
  }
  // A key that switches layouts does so without the Shell knowing.
  manager._xkbOptions = ['compose:ralt', 'grp:alt_shift_toggle'];
  assert.equal(keyboard().layout, null);
  manager._xkbOptions = ['compose:ralt'];
  assert.equal(keyboard().layout, 1);
  manager._current = null;
  assert.equal(keyboard().layout, null);

  const popups = JSON.parse(helper.GetRects()).map(({ popup }) => popup);
  assert.deepEqual(popups, [false, true, true, true, true]);
  globalThis.global = nodeGlobal;
}

// API 11: the helper plays cua-driver's planned poses and paints its halo.
{
  globalThis.shellVersion = '49';
  globalThis.helperClock = 100;
  const { default: Extension } = await import(`${extension}?poses`);
  const helper = new Extension();
  helper.enable();
  for (const key of Object.keys(counts)) delete counts[key];
  const near = (actual, expected) => assert.ok(Math.abs(actual - expected) < 1e-9, `${actual} != ${expected}`);

  // Until a look arrives the older glow stays; a bad look is ignored.
  assert.equal(helper._look, null);
  helper.SetCursorLook('not json');
  const float = { secs: 4, sway: 1.6406, bob: 1.9688, lift: 1.6406, tilt: 0.04363, hold: 0.5, ease_in: 0.8, ease_out: 0.2 };
  helper.SetCursorLook(JSON.stringify({ float: { ...float, sway: -1 }, halo: null }));
  helper.SetCursorLook(JSON.stringify({ float: { ...float, ease_out: 0 }, halo: null }));
  assert.equal(helper._look, null);
  const look = {
    float,
    halo: { rgb: '#5ec0e8', radius: 14, peak: 0.11, stops: [[0, 1], [0.45, 0.55], [1, 0]], body: [2, 11.9] },
  };
  helper.SetCursorLook(JSON.stringify(look));
  assert.deepEqual(helper._look.halo.rgb, [0x5e, 0xc0, 0xe8]);
  helper.SetCursorLook(JSON.stringify({ ...look, halo: null }));
  assert.equal(helper._look.halo, null, 'cursor.halo off');
  helper.SetCursorLook(JSON.stringify(look));

  // Before any track a fresh cursor floats fully: the historical loop.
  near(helper._pose(100).dy, float.bob - float.lift);
  near(helper._pose(100).rotation, float.tilt);
  near(helper._pose(101).dx, float.sway);
  near(helper._pose(102).dy, -float.bob - float.lift);

  // A move: poses interpolate, and the float is exactly 0 at the arrival.
  const samples = [
    [0, 100, 100, 0.5, -1, 0],
    [0.2, 300, 200, 1, -2.2, 0.4],
    [0.4, 500, 300, 0, 0, 0],
    [0.5, 501, 300, 0, 0, 0],
  ];
  // The float clock at the last sample: phase 7.3 s, held 0.1 s from 0.
  const rest = [7.3, 0.1, 0];
  helper.PlayCursorPath(JSON.stringify({ samples, arrival: 0.4, rest }));
  assert.equal(counts.timer, 1, 'one frame timer while the path plays');
  assert.ok(helper._path);
  near(helper._pose(100).dy, -1);
  near(helper._pose(100.1).dx, 0.75);
  near(helper._pose(100.1).dy, -1.6);
  near(helper._pose(100.1).rotation, 0.2);
  near(helper._pose(100.4).dy, 0);
  near(helper._pose(100.4).dx, 0);
  near(helper._pose(100.4).rotation, 0);
  near(helper._rest.at, 100.5);

  // Malformed tracks change nothing.
  for (const bad of [
    '{}',
    JSON.stringify({ samples: [], rest }),
    JSON.stringify({ samples: [[0, 1, 2, 3, 4]], rest }),
    JSON.stringify({ samples: [[0, 0, 0, 0, 0]], rest }),
    JSON.stringify({ samples: [[0.2, 0, 0, 0, 0, 0], [0.1, 0, 0, 0, 0, 0]], rest }),
    JSON.stringify({ samples: [[0, Infinity, 0, 0, 0, 0]], rest }),
    JSON.stringify({ samples: [[0, 0, 0, 0, 0, 0]], arrival: -1, rest }),
    JSON.stringify({ samples: [[0, 0, 0, 0, 0, 0]], arrival: null }),
    JSON.stringify({ samples: [[0, 0, 0, 0, 0, 0]], arrival: null, rest: [0, -1, 0] }),
  ])
    helper.PlayCursorPath(bad);
  assert.deepEqual(helper._path.samples, samples);

  // A click on the point the move settles onto lets it finish.
  helper.ClickPulse(501, 300);
  assert.ok(helper._path, 'settling move kept');
  near(helper._rest.phase, 7.3);
  // A click elsewhere ends it and snaps.
  helper.ClickPulse(800, 600);
  assert.equal(helper._path, null);
  assert.equal(helper._cursorX, 800);
  assert.equal(counts.remove, 1);

  // At rest the float carries on from the track's clock: still held at 0
  // just after, then eased back in on the same phase (no restart).
  helper.PlayCursorPath(JSON.stringify({ samples: [[0, 800, 600, 0, 0, 0]], arrival: null, rest }));
  near(helper._rest.at, 100);
  assert.equal(helper._pose(100.3).dx, 0);
  assert.equal(helper._pose(100.3).rotation, 0);
  // 2 s on: phase 9.3 s (0.325 of a loop), amplitude 1.
  const angle = (9.3 % 4) / 4 * 2 * Math.PI;
  near(helper._pose(102).dx, float.sway * Math.sin(angle));
  near(helper._pose(102).dy, float.bob * Math.cos(angle) - float.lift);
  near(helper._pose(102).rotation, float.tilt * Math.cos(angle));

  // A cue at rest (typing, scroll) eases it out from where it is, keeps
  // the phase and holds it at exactly 0.
  globalThis.helperClock = 102;
  const before = helper._pose(102);
  helper.SetCursorState('text', '', '', true);
  near(helper._rest.phase, 9.3);
  near(helper._pose(102).dy, before.dy);
  assert.equal(helper._pose(102.25).dy, 0);
  assert.equal(helper._pose(102.25).rotation, 0);
  assert.ok(Math.abs(helper._pose(104).dy) > 0.1, 'back in after the hold');
  // And a click at rest holds it at 0 too.
  globalThis.helperClock = 104;
  helper.ClickPulse(800, 600);
  globalThis.helperClock = 104.3;
  assert.equal(helper._pose(104.3).dx, 0);

  // Float off: the look carries no float.
  helper.SetCursorLook(JSON.stringify({ ...look, float: null }));
  assert.equal(helper._pose(106.4).dy, 0);
  assert.equal(helper._pose(106.4).rotation, 0);

  helper.PlayCursorPath(JSON.stringify({ samples, arrival: 0.4, rest }));
  helper.HideCursor();
  assert.equal(helper._path, null, 'hiding stops the path');
  helper.disable();
  delete globalThis.helperClock;
}

// API 15: MoveResize validates pid/args/capabilities before mutating and handles GNOME 45-49 maximize APIs.
{
  const { default: Extension } = await import(`${extension}?move_resize`);
  const helper = new Extension();
  const makeWindow = (id, opts = {}) => {
    const state = {
      pid: opts.pid ?? 100,
      x: opts.x ?? 10,
      y: opts.y ?? 20,
      width: opts.width ?? 640,
      height: opts.height ?? 480,
      maximized: opts.maximized ?? false,
      fullscreen: opts.fullscreen ?? false,
      minimized: opts.minimized ?? false,
      movable: opts.movable ?? true,
      resizable: opts.resizable ?? true,
      calls: [],
    };
    const win = {
      state,
      get minimized() {
        return state.minimized;
      },
      get_stable_sequence: () => id,
      get_pid: () => state.pid,
      is_fullscreen: () => state.fullscreen,
      allows_move: () => state.movable,
      allows_resize: () => state.resizable,
      get_frame_rect: () => ({ x: state.x, y: state.y, width: state.width, height: state.height }),
      move_frame: (userOp, x, y) => {
        state.calls.push(['move_frame', userOp, x, y]);
        state.x = x;
        state.y = y;
      },
      move_resize_frame: (userOp, x, y, width, height) => {
        state.calls.push(['move_resize_frame', userOp, x, y, width, height]);
        state.x = x;
        state.y = y;
        state.width = width;
        state.height = height;
      },
    };
    if (opts.legacyMaximize) {
      win.get_maximized = () => (state.maximized ? globalThis.helperMocks.Meta.MaximizeFlags.BOTH : 0);
      win.unmaximize = flags => {
        state.maximized = false;
        state.calls.push(['unmaximize', flags]);
      };
    } else {
      win.is_maximized = () => state.maximized;
      win.unmaximize = () => {
        state.maximized = false;
        state.calls.push(['unmaximize']);
      };
    }
    return win;
  };

  const normal = makeWindow(11, { pid: 101, maximized: true });
  const legacyMax = makeWindow(12, {
    pid: 102,
    x: 0,
    y: 0,
    width: 1920,
    height: 1080,
    maximized: true,
    legacyMaximize: true,
  });
  const maxFixed = makeWindow(13, { pid: 103, maximized: true, resizable: false });
  const maxPinned = makeWindow(14, { pid: 104, maximized: true, movable: false });
  const fixed = makeWindow(15, { pid: 105, width: 400, height: 300, resizable: false });
  const full = makeWindow(16, { pid: 106, fullscreen: true });
  const pinned = makeWindow(17, { pid: 107, x: 10, y: 20, width: 640, height: 480, movable: false });
  const minimized = makeWindow(18, { pid: 108, minimized: true });
  const nodeGlobal = globalThis.global;
  globalThis.global = {
    get_window_actors: () =>
      [normal, legacyMax, maxFixed, maxPinned, fixed, full, pinned, minimized].map(meta_window => ({
        meta_window,
      })),
  };

  // GNOME 49+ maximized window unmaximizes and calls move_resize_frame.
  assert.deepEqual(JSON.parse(helper.MoveResize(11, 101, 180, 90, 760, 560)), {
    ok: true, id: 11, x: 180, y: 90, w: 760, h: 560,
  });
  assert.deepEqual(normal.state.calls, [
    ['unmaximize'],
    ['move_resize_frame', true, 180, 90, 760, 560],
  ]);

  // Negative coordinates are valid (multi-monitor layouts to the left/above primary).
  assert.deepEqual(JSON.parse(helper.MoveResize(11, 101, -120, -40, 760, 560)), {
    ok: true, id: 11, x: -120, y: -40, w: 760, h: 560,
  });
  assert.deepEqual(normal.state.calls.at(-1), ['move_frame', true, -120, -40]);

  // GNOME 45-48 maximized window uses get_maximized() / unmaximize(Meta.MaximizeFlags.BOTH)
  // and still calls move_resize_frame even when target width/height match the pre-unmaximize rect.
  assert.deepEqual(JSON.parse(helper.MoveResize(12, 102, 0, 0, 1920, 1080)), {
    ok: true, id: 12, x: 0, y: 0, w: 1920, h: 1080,
  });
  assert.deepEqual(legacyMax.state.calls, [
    ['unmaximize', globalThis.helperMocks.Meta.MaximizeFlags.BOTH],
    ['move_resize_frame', true, 0, 0, 1920, 1080],
  ]);

  // Capability checks run BEFORE unmaximize(): neither maxFixed nor maxPinned is unmaximized.
  assert.equal(JSON.parse(helper.MoveResize(13, 103, 50, 60, 640, 480)).error, 'not_resizable');
  assert.equal(maxFixed.state.maximized, true);
  assert.deepEqual(maxFixed.state.calls, []);
  assert.equal(JSON.parse(helper.MoveResize(14, 104, 50, 60, 640, 480)).error, 'not_movable');
  assert.equal(maxPinned.state.maximized, true);
  assert.deepEqual(maxPinned.state.calls, []);

  // Atomic pid mismatch refuses without mutating; pid 0 skips the owner check.
  const mismatch = JSON.parse(helper.MoveResize(15, 999, 50, 60, 400, 300));
  assert.equal(mismatch.ok, false);
  assert.equal(mismatch.error, 'owner_mismatch');
  assert.equal(mismatch.actual_pid, 105);
  assert.deepEqual(fixed.state.calls, []);

  assert.deepEqual(JSON.parse(helper.MoveResize(15, 0, 50, 60, 400, 300)), {
    ok: true, id: 15, x: 50, y: 60, w: 400, h: 300,
  });
  assert.deepEqual(fixed.state.calls, [['move_frame', true, 50, 60]]);
  assert.equal(JSON.parse(helper.MoveResize(15, 105, 50, 60, 500, 300)).error, 'not_resizable');

  // allows_move: false still permits resize-only at the current origin, while rejecting moves.
  assert.deepEqual(JSON.parse(helper.MoveResize(17, 107, 10, 20, 800, 600)), {
    ok: true, id: 17, x: 10, y: 20, w: 800, h: 600,
  });
  assert.deepEqual(pinned.state.calls, [['move_resize_frame', true, 10, 20, 800, 600]]);
  assert.equal(JSON.parse(helper.MoveResize(17, 107, 0, 0, 800, 600)).error, 'not_movable');

  // Fullscreen and minimized windows refuse without mutating.
  assert.equal(JSON.parse(helper.MoveResize(16, 106, 0, 0, 800, 600)).error, 'fullscreen');
  assert.deepEqual(full.state.calls, []);
  const minReply = JSON.parse(helper.MoveResize(18, 108, 0, 0, 800, 600));
  assert.equal(minReply.ok, false);
  assert.equal(minReply.error, 'minimized');
  assert.deepEqual(minimized.state.calls, []);

  // Missing window and non-integer / non-positive geometry arguments refuse cleanly.
  assert.equal(JSON.parse(helper.MoveResize(999, 101, 0, 0, 800, 600)).error, 'window_not_found');
  for (const args of [
    [11, 101, 0, 0, 0, 600],
    [11, 101, 0, 0, 800, -5],
    [11, 101, 1.5, 0, 800, 600],
    [11, 101, 0, 2.5, 800, 600],
    [11, 101, 0, 0, 800.5, 600],
    [11, 101, Number.NaN, 0, 800, 600],
    [11, 101, 0, 0, Number.POSITIVE_INFINITY, 600],
  ]) {
    const reply = JSON.parse(helper.MoveResize(...args));
    assert.equal(reply.ok, false, JSON.stringify(args));
    assert.equal(reply.error, 'invalid_size', JSON.stringify(args));
  }

  globalThis.global = nodeGlobal;
}

// API 16: GNOME 50 ActivateAsync hardening (overview dismissal, retries, teardown cleanup, and error safety).
{
  const glib = globalThis.helperMocks.GLib;
  const main = globalThis.helperMocks.Main;
  const saved = {
    hasVariant: Object.hasOwn(glib, 'Variant'),
    Variant: glib.Variant,
    hasSourceRemoveConst: Object.hasOwn(glib, 'SOURCE_REMOVE'),
    SOURCE_REMOVE: glib.SOURCE_REMOVE,
    hasSourceContinueConst: Object.hasOwn(glib, 'SOURCE_CONTINUE'),
    SOURCE_CONTINUE: glib.SOURCE_CONTINUE,
    timeout_add: glib.timeout_add,
    source_remove: glib.source_remove,
    overviewVisible: main.overview.visible,
    activateWindow: main.activateWindow,
    nodeGlobal: globalThis.global,
    shellVersion: globalThis.shellVersion,
  };

  let helper = null;
  try {
    let nextTimerId = 100;
    const timers = new Map();
    const removedTimers = [];
    glib.Variant = class {
      constructor(sig, val) {
        this.sig = sig;
        this.val = val;
      }
    };
    glib.SOURCE_REMOVE = false;
    glib.SOURCE_CONTINUE = true;
    glib.timeout_add = (_prio, intervalMs, cb) => {
      const id = nextTimerId++;
      timers.set(id, { intervalMs, cb });
      return id;
    };
    glib.source_remove = id => {
      removedTimers.push(id);
      timers.delete(id);
      return true;
    };

    const lastActivationTimer = () => {
      const entries = [...timers.entries()].filter(([, t]) => t.intervalMs !== 33);
      return entries.at(-1) ?? null;
    };

    globalThis.shellVersion = '50';
    const { default: Extension } = await import(`${extension}?activate50`);

    // 1. Target not found resolves immediately with [false] and schedules no retry timer.
    {
      helper = new Extension();
      helper.enable();
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [],
        display: { focus_window: null },
      };
      let returned = null;
      helper.ActivateAsync([999], { return_value: v => { returned = v; } });
      assert.deepEqual(returned?.val, [false]);
      assert.equal(helper._pendingTimers.size, 0);
      assert.equal(lastActivationTimer(), null);
      helper.disable();
      helper = null;
    }

    // 2. Immediate focus on attempt 1 resolves [true] and cleans up its pending timer.
    {
      helper = new Extension();
      helper.enable();
      const target = {
        get_stable_sequence: () => 10,
        minimized: false,
        activate() {
          globalThis.global.display.focus_window = target;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      let returned = null;
      helper.ActivateAsync([10], { return_value: v => { returned = v; } });
      const [timerId, timer] = lastActivationTimer();
      assert.equal(timer.intervalMs, 40, 'retry interval fits comfortably within Rust FOCUS_CONFIRM');
      assert.equal(helper._pendingTimers.has(timerId), true);
      assert.equal(timer.cb(), false);
      assert.deepEqual(returned?.val, [true]);
      assert.equal(helper._pendingTimers.has(timerId), false);
      helper.disable();
      helper = null;
    }

    // 3. GNOME 50 overview dismissal, unminimize, and consistent Main.activateWindow on retry.
    {
      helper = new Extension();
      helper.enable();
      main.overview.visible = true;
      const mainActivateCalls = [];
      main.activateWindow = (win, time) => {
        mainActivateCalls.push([win, time]);
        win.activate(time);
      };
      let activatedCalls = 0;
      const target = {
        get_stable_sequence: () => 42,
        minimized: true,
        unminimize() { this.minimized = false; },
        activate() {
          activatedCalls += 1;
          if (!main.overview.visible && activatedCalls >= 2)
            globalThis.global.display.focus_window = target;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      let returned = null;
      helper.ActivateAsync([42], { return_value: v => { returned = v; } });
      assert.equal(main.overview.visible, false, 'overview dismissed');
      assert.equal(target.minimized, false, 'unminimized before activate');
      assert.equal(mainActivateCalls.length, 1, 'initial activation uses Main.activateWindow');
      const [timerId, timer] = lastActivationTimer();
      assert.equal(timer.cb(), true);
      assert.equal(timer.cb(), true);
      assert.equal(mainActivateCalls.length, 2, 'retry activation also uses Main.activateWindow');
      assert.equal(timer.cb(), false);
      assert.deepEqual(returned?.val, [true]);
      assert.equal(helper._pendingTimers.has(timerId), false);
      helper.disable();
      helper = null;
    }

    // 4. Timeout after max attempts (4 x 40ms = 160ms < 500ms) returns [false] + SOURCE_REMOVE.
    {
      helper = new Extension();
      helper.enable();
      main.activateWindow = saved.activateWindow;
      const target = {
        get_stable_sequence: () => 43,
        minimized: false,
        activate() {},
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      let returned = null;
      helper.ActivateAsync([43], { return_value: v => { returned = v; } });
      const [timerId, timer] = lastActivationTimer();
      assert.equal(timer.cb(), true);
      assert.equal(timer.cb(), true);
      assert.equal(timer.cb(), true);
      assert.equal(returned, null);
      assert.equal(timer.cb(), false);
      assert.deepEqual(returned?.val, [false]);
      assert.equal(helper._pendingTimers.has(timerId), false);
      helper.disable();
      helper = null;
    }

    // 5. disable() cancels pending timers cleanly without calling return_value or target.activate after teardown.
    {
      helper = new Extension();
      helper.enable();
      removedTimers.length = 0;
      let activateCount = 0;
      const target = {
        get_stable_sequence: () => 44,
        minimized: false,
        activate() { activateCount += 1; },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      let returnCalls = 0;
      helper.ActivateAsync([44], { return_value: () => { returnCalls += 1; } });
      const [timerId, timer] = lastActivationTimer();
      assert.equal(helper._pendingTimers.has(timerId), true);
      assert.equal(activateCount, 1);

      helper.disable();
      helper = null;
      assert.ok(removedTimers.includes(timerId), 'disable() removes pending ActivateAsync timer');
      assert.equal(returnCalls, 0, 'disable() never invokes return_value');

      // Even if a queued callback fires post-disable, it stops cleanly without touching invocation or target.
      assert.equal(timer.cb(), false);
      assert.equal(returnCalls, 0);
      assert.equal(activateCount, 1);
    }

    // 6. Target disappearing mid-retry resolves [false] without hanging D-Bus or re-activating a dead window.
    {
      helper = new Extension();
      helper.enable();
      let activateCount = 0;
      const target = {
        get_stable_sequence: () => 45,
        minimized: false,
        activate() { activateCount += 1; },
      };
      let actors = [{ meta_window: target, visible: true }];
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => actors,
        display: { focus_window: null },
      };
      let returned = null;
      helper.ActivateAsync([45], { return_value: v => { returned = v; } });
      const [timerId, timer] = lastActivationTimer();
      assert.equal(timer.cb(), true);
      assert.equal(activateCount, 1);

      // Window closes before attempt 2.
      actors = [];
      assert.equal(timer.cb(), false);
      assert.deepEqual(returned?.val, [false]);
      assert.equal(activateCount, 1, 'vanished target is never re-activated');
      assert.equal(helper._pendingTimers.has(timerId), false);
      helper.disable();
      helper = null;
    }

    // 7. Exception thrown inside retry callback resolves [false] cleanly instead of hanging D-Bus.
    {
      helper = new Extension();
      helper.enable();
      const target = {
        get_stable_sequence: () => 46,
        minimized: false,
        activate() {},
      };
      let shouldThrow = false;
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => {
          if (shouldThrow) throw new Error('compositor actor destroyed');
          return [{ meta_window: target, visible: true }];
        },
        display: { focus_window: null },
      };
      let returned = null;
      helper.ActivateAsync([46], { return_value: v => { returned = v; } });
      const [timerId, timer] = lastActivationTimer();
      assert.equal(timer.cb(), true);
      shouldThrow = true;
      assert.equal(timer.cb(), false);
      assert.deepEqual(returned?.val, [false]);
      assert.equal(helper._pendingTimers.has(timerId), false);
      helper.disable();
      helper = null;
    }
  } finally {
    if (helper) helper.disable();
    if (saved.hasVariant) glib.Variant = saved.Variant;
    else delete glib.Variant;
    if (saved.hasSourceRemoveConst) glib.SOURCE_REMOVE = saved.SOURCE_REMOVE;
    else delete glib.SOURCE_REMOVE;
    if (saved.hasSourceContinueConst) glib.SOURCE_CONTINUE = saved.SOURCE_CONTINUE;
    else delete glib.SOURCE_CONTINUE;
    glib.timeout_add = saved.timeout_add;
    glib.source_remove = saved.source_remove;
    main.overview.visible = saved.overviewVisible;
    main.activateWindow = saved.activateWindow;
    globalThis.global = saved.nodeGlobal;
    globalThis.shellVersion = saved.shellVersion;
  }
}
