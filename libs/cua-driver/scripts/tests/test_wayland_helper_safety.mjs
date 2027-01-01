import assert from 'node:assert/strict';
import { register } from 'node:module';
import { readFile } from 'node:fs/promises';

const extension = new URL('../../wayland-helper/winrects@cua/extension.js', import.meta.url);
const counts = {};
const timers = new Map();
let nextTimer = 1;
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
    PRIORITY_DEFAULT: 0, SOURCE_REMOVE: false,
    Variant: class {
      constructor(type, value) {
        this.type = type;
        this.value = value;
      }
    },
    get_monotonic_time: () => (globalThis.helperClock ?? 0) * 1_000_000,
    timeout_add(priority, delay, callback) {
      bump('timer');
      const id = nextTimer++;
      timers.set(id, { priority, delay, callback });
      return id;
    },
    source_remove(id) {
      bump('remove');
      assert.ok(timers.delete(id), 'removed a live timer');
    },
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
  Main: { layoutManager: stub },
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
    else if (name.endsWith('/main.js')) source = 'export const layoutManager = globalThis.helperMocks.Main.layoutManager';
    else if (name.endsWith('/keyboardManager.js')) source = 'export const getKeyboardManager = () => globalThis.helperMocks.keyboard';
    else source = 'export default globalThis.helperMocks[' + JSON.stringify(name.replace('gi://', '')) + ']';
    return { format: 'module', source, shortCircuit: true };
  }
  const result = await next(url, context);
  if (new URL(url).pathname.endsWith('/extension.js')) return { ...result, format: 'module' };
  return result;
}
`)}`);

