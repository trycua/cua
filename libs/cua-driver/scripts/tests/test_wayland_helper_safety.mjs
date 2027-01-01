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
  Meta: { WindowType }, Cogl: stub,
  keyboard: { _xkbOptions: [], _current: { groupIndex: 1 } },
  cairo: new Proxy(function () {}, {
    get: () => globalThis.helperMocks.cairo,
    construct: () => { bump('cairo'); return stub; },
  }),
  Main: {
    layoutManager: stub,
    overview: { visible: false, hide() { this.visible = false; } },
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
    else if (name.endsWith('/main.js')) source = 'export const layoutManager = globalThis.helperMocks.Main.layoutManager; export const overview = globalThis.helperMocks.Main.overview;';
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
    assert.equal(helper.GetVersion(), 14);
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

// ActivateAsync: overview dismissal wait, observation-only focus checks, teardown cancellation, and error safety.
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
    get_monotonic_time: glib.get_monotonic_time,
    timeout_add: glib.timeout_add,
    source_remove: glib.source_remove,
    overviewVisible: main.overview.visible,
    overviewHide: main.overview.hide,
    nodeGlobal: globalThis.global,
    shellVersion: globalThis.shellVersion,
    hasHelperClock: Object.hasOwn(globalThis, 'helperClock'),
    helperClock: globalThis.helperClock,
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

    const activationTimers = () =>
      [...timers.entries()].filter(([, t]) => t.intervalMs !== 33);
    const makeInvocation = () => {
      const replies = [];
      const errors = [];
      return {
        replies,
        errors,
        return_value: v => replies.push(v),
        return_dbus_error: (name, msg) => errors.push([name, msg]),
      };
    };

    globalThis.shellVersion = '49';
    const { default: Extension } = await import(`${extension}?activate49`);

    // 1. Target not found replies immediately with [false] and schedules no timer.
    {
      timers.clear();
      globalThis.helperClock = 10;
      helper = new Extension();
      helper.enable();
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [],
        display: { focus_window: null },
      };
      const inv = makeInvocation();
      helper.ActivateAsync([999], inv);
      assert.deepEqual(inv.replies.map(r => r.val), [[false]]);
      assert.equal(helper._pendingActivations.size, 0);
      assert.equal(activationTimers().length, 0);
      helper.disable();
      helper = null;
    }

    // 2. Normal activation settles at 100 ms with one target.activate call.
    {
      timers.clear();
      globalThis.helperClock = 10;
      main.overview.visible = false;
      main.overview.hide = () => { throw new Error('hide must not run when overview is closed'); };
      helper = new Extension();
      helper.enable();
      let activateCalls = 0;
      const target = {
        get_stable_sequence: () => 10,
        activate() {
          activateCalls += 1;
          globalThis.global.display.focus_window = target;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      const inv = makeInvocation();
      helper.ActivateAsync([10], inv);
      assert.equal(activateCalls, 1);
      const [[timerId, timer]] = activationTimers();
      assert.equal(timer.intervalMs, 100);
      assert.equal(helper._pendingActivations.has(timerId), true);
      globalThis.helperClock = 10.1;
      assert.equal(timer.cb(), false);
      assert.deepEqual(inv.replies.map(r => r.val), [[true]]);
      assert.equal(helper._pendingActivations.size, 0);
      helper.disable();
      helper = null;
    }

    // 3. Asynchronous overview dismissal holds the reply until overview.visible clears.
    {
      timers.clear();
      globalThis.helperClock = 20;
      main.overview.visible = true;
      let hideCalls = 0;
      main.overview.hide = () => { hideCalls += 1; };
      helper = new Extension();
      helper.enable();
      let activateCalls = 0;
      const target = {
        get_stable_sequence: () => 42,
        activate() {
          activateCalls += 1;
          globalThis.global.display.focus_window = target;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      const inv = makeInvocation();
      helper.ActivateAsync([42], inv);
      assert.equal(activateCalls, 1);
      assert.equal(hideCalls, 1);
      const [[settleId, settleTimer]] = activationTimers();
      assert.equal(settleTimer.intervalMs, 100);

      // At 100 ms focus_window is already target, but overview still holds input.
      globalThis.helperClock = 20.1;
      assert.equal(settleTimer.cb(), false);
      timers.delete(settleId);
      assert.equal(inv.replies.length, 0, 'must not confirm while overview is visible');
      const [[pollId, pollTimer]] = activationTimers();
      assert.equal(pollTimer.intervalMs, 20);
      assert.equal(helper._pendingActivations.has(pollId), true);

      // At 240 ms overview is still closing.
      globalThis.helperClock = 20.24;
      assert.equal(pollTimer.cb(), true);
      assert.equal(inv.replies.length, 0);

      // At 260 ms _hideDone() has cleared overview.visible.
      main.overview.visible = false;
      globalThis.helperClock = 20.26;
      assert.equal(pollTimer.cb(), false);
      assert.deepEqual(inv.replies.map(r => r.val), [[true]]);
      assert.equal(activateCalls, 1, 'no retry activation after overview closes');
      assert.equal(helper._pendingActivations.size, 0);
      helper.disable();
      helper = null;
    }

    // 4. Overview that never closes times out at the 360 ms monotonic budget with [false].
    {
      timers.clear();
      globalThis.helperClock = 30;
      main.overview.visible = true;
      main.overview.hide = () => {};
      helper = new Extension();
      helper.enable();
      const target = {
        get_stable_sequence: () => 43,
        activate() {
          globalThis.global.display.focus_window = target;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      const inv = makeInvocation();
      helper.ActivateAsync([43], inv);
      const [[settleId, settleTimer]] = activationTimers();
      globalThis.helperClock = 30.1;
      assert.equal(settleTimer.cb(), false);
      timers.delete(settleId);
      const [[, pollTimer]] = activationTimers();
      globalThis.helperClock = 30.34;
      assert.equal(pollTimer.cb(), true);
      assert.equal(inv.replies.length, 0);
      globalThis.helperClock = 30.36;
      assert.equal(pollTimer.cb(), false);
      assert.deepEqual(inv.replies.map(r => r.val), [[false]]);
      assert.equal(helper._pendingActivations.size, 0);
      helper.disable();
      helper = null;
    }

    // 4b. Late overview dismissal after the 360 ms deadline is rejected even when focus_window matches.
    {
      timers.clear();
      globalThis.helperClock = 35;
      main.overview.visible = true;
      main.overview.hide = () => {};
      helper = new Extension();
      helper.enable();
      const target = {
        get_stable_sequence: () => 44,
        activate() {
          globalThis.global.display.focus_window = target;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      const inv = makeInvocation();
      helper.ActivateAsync([44], inv);
      const [[settleId, settleTimer]] = activationTimers();
      globalThis.helperClock = 35.1;
      assert.equal(settleTimer.cb(), false);
      timers.delete(settleId);
      const [[, pollTimer]] = activationTimers();

      // Overview finishes closing after the 360 ms deadline (e.g. 365 ms -> tick at 369 ms).
      main.overview.visible = false;
      globalThis.helperClock = 35.369;
      assert.equal(pollTimer.cb(), false);
      assert.deepEqual(inv.replies.map(r => r.val), [[false]]);
      assert.equal(helper._pendingActivations.size, 0);
      helper.disable();
      helper = null;
    }

    // 4c. Exact 360_000 us boundary from a fractional-second monotonic start rejects late dismissal.
    {
      timers.clear();
      let nowUs = 3_600_000_002;
      glib.get_monotonic_time = () => nowUs;
      try {
        main.overview.visible = true;
        main.overview.hide = () => {};
        helper = new Extension();
        helper.enable();
        const target = {
          get_stable_sequence: () => 45,
          activate() {
            globalThis.global.display.focus_window = target;
          },
        };
        globalThis.global = {
          get_current_time: () => 1234,
          get_window_actors: () => [{ meta_window: target, visible: true }],
          display: { focus_window: null },
        };
        const inv = makeInvocation();
        helper.ActivateAsync([45], inv);
        const [[settleId, settleTimer]] = activationTimers();
        nowUs = 3_600_100_002;
        assert.equal(settleTimer.cb(), false);
        timers.delete(settleId);
        const [[, pollTimer]] = activationTimers();

        // Exactly 360_000 us after start: expired even with overview closed and target focused.
        main.overview.visible = false;
        nowUs = 3_600_360_002;
        assert.equal(pollTimer.cb(), false);
        assert.deepEqual(inv.replies.map(r => r.val), [[false]]);
        assert.equal(helper._pendingActivations.size, 0);
        helper.disable();
        helper = null;
      } finally {
        glib.get_monotonic_time = saved.get_monotonic_time;
      }
    }

    // 5. Overlapping A then B: each activates once, A returns [false] without stealing focus from B.
    {
      timers.clear();
      globalThis.helperClock = 40;
      main.overview.visible = false;
      helper = new Extension();
      helper.enable();
      let aCalls = 0;
      let bCalls = 0;
      const winA = {
        get_stable_sequence: () => 50,
        activate() {
          aCalls += 1;
          globalThis.global.display.focus_window = winA;
        },
      };
      const winB = {
        get_stable_sequence: () => 51,
        activate() {
          bCalls += 1;
          globalThis.global.display.focus_window = winB;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [
          { meta_window: winA, visible: true },
          { meta_window: winB, visible: true },
        ],
        display: { focus_window: null },
      };
      const invA = makeInvocation();
      const invB = makeInvocation();
      helper.ActivateAsync([50], invA);
      globalThis.helperClock = 40.02;
      helper.ActivateAsync([51], invB);
      const [[, timerA], [, timerB]] = activationTimers();
      globalThis.helperClock = 40.1;
      assert.equal(timerA.cb(), false);
      assert.deepEqual(invA.replies.map(r => r.val), [[false]]);
      assert.equal(globalThis.global.display.focus_window, winB, 'A must not steal focus from B');
      globalThis.helperClock = 40.12;
      assert.equal(timerB.cb(), false);
      assert.deepEqual(invB.replies.map(r => r.val), [[true]]);
      assert.equal(aCalls, 1);
      assert.equal(bCalls, 1);
      helper.disable();
      helper = null;
    }

    // 6. Two concurrent activations for the same window both succeed.
    {
      timers.clear();
      globalThis.helperClock = 50;
      main.overview.visible = false;
      helper = new Extension();
      helper.enable();
      const target = {
        get_stable_sequence: () => 52,
        activate() {
          globalThis.global.display.focus_window = target;
        },
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      const inv1 = makeInvocation();
      const inv2 = makeInvocation();
      helper.ActivateAsync([52], inv1);
      helper.ActivateAsync([52], inv2);
      const [[, timer1], [, timer2]] = activationTimers();
      globalThis.helperClock = 50.1;
      assert.equal(timer1.cb(), false);
      assert.equal(timer2.cb(), false);
      assert.deepEqual(inv1.replies.map(r => r.val), [[true]]);
      assert.deepEqual(inv2.replies.map(r => r.val), [[true]]);
      helper.disable();
      helper = null;
    }

    // 7. Target disappearing before settle replies [false] cleanly.
    {
      timers.clear();
      globalThis.helperClock = 60;
      main.overview.visible = false;
      helper = new Extension();
      helper.enable();
      const target = {
        get_stable_sequence: () => 53,
        activate() {
          globalThis.global.display.focus_window = target;
        },
      };
      let actors = [{ meta_window: target, visible: true }];
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => actors,
        display: { focus_window: null },
      };
      const inv = makeInvocation();
      helper.ActivateAsync([53], inv);
      const [[, timer]] = activationTimers();
      actors = [];
      globalThis.helperClock = 60.1;
      assert.equal(timer.cb(), false);
      assert.deepEqual(inv.replies.map(r => r.val), [[false]]);
      assert.equal(helper._pendingActivations.size, 0);
      helper.disable();
      helper = null;
    }

    // 8. disable() removes all pending timers and settles every invocation with a cancellation error.
    {
      timers.clear();
      removedTimers.length = 0;
      globalThis.helperClock = 70;
      main.overview.visible = false;
      helper = new Extension();
      helper.enable();
      const target = {
        get_stable_sequence: () => 54,
        activate() {},
      };
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => [{ meta_window: target, visible: true }],
        display: { focus_window: null },
      };
      const inv1 = makeInvocation();
      inv1.return_dbus_error = (name, msg) => {
        inv1.errors.push([name, msg]);
        throw new Error('first invocation already closed');
      };
      const inv2 = makeInvocation();
      helper.ActivateAsync([54], inv1);
      helper.ActivateAsync([54], inv2);
      const [[id1, timer1], [id2, timer2]] = activationTimers();

      helper.disable();
      helper = null;
      assert.ok(removedTimers.includes(id1));
      assert.ok(removedTimers.includes(id2));
      assert.deepEqual(inv1.errors, [['org.cua.WinRects.Cancelled', 'Extension disabled']]);
      assert.deepEqual(inv2.errors, [['org.cua.WinRects.Cancelled', 'Extension disabled']]);
      assert.equal(inv1.replies.length, 0);
      assert.equal(inv2.replies.length, 0);

      // Late callbacks firing post-disable do not reply again.
      assert.equal(timer1.cb(), false);
      assert.equal(timer2.cb(), false);
      assert.equal(inv1.replies.length, 0);
      assert.equal(inv2.replies.length, 0);
    }

    // 9. Exceptions in activate() or the timer callback settle [false] instead of hanging D-Bus.
    {
      timers.clear();
      globalThis.helperClock = 80;
      main.overview.visible = false;
      helper = new Extension();
      helper.enable();
      const badTarget = {
        get_stable_sequence: () => 55,
        activate() { throw new Error('window destroyed'); },
      };
      const okTarget = {
        get_stable_sequence: () => 56,
        activate() {},
      };
      let throwInActors = false;
      globalThis.global = {
        get_current_time: () => 1234,
        get_window_actors: () => {
          if (throwInActors) throw new Error('compositor actor destroyed');
          return [
            { meta_window: badTarget, visible: true },
            { meta_window: okTarget, visible: true },
          ];
        },
        display: { focus_window: null },
      };
      const invBad = makeInvocation();
      helper.ActivateAsync([55], invBad);
      assert.deepEqual(invBad.replies.map(r => r.val), [[false]]);
      assert.equal(helper._pendingActivations.size, 0);

      const invCb = makeInvocation();
      helper.ActivateAsync([56], invCb);
      const [[, timer]] = activationTimers();
      throwInActors = true;
      globalThis.helperClock = 80.1;
      assert.equal(timer.cb(), false);
      assert.deepEqual(invCb.replies.map(r => r.val), [[false]]);
      assert.equal(helper._pendingActivations.size, 0);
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
    glib.get_monotonic_time = saved.get_monotonic_time;
    glib.timeout_add = saved.timeout_add;
    glib.source_remove = saved.source_remove;
    main.overview.visible = saved.overviewVisible;
    main.overview.hide = saved.overviewHide;
    globalThis.global = saved.nodeGlobal;
    globalThis.shellVersion = saved.shellVersion;
    if (saved.hasHelperClock) globalThis.helperClock = saved.helperClock;
    else delete globalThis.helperClock;
  }
}