for (const version of ['50', '50.1', '50.beta', '50.rc', '51', '45', '46', '47', '48', '49']) {
  globalThis.shellVersion = version;
  const { default: Extension } = await import(`${extension}?${version}`);
  const helper = new Extension();
  for (const key of Object.keys(counts)) delete counts[key];
  if (Number.parseInt(version, 10) >= 50) {
    assert.throws(() => helper.enable(), {
      message: 'winrects@cua is unsupported on GNOME Shell 50 or newer for session safety',
    });
    assert.deepEqual(counts, {});
    helper.disable();
    assert.deepEqual(counts, {});
  } else {
    helper.enable();
    assert.equal(helper.GetVersion(), 15);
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
assert.deepEqual(metadata['shell-version'], ['45', '46', '47', '48', '49']);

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
  helper.enable();
  const invoke = (...args) => {
    const replies = [];
    helper.MoveResizeAsync(args, {
      return_value({ type, value }) {
        assert.equal(type, '(s)');
        assert.equal(value.length, 1);
        replies.push(JSON.parse(value[0]));
      },
      return_dbus_error: (error, message) => replies.push({ error, message }),
    });
    return replies;
  };
  const moveResize = (...args) => {
    const replies = invoke(...args);
    assert.equal(replies.length, 1, 'one immediate reply');
    return replies[0];
  };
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
    const signals = new Map();
    let nextSignal = 1;
    const win = {
      state,
      signals,
      connect(name, callback) {
        const signal = nextSignal++;
        signals.set(signal, { name, callback });
        return signal;
      },
      disconnect: signal => assert.ok(signals.delete(signal)),
      emit(name) {
        for (const signal of signals.values())
          if (signal.name === name) signal.callback(win);
      },
      get minimized() {
        return state.minimized;
      },
      get_stable_sequence: () => id,
      get_pid: () => state.pid,
      is_fullscreen: () => state.fullscreen,
      allows_move: () => state.movable,
      allows_resize: () => state.resizable && !state.maximized && !state.fullscreen,
      get resizeable() {
        return state.resizable;
      },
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
        win.emit('size-changed');
      },
    };
    if (opts.legacyMaximize) {
      win.get_maximized = () => (state.maximized ? globalThis.helperMocks.Meta.MaximizeFlags.BOTH : 0);
    } else {
      win.is_maximized = () => state.maximized;
    }
    win.unmaximize = (...args) => {
      state.maximized = false;
      state.calls.push(['unmaximize', ...args]);
      if (opts.restoredSize) Object.assign(state, opts.restoredSize);
    };
    return win;
  };

  const maximized = { x: 0, y: 0, width: 1920, height: 1080, maximized: true };
  const restoredSize = { width: 900, height: 600 };
  const normal = makeWindow(11, { ...maximized, pid: 101, restoredSize });
  const legacyMax = makeWindow(12, { ...maximized, pid: 102, legacyMaximize: true });
  const maxFixed = makeWindow(13, { pid: 103, maximized: true, resizable: false });
  const maxPinned = makeWindow(14, { pid: 104, maximized: true, movable: false });
  const fixed = makeWindow(15, { pid: 105, width: 400, height: 300, resizable: false });
  const full = makeWindow(16, { pid: 106, fullscreen: true });
  const pinned = makeWindow(17, { pid: 107, x: 10, y: 20, width: 640, height: 480, movable: false });
  const minimized = makeWindow(18, { pid: 108, minimized: true });
  const fixedByHints = makeWindow(19, { pid: 109 });
  fixedByHints.allows_resize = () => false; // Equal minimum and maximum size hints.
  const windows = [normal, legacyMax, maxFixed, maxPinned, fixed, full, pinned, minimized, fixedByHints];
  const nodeGlobal = globalThis.global;
  globalThis.global = {
    get_window_actors: () => windows.map(meta_window => ({ meta_window })),
  };

  for (const win of [normal, legacyMax]) {
    const id = win.get_stable_sequence();
    assert.deepEqual(moveResize(id, win.get_pid(), 0, 0, 1920, 1080), {
      ok: true, id, x: 0, y: 0, w: 1920, h: 1080,
    });
    assert.deepEqual(win.state.calls, []);
    assert.equal(win.state.maximized, true);
  }

  // GNOME 49+ maximized window unmaximizes and calls move_resize_frame.
  assert.equal(normal.allows_resize(), false);
  assert.equal(normal.resizeable, true);
  assert.deepEqual(moveResize(11, 101, 180, 90, 760, 560), {
    ok: true, id: 11, x: 180, y: 90, w: 760, h: 560,
  });
  assert.deepEqual(normal.state.calls, [
    ['unmaximize'],
    ['move_resize_frame', true, 180, 90, 760, 560],
  ]);

  // Negative coordinates are valid (multi-monitor layouts to the left/above primary).
  assert.deepEqual(moveResize(11, 101, -120, -40, 760, 560), {
    ok: true, id: 11, x: -120, y: -40, w: 760, h: 560,
  });
  assert.deepEqual(normal.state.calls.at(-1), ['move_frame', true, -120, -40]);

  // Mutter 45–48 can keep reporting the maximized size until the client
  // commits its saved size. A same-size request before that commit is lost.
  const unmaximize = ['unmaximize', globalThis.helperMocks.Meta.MaximizeFlags.BOTH];
  const resize = ['move_resize_frame', true, 100, 50, 1920, 1080];
  const moved = { ok: true, id: 12, x: 100, y: 50, w: 1920, h: 1080 };
  const moveMax = () => {
    Object.assign(legacyMax.state, maximized, { calls: [] });
    return invoke(12, 102, 100, 50, 1920, 1080);
  };
  const restoreTimers = () => [...timers].filter(([, timer]) => timer.delay === 250);
  const assertClean = () => {
    assert.equal(legacyMax.signals.size, 0);
    assert.equal(restoreTimers().length, 0);
    assert.equal(helper._pendingMoveResizes.size, 0);
  };
  const fireTimeout = () => {
    const [[id, timer]] = restoreTimers();
    assert.equal(timer.priority, globalThis.helperMocks.GLib.PRIORITY_DEFAULT);
    timers.delete(id);
    assert.equal(timer.callback(), globalThis.helperMocks.GLib.SOURCE_REMOVE);
  };

  const pending = moveMax();
  legacyMax.emit('size-changed');
  assert.deepEqual(legacyMax.state.calls, [unmaximize]);
  assert.deepEqual(pending, []);
  assert.equal(restoreTimers().length, 1);
  Object.assign(legacyMax.state, restoredSize);
  legacyMax.emit('size-changed');
  assert.deepEqual(legacyMax.state.calls, [unmaximize, resize]);
  assert.deepEqual(pending, [moved]);
  assertClean();

  Object.assign(normal.state, maximized, { calls: [] });
  assert.deepEqual(moveResize(11, 101, 100, 50, 1920, 1080), { ...moved, id: 11 });
  assert.deepEqual(normal.state.calls, [['unmaximize'], resize]);
  assertClean();

  const delayedRestore = moveMax();
  fireTimeout();
  assert.deepEqual(legacyMax.state.calls, [unmaximize]);
  assert.deepEqual(delayedRestore, [
    {
      error: 'org.cua.WinRects.RestorePending',
      message: 'Window 12 did not restore before MoveResize timeout',
    },
  ]);
  assertClean();

  const unmanaged = moveMax();
  legacyMax.emit('unmanaged');
  assert.deepEqual(unmanaged, [
    {
      error: 'org.cua.WinRects.WindowLost',
      message: 'Window 12 closed while restoring after unmaximize',
    },
  ]);
  assert.deepEqual(legacyMax.state.calls, [unmaximize]);
  assertClean();

  const replaced = moveMax();
  windows[1] = makeWindow(12, { pid: 102 });
  Object.assign(legacyMax.state, restoredSize);
  legacyMax.emit('size-changed');
  assert.deepEqual(replaced, [
    {
      error: 'org.cua.WinRects.WindowLost',
      message: 'Window 12 is no longer the verified target after unmaximize',
    },
  ]);
  assert.deepEqual(windows[1].state.calls, []);
  assert.deepEqual(legacyMax.state.calls, [unmaximize]);
  windows[1] = legacyMax;
  assertClean();

  for (const mutate of [
    state => { state.minimized = true; },
    state => { state.fullscreen = true; },
    state => { state.maximized = true; },
    state => { state.resizable = false; },
    state => { state.movable = false; },
  ]) {
    const changed = moveMax();
    Object.assign(legacyMax.state, restoredSize);
    mutate(legacyMax.state);
    legacyMax.emit('size-changed');
    assert.deepEqual(changed, [
      {
        error: 'org.cua.WinRects.StateChanged',
        message: 'Window 12 changed state while restoring after unmaximize',
      },
    ]);
    assert.deepEqual(legacyMax.state.calls, [unmaximize]);
    Object.assign(legacyMax.state, {
      minimized: false, fullscreen: false, maximized: false, resizable: true, movable: true,
    });
    assertClean();
  }

  const failed = moveMax();
  const apply = legacyMax.move_resize_frame;
  legacyMax.move_resize_frame = () => { throw new Error('move failed'); };
  Object.assign(legacyMax.state, restoredSize);
  legacyMax.emit('size-changed');
  legacyMax.move_resize_frame = apply;
  assert.deepEqual(failed, [
    { error: 'org.cua.WinRects.MoveResizeFailed', message: 'Error: move failed' },
  ]);
  assertClean();

  // Capability checks run BEFORE unmaximize(): neither maxFixed nor maxPinned is unmaximized.
  assert.equal(moveResize(13, 103, 50, 60, 640, 480).error, 'not_resizable');
  assert.equal(maxFixed.state.maximized, true);
  assert.deepEqual(maxFixed.state.calls, []);
  assert.equal(moveResize(14, 104, 50, 60, 640, 480).error, 'not_movable');
  assert.equal(maxPinned.state.maximized, true);
  assert.deepEqual(maxPinned.state.calls, []);

  // Atomic pid mismatch refuses without mutating; pid 0 skips the owner check.
  const mismatch = moveResize(15, 999, 50, 60, 400, 300);
  assert.equal(mismatch.ok, false);
  assert.equal(mismatch.error, 'owner_mismatch');
  assert.equal(mismatch.actual_pid, 105);
  assert.deepEqual(fixed.state.calls, []);

  assert.deepEqual(moveResize(15, 0, 50, 60, 400, 300), {
    ok: true, id: 15, x: 50, y: 60, w: 400, h: 300,
  });
  assert.equal(moveResize(15, 105, 50, 60, 500, 300).error, 'not_resizable');
  assert.deepEqual(fixed.state.calls, [['move_frame', true, 50, 60]]);

  assert.equal(fixedByHints.resizeable, true);
  assert.equal(moveResize(19, 109, 10, 20, 800, 600).error, 'not_resizable');
  assert.deepEqual(fixedByHints.state.calls, []);

  // allows_move: false still permits resize-only at the current origin, while rejecting moves.
  assert.deepEqual(moveResize(17, 107, 10, 20, 800, 600), {
    ok: true, id: 17, x: 10, y: 20, w: 800, h: 600,
  });
  assert.deepEqual(pinned.state.calls, [['move_resize_frame', true, 10, 20, 800, 600]]);
  assert.equal(moveResize(17, 107, 0, 0, 800, 600).error, 'not_movable');

  // Fullscreen and minimized windows refuse without mutating.
  assert.equal(moveResize(16, 106, 0, 0, 800, 600).error, 'fullscreen');
  assert.deepEqual(full.state.calls, []);
  const minReply = moveResize(18, 108, 0, 0, 800, 600);
  assert.equal(minReply.ok, false);
  assert.equal(minReply.error, 'minimized');
  assert.deepEqual(minimized.state.calls, []);

  // Missing window and non-integer / non-positive geometry arguments refuse cleanly.
  assert.equal(moveResize(999, 101, 0, 0, 800, 600).error, 'window_not_found');
  for (const args of [
    [11, 101, 0, 0, 0, 600],
    [11, 101, 0, 0, 800, -5],
    [11, 101, 1.5, 0, 800, 600],
    [11, 101, 0, 2.5, 800, 600],
    [11, 101, 0, 0, 800.5, 600],
    [11, 101, Number.NaN, 0, 800, 600],
    [11, 101, 0, 0, Number.POSITIVE_INFINITY, 600],
  ]) {
    const reply = moveResize(...args);
    assert.equal(reply.ok, false, JSON.stringify(args));
    assert.equal(reply.error, 'invalid_size', JSON.stringify(args));
  }

  const disabled = moveMax();
  helper.disable();
  assert.deepEqual(disabled, [
    { error: 'org.cua.WinRects.Disabled', message: 'WinRects extension disabled' },
  ]);
  assert.deepEqual(legacyMax.state.calls, [unmaximize]);
  assertClean();
  assert.equal(timers.size, 0);
  globalThis.global = nodeGlobal;
}
