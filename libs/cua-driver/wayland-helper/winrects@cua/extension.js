import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import St from 'gi://St';
import Clutter from 'gi://Clutter';
import Cogl from 'gi://Cogl';
import Meta from 'gi://Meta';
import Cairo from 'cairo';
import * as Config from 'resource:///org/gnome/shell/misc/config.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import { getKeyboardManager } from 'resource:///org/gnome/shell/misc/keyboardManager.js';
import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';

Gio._promisify(Shell.Screenshot.prototype, 'screenshot');
Gio._promisify(Shell.Screenshot, 'composite_to_stream');

const IFACE = `<node><interface name="org.cua.WinRects">
<method name="GetVersion"><arg type="u" direction="out" name="version"/></method>
<method name="GetRects"><arg type="s" direction="out" name="json"/></method>
<method name="GetKeyboard"><arg type="s" direction="out" name="json"/></method>
<method name="Capture"><arg type="s" direction="out" name="png_base64"/></method>
<method name="CaptureWindow"><arg type="u" direction="in" name="id"/><arg type="u" direction="in" name="pid"/><arg type="s" direction="out" name="png_base64"/></method>
<method name="CaptureWindowPreview"><arg type="u" direction="in" name="id"/><arg type="u" direction="in" name="pid"/><arg type="u" direction="in" name="max_dimension"/><arg type="s" direction="out" name="png_base64"/><arg type="u" direction="out" name="width"/><arg type="u" direction="out" name="height"/></method>
<method name="Activate"><arg type="u" direction="in" name="id"/><arg type="b" direction="out" name="activated"/></method>
<method name="Move"><arg type="u" direction="in" name="id"/><arg type="i" direction="in" name="x"/><arg type="i" direction="in" name="y"/><arg type="b" direction="out" name="moved"/></method>
<method name="MoveResize"><arg type="u" direction="in" name="id"/><arg type="u" direction="in" name="pid"/><arg type="i" direction="in" name="x"/><arg type="i" direction="in" name="y"/><arg type="i" direction="in" name="width"/><arg type="i" direction="in" name="height"/><arg type="s" direction="out" name="json"/></method>
<method name="MoveCursor"><arg type="i" direction="in" name="x"/><arg type="i" direction="in" name="y"/></method>
<method name="ClickPulse"><arg type="i" direction="in" name="x"/><arg type="i" direction="in" name="y"/></method>
<method name="SetCursorColor"><arg type="s" direction="in" name="fill_color"/></method>
<method name="SetCursorState"><arg type="s" direction="in" name="action"/><arg type="s" direction="in" name="delivery"/><arg type="s" direction="in" name="target"/><arg type="b" direction="in" name="active"/></method>
<method name="SetCursorLook"><arg type="s" direction="in" name="look_json"/></method>
<method name="PlayCursorPath"><arg type="s" direction="in" name="track_json"/></method>
<method name="SetSessionLabel"><arg type="s" direction="in" name="label"/></method>
<method name="HideCursor"></method>
</interface></node>`;

// Windows an app shows on top of one of its own: open menus, combo lists and
// tooltips. Mutter lists them next to the app's real windows.
const POPUP_TYPES = new Set([
  Meta.WindowType.DROPDOWN_MENU,
  Meta.WindowType.POPUP_MENU,
  Meta.WindowType.TOOLTIP,
  Meta.WindowType.COMBO,
]);

// Modifiers that change what a key press types while held or latched. The
// Caps Lock and Num Lock masks are reported on their own.
const HELD_MODIFIERS = Clutter.ModifierType.SHIFT_MASK | Clutter.ModifierType.CONTROL_MASK |
  Clutter.ModifierType.MOD1_MASK | Clutter.ModifierType.MOD3_MASK |
  Clutter.ModifierType.MOD4_MASK | Clutter.ModifierType.MOD5_MASK;

// GNOME cannot host the Rust renderer directly, so this Shell actor mirrors
// the embedded cua.default vector theme and semantic state vocabulary.
const CANVAS_SIZE = 128;
const DISPLAY_SIZE = 42;
const ACTOR_SIZE = 112;
const ACTOR_CENTER = ACTOR_SIZE / 2;
const SCALE = DISPLAY_SIZE / CANVAS_SIZE;
const GLOW_SURFACE_SCALE = 3;
const GLOW_PADDING = 24;
const BADGE_Y_OFFSET = 29;
const BADGE_HOLD_SECONDS = 2.0;
const BADGE_FADE_SECONDS = 0.4;
const BADGE_CHIP_SIZE = 18;
const ACTIONS = new Set([
  'idle',
  'observe',
  'click',
  'drag',
  'scroll',
  'text',
  'key',
  'navigate',
  'app',
  'transfer',
  'record',
  'system',
]);
const ONE_SHOT_ACTIONS = new Set(['click', 'key', 'navigate', 'app', 'system']);
const ACTION_DURATIONS = {
  idle: 4.0,
  click: 0.67,
  observe: 1.6,
  drag: 1.6,
  scroll: 1.6,
  text: 1.6,
  key: 1.6,
  navigate: 1.6,
  app: 1.6,
  transfer: 1.6,
  record: 1.6,
  system: 1.6,
};

// cua-driver plans every move with the shared planner and sends it as poses
// (PlayCursorPath), with the resting float and halo it paints with
// (SetCursorLook). The helper only plays them back and carries the float on at
// rest from the clock each track ends on; it plans nothing.
const TIP_X = 55;
const TIP_Y = 30;
const MAX_POSE_JSON = 256 * 1024;
const MAX_PATH_SAMPLES = 2000;
const PATH_FRAME_MS = 16;

function finiteWithin(value, limit) {
  return typeof value === 'number' && Number.isFinite(value) && Math.abs(value) <= limit;
}

function parseJsonObject(json) {
  if (typeof json !== 'string' || json.length === 0 || json.length > MAX_POSE_JSON) return null;
  try {
    const value = JSON.parse(json);
    return value && typeof value === 'object' && !Array.isArray(value) ? value : null;
  } catch (_error) {
    return null;
  }
}

function parseFloatLook(value) {
  if (value === null || value === undefined) return null;
  const f = value;
  const ok =
    finiteWithin(f?.secs, 60) && f.secs >= 0.1 &&
    finiteWithin(f.sway, 50) && f.sway >= 0 &&
    finiteWithin(f.bob, 50) && f.bob >= 0 &&
    finiteWithin(f.lift, 50) && f.lift >= 0 &&
    finiteWithin(f.tilt, 1) && f.tilt >= 0 &&
    finiteWithin(f.hold, 60) && f.hold >= 0 &&
    finiteWithin(f.ease_in, 60) && f.ease_in > 0 &&
    finiteWithin(f.ease_out, 60) && f.ease_out > 0;
  if (!ok) return undefined;
  return {
    secs: f.secs,
    sway: f.sway,
    bob: f.bob,
    lift: f.lift,
    tilt: f.tilt,
    hold: f.hold,
    easeIn: f.ease_in,
    easeOut: f.ease_out,
  };
}

function parseCursorLook(json) {
  const look = parseJsonObject(json);
  if (!look) return null;
  const float = parseFloatLook(look.float);
  if (float === undefined) return null;
  let halo = null;
  if (look.halo !== null && look.halo !== undefined) {
    const h = look.halo;
    const rgb = typeof h?.rgb === 'string' ? /^#([0-9a-fA-F]{6})$/.exec(h.rgb) : null;
    const stops = Array.isArray(h?.stops) ? h.stops : [];
    const body = Array.isArray(h?.body) ? h.body : [];
    if (
      !rgb ||
      !finiteWithin(h.radius, 200) ||
      h.radius <= 0 ||
      !finiteWithin(h.peak, 1) ||
      h.peak < 0 ||
      stops.length < 1 ||
      stops.length > 8 ||
      !stops.every(
        (stop) =>
          Array.isArray(stop) &&
          stop.length === 2 &&
          stop.every((part) => finiteWithin(part, 1) && part >= 0)
      ) ||
      body.length !== 2 ||
      !body.every((part) => finiteWithin(part, 200))
    )
      return null;
    const value = Number.parseInt(rgb[1], 16);
    halo = {
      rgb: [(value >> 16) & 0xff, (value >> 8) & 0xff, value & 0xff],
      radius: h.radius,
      peak: h.peak,
      stops: stops.map(([offset, share]) => [offset, share]),
      body: [body[0], body[1]],
    };
  }
  return { float, halo };
}

function parseCursorPath(json) {
  const track = parseJsonObject(json);
  if (!track || !Array.isArray(track.samples)) return null;
  const samples = track.samples;
  if (samples.length < 1 || samples.length > MAX_PATH_SAMPLES) return null;
  let previous = 0;
  for (const sample of samples) {
    if (!Array.isArray(sample) || sample.length !== 6) return null;
    const [t, x, y, dx, dy, rotation] = sample;
    if (!finiteWithin(t, 30) || t < previous) return null;
    if (!finiteWithin(x, 100000) || !finiteWithin(y, 100000)) return null;
    if (!finiteWithin(dx, 100) || !finiteWithin(dy, 100) || !finiteWithin(rotation, 8)) return null;
    previous = t;
  }
  const arrival = track.arrival;
  if (arrival !== null && arrival !== undefined && (!finiteWithin(arrival, 30) || arrival < 0))
    return null;
  // The float clock at the last sample: [phase, hold, from].
  const rest = track.rest;
  if (
    !Array.isArray(rest) ||
    rest.length !== 3 ||
    !finiteWithin(rest[0], 1e7) ||
    !finiteWithin(rest[1], 3600) ||
    rest[1] < 0 ||
    !finiteWithin(rest[2], 1) ||
    rest[2] < 0
  )
    return null;
  return {
    samples,
    arrival: arrival ?? null,
    rest: { phase: rest[0], hold: rest[1], from: rest[2] },
  };
}

// Linear interpolation between the planner's samples, clamped to the ends.
function samplePath(samples, t) {
  if (t <= samples[0][0]) return samples[0];
  const last = samples[samples.length - 1];
  if (t >= last[0]) return last;
  let lo = 0;
  let hi = samples.length - 1;
  while (hi - lo > 1) {
    const mid = (lo + hi) >> 1;
    if (samples[mid][0] <= t) lo = mid;
    else hi = mid;
  }
  const a = samples[lo];
  const b = samples[hi];
  const f = b[0] > a[0] ? (t - a[0]) / (b[0] - a[0]) : 1;
  return a.map((value, index) => value + (b[index] - value) * f);
}

function smoothstep(x) {
  const t = Math.min(1, Math.max(0, x));
  return t * t * (3 - 2 * t);
}

// cursor_pose::rest_amplitude: `from` eases out to 0, holds at 0 for the
// click, drop or typing that follows, then eases back in to 1.
function restAmplitude(float, hold, from) {
  const out = Math.min(1, Math.max(0, from)) * (1 - smoothstep(hold / float.easeOut));
  const back = smoothstep((hold - float.hold) / float.easeIn);
  return Math.max(out, back);
}

const STILL = Object.freeze({ dx: 0, dy: 0, rotation: 0 });

// cursor_pose::float_at at the rest amplitude: the 4 s sway, bob and tilt,
// `now - rest.at` seconds on from the clock `rest` (phase, hold, from). The
// phase never restarts.
function restingFloat(look, rest, now) {
  const float = look?.float;
  if (!float || !rest) return STILL;
  const elapsed = Math.max(0, now - rest.at);
  const amp = restAmplitude(float, rest.hold + elapsed, rest.from);
  if (amp <= 0) return STILL;
  const angle = (((rest.phase + elapsed) % float.secs) / float.secs) * 2 * Math.PI;
  return {
    dx: amp * float.sway * Math.sin(angle),
    dy: amp * (float.bob * Math.cos(angle) - float.lift),
    rotation: amp * float.tilt * Math.cos(angle),
  };
}

// The halo of cursor_pose::paint_halo, centred on the arrow body, in canvas
// units with the tip at (TIP_X, TIP_Y).
function drawCursorHalo(cr, halo, rotation) {
  const sin = Math.sin(rotation);
  const cos = Math.cos(rotation);
  const bx = halo.body[0] / SCALE;
  const by = halo.body[1] / SCALE;
  const cx = TIP_X + bx * cos - by * sin;
  const cy = TIP_Y + bx * sin + by * cos;
  const radius = halo.radius / SCALE;
  const gradient = new Cairo.RadialGradient(cx, cy, 0, cx, cy, radius);
  for (const [offset, share] of halo.stops)
    gradient.addColorStopRGBA(
      offset,
      halo.rgb[0] / 255,
      halo.rgb[1] / 255,
      halo.rgb[2] / 255,
      halo.peak * share
    );
  cr.save();
  cr.setSource(gradient);
  cr.arc(cx, cy, radius, 0, 2 * Math.PI);
  cr.fill();
  cr.restore();
}

function nowSeconds() {
  return GLib.get_monotonic_time() / 1_000_000;
}

function mixChannel(base, accent, weight) {
  return Math.round(base * (1 - weight) + accent * weight);
}

function badgeStyle(fillColor) {
  const start = fillColor.map((channel, index) => mixChannel([94, 151, 178][index], channel, 0.66));
  const end = fillColor.map((channel, index) => mixChannel([13, 27, 38][index], channel, 0.26));
  // The rim carries session identity now that the orb is gone, matching
  // paint_session_badge in the Rust renderer.
  const rim = fillColor.map((channel) => mixChannel(255, channel, 0.55));
  return [
    'spacing: 7px',
    'padding: 6px 10px',
    `background-gradient-start: rgba(${start[0]}, ${start[1]}, ${start[2]}, 0.93)`,
    `background-gradient-end: rgba(${end[0]}, ${end[1]}, ${end[2]}, 0.96)`,
    'background-gradient-direction: horizontal',
    `border: 1px solid rgba(${rim[0]}, ${rim[1]}, ${rim[2]}, 0.75)`,
    'border-radius: 14px',
    'box-shadow: 0 2px 9px rgba(0, 0, 0, 0.30)',
  ].join(';');
}

function easeInOut(value) {
  const t = Math.max(0, Math.min(1, value));
  return t * t * (3 - 2 * t);
}

function triangleWave(value) {
  const t = ((value % 1) + 1) % 1;
  return t < 0.5 ? t * 2 : (1 - t) * 2;
}

function setInk(cr, alpha = 1) {
  cr.setSourceRGBA(1, 1, 1, alpha);
}

function setPaper(cr, alpha = 1) {
  cr.setSourceRGBA(1, 1, 1, alpha);
}

function setFill(cr, color, alpha = 1) {
  cr.setSourceRGBA(color[0] / 255, color[1] / 255, color[2] / 255, alpha);
}

function glowPath(cr, width, alpha, glowColor) {
  if (!glowColor) return;
  const layers = 12;
  const outerExpansion = 13;
  const innerExpansion = 2.5;
  const maxOpacity = 0.17;
  let accumulatedOpacity = 0;
  for (let layer = 0; layer < layers; layer++) {
    const progress = (layer + 1) / layers;
    const expansion = outerExpansion + (innerExpansion - outerExpansion) * progress;
    const targetOpacity = maxOpacity * Math.max(0, Math.min(1, alpha)) * Math.pow(progress, 1.6);
    const layerOpacity =
      (targetOpacity - accumulatedOpacity) / Math.max(0.001, 1 - accumulatedOpacity);
    accumulatedOpacity = targetOpacity;
    cr.setLineWidth(width + expansion);
    cr.setLineCap(Cairo.LineCap.ROUND);
    cr.setLineJoin(Cairo.LineJoin.ROUND);
    setFill(cr, glowColor, layerOpacity);
    cr.strokePreserve();
  }
}

function strokePath(cr, width, alpha = 1, glowColor = null) {
  glowPath(cr, width, alpha, glowColor);
  cr.setLineWidth(glowColor ? width + 1.5 : width);
  cr.setLineCap(Cairo.LineCap.ROUND);
  cr.setLineJoin(Cairo.LineJoin.ROUND);
  setInk(cr, alpha);
  if (!glowColor) {
    cr.stroke();
    return;
  }
  cr.strokePreserve();
  cr.setLineWidth(Math.max(1.5, width - 1));
  setFill(cr, glowColor, alpha);
  cr.stroke();
}

function fillPath(cr, glowWidth, alpha = 1, glowColor = null) {
  glowPath(cr, glowWidth, alpha, glowColor);
  cr.setLineWidth(3);
  cr.setLineCap(Cairo.LineCap.ROUND);
  cr.setLineJoin(Cairo.LineJoin.ROUND);
  setInk(cr, alpha);
  cr.strokePreserve();
  setFill(cr, glowColor, alpha);
  cr.fill();
}

function linePath(cr, points, width = 4, alpha = 1, glowColor = null) {
  if (points.length === 0) return;
  cr.moveTo(points[0][0], points[0][1]);
  for (let i = 1; i < points.length; i++) cr.lineTo(points[i][0], points[i][1]);
  strokePath(cr, width, alpha, glowColor);
}

function roundedRect(cr, x, y, width, height, radius) {
  const r = Math.max(0, Math.min(radius, width / 2, height / 2));
  const k = 0.5522848;
  cr.moveTo(x + r, y);
  cr.lineTo(x + width - r, y);
  cr.curveTo(x + width - r + r * k, y, x + width, y + r - r * k, x + width, y + r);
  cr.lineTo(x + width, y + height - r);
  cr.curveTo(
    x + width,
    y + height - r + r * k,
    x + width - r + r * k,
    y + height,
    x + width - r,
    y + height
  );
  cr.lineTo(x + r, y + height);
  cr.curveTo(x + r - r * k, y + height, x, y + height - r + r * k, x, y + height - r);
  cr.lineTo(x, y + r);
  cr.curveTo(x, y + r - r * k, x + r - r * k, y, x + r, y);
  cr.closePath();
}

// Upright like the system pointer, matching cua.default: the dart outline is
// turned 20 degrees clockwise about the hotspot (55, 30) so its left edge
// stands vertical.
const UPRIGHT_RADIANS = (20 * Math.PI) / 180;

function traceCursorBody(cr) {
  cr.save();
  cr.translate(55, 30);
  cr.rotate(UPRIGHT_RADIANS);
  cr.translate(-55, -30);
  cr.moveTo(55, 30);
  cr.curveTo(48, 28, 42, 33, 43, 41);
  cr.lineTo(64, 98);
  cr.curveTo(67, 106, 73, 106, 77, 99);
  cr.lineTo(86, 79);
  cr.curveTo(88, 75, 91, 72, 95, 70);
  cr.lineTo(108, 63);
  cr.curveTo(115, 59, 114, 53, 107, 50);
  cr.closePath();
  cr.restore();
}

function drawCursorGlowShape(cr, fillColor) {
  const layers = 36;
  const outerWidth = 44;
  const innerWidth = 7;
  const maxOpacity = 0.34;
  let accumulatedOpacity = 0;

  for (let layer = 0; layer < layers; layer++) {
    const progress = (layer + 1) / layers;
    const width = outerWidth + (innerWidth - outerWidth) * progress;
    const targetOpacity = maxOpacity * Math.pow(progress, 1.65);
    const layerOpacity =
      (targetOpacity - accumulatedOpacity) / Math.max(0.001, 1 - accumulatedOpacity);
    accumulatedOpacity = targetOpacity;
    if (layerOpacity <= 0) continue;

    traceCursorBody(cr);
    cr.setLineWidth(width);
    cr.setLineCap(Cairo.LineCap.ROUND);
    cr.setLineJoin(Cairo.LineJoin.ROUND);
    setFill(cr, fillColor, layerOpacity);
    cr.stroke();
  }
}

function createGlowSurface(fillColor) {
  const surface = new Cairo.ImageSurface(
    Cairo.Format.ARGB32,
    (CANVAS_SIZE + GLOW_PADDING * 2) * GLOW_SURFACE_SCALE,
    (CANVAS_SIZE + GLOW_PADDING * 2) * GLOW_SURFACE_SCALE
  );
  const cr = new Cairo.Context(surface);
  cr.scale(GLOW_SURFACE_SCALE, GLOW_SURFACE_SCALE);
  cr.translate(GLOW_PADDING, GLOW_PADDING);
  drawCursorGlowShape(cr, fillColor);
  cr.$dispose();
  return surface;
}

function cursorBodyMotion(progress, action) {
  let dx = 0;
  let dy = 0;
  let rotation = 0;
  let scale = 1;

  if (action === 'click') {
    if (progress < 0.35) scale = 1 - easeInOut(progress / 0.35) * 0.07;
    else if (progress < 0.6) scale = 0.93 + easeInOut((progress - 0.35) / 0.25) * 0.1;
    else scale = 1.03 - easeInOut((progress - 0.6) / 0.4) * 0.03;
  } else if (action === 'drag') {
    const held = easeInOut(triangleWave(progress));
    dx = held * 7;
    dy = held * 3;
  }

  return { dx, dy, rotation, scale };
}

// About the tip, like the Rust renderer's click squish, so a press never
// moves the point the arrow clicks.
function applyCursorBodyMotion(cr, motion) {
  cr.translate(TIP_X + motion.dx, TIP_Y + motion.dy);
  cr.rotate(motion.rotation);
  cr.scale(motion.scale, motion.scale);
  cr.translate(-TIP_X, -TIP_Y);
}

function drawCursorGlow(cr, progress, action, glowSurface) {
  const motion = cursorBodyMotion(progress, action);
  cr.save();
  applyCursorBodyMotion(cr, motion);
  cr.translate(-GLOW_PADDING, -GLOW_PADDING);
  cr.scale(1 / GLOW_SURFACE_SCALE, 1 / GLOW_SURFACE_SCALE);
  cr.setSourceSurface(glowSurface, 0, 0);
  cr.paint();
  cr.restore();
}

function drawCursorBody(cr, progress, action, fillColor) {
  const motion = cursorBodyMotion(progress, action);
  cr.save();
  applyCursorBodyMotion(cr, motion);
  traceCursorBody(cr);
  setFill(cr, fillColor);
  cr.fillPreserve();
  cr.setLineWidth(5);
  cr.setLineCap(Cairo.LineCap.ROUND);
  cr.setLineJoin(Cairo.LineJoin.ROUND);
  setPaper(cr);
  cr.stroke();
  cr.restore();
}

function drawBadgeChip(cr, glyph, filled, fillColor) {
  roundedRect(cr, 0.5, 0.5, 17, 17, 5);
  if (filled) {
    cr.setSourceRGBA(fillColor[0] / 255, fillColor[1] / 255, fillColor[2] / 255, 0.86);
    cr.fillPreserve();
  } else {
    cr.setSourceRGBA(1, 1, 1, 0.09);
    cr.fillPreserve();
  }
  cr.setSourceRGBA(1, 1, 1, filled ? 0.72 : 0.42);
  cr.setLineWidth(1);
  cr.stroke();
  cr.setSourceRGBA(1, 1, 1, 0.95);
  cr.setLineWidth(1.35);
  cr.setLineCap(Cairo.LineCap.ROUND);
  cr.setLineJoin(Cairo.LineJoin.ROUND);

  const stroke = () => cr.stroke();
  const line = (points) => {
    cr.moveTo(points[0][0], points[0][1]);
    for (const [x, y] of points.slice(1)) cr.lineTo(x, y);
    stroke();
  };
  switch (glyph) {
    case 'background':
      roundedRect(cr, 4, 4, 7, 7, 1.8);
      stroke();
      roundedRect(cr, 6.4, 6.4, 7, 7, 1.8);
      stroke();
      break;
    case 'foreground':
      roundedRect(cr, 4, 5, 10, 9, 1.8);
      stroke();
      line([
        [5, 7.6],
        [13, 7.6],
      ]);
      break;
    case 'ax':
      line([
        [9, 5],
        [9, 9],
        [5, 13],
      ]);
      line([
        [9, 9],
        [13, 13],
      ]);
      for (const [x, y] of [
        [9, 5],
        [5, 13],
        [13, 13],
      ]) {
        cr.arc(x, y, 1.35, 0, Math.PI * 2);
        cr.fill();
      }
      break;
    case 'pixel':
      line([
        [4, 7],
        [4, 4],
        [7, 4],
      ]);
      line([
        [11, 4],
        [14, 4],
        [14, 7],
      ]);
      line([
        [14, 11],
        [14, 14],
        [11, 14],
      ]);
      line([
        [7, 14],
        [4, 14],
        [4, 11],
      ]);
      break;
    case 'browser':
      cr.arc(9, 9, 5, 0, Math.PI * 2);
      stroke();
      line([
        [4, 9],
        [14, 9],
      ]);
      line([
        [9, 4],
        [7, 9],
        [9, 14],
        [11, 9],
        [9, 4],
      ]);
      break;
    case 'desktop':
      roundedRect(cr, 4, 4, 10, 7.6, 1.3);
      stroke();
      line([
        [9, 11.6],
        [9, 14],
        [6, 14],
        [12, 14],
      ]);
      break;
    default:
      break;
  }
}

export default class WinRectsExtension extends Extension {
  enable() {
    this._captureClones = new Map();
    if (Number.parseInt(Config.PACKAGE_VERSION, 10) >= 50)
      throw new Error('winrects@cua is unsupported on GNOME Shell 50 or newer for session safety');
    this._impl = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
    this._impl.export(Gio.DBus.session, '/org/cua/WinRects');
    this._nameId = Gio.bus_own_name(
      Gio.BusType.SESSION,
      'org.cua.WinRects',
      Gio.BusNameOwnerFlags.REPLACE,
      null,
      null,
      null
    );
    this._action = 'idle';
    // Whether cua-driver asked for the current action's cue.
    this._cueRequested = false;
    this._delivery = '';
    this._target = '';
    this._actionStarted = nowSeconds();
    this._endingAt = null;
    this._fillColor = [94, 192, 232];
    this._fillColorCss = '#5ec0e8';
    this._glowSurface = createGlowSurface(this._fillColor);
    // Null until cua-driver sends a look: an older driver keeps the glow.
    this._look = null;
    this._path = null;
    this._pathFrameId = 0;
    // The float clock at `at`: a fresh cursor floats fully.
    this._rest = { at: nowSeconds(), phase: 0, hold: 3600, from: 0 };
    this._cursor = new St.DrawingArea({
      width: ACTOR_SIZE,
      height: ACTOR_SIZE,
      visible: false,
      reactive: false,
      can_focus: false,
    });
    this._cursor.connect('repaint', (area) => {
      const cr = area.get_context();
      const duration = ACTION_DURATIONS[this._action] ?? 1.6;
      const elapsed = nowSeconds() - this._actionStarted;
      const progress = (elapsed % duration) / duration;
      const pose = this._pose(nowSeconds());
      cr.save();
      // The actor is placed with its centre on the cursor point (see
      // _placeCursor), so the tip, not the canvas centre, goes there. Mapping
      // the canvas centre drew the tip (55, 30) about 3 px left of and 11 px
      // above the click point.
      cr.translate(ACTOR_CENTER, ACTOR_CENTER);
      cr.scale(SCALE, SCALE);
      cr.translate(-TIP_X, -TIP_Y);
      // The float moves the whole cursor; the rotation (heading plus the
      // float tilt) turns it about its tip.
      cr.translate(pose.dx / SCALE, pose.dy / SCALE);
      if (!this._look) drawCursorGlow(cr, progress, this._action, this._glowSurface);
      else if (this._look.halo) drawCursorHalo(cr, this._look.halo, pose.rotation);
      cr.translate(TIP_X, TIP_Y);
      cr.rotate(pose.rotation);
      cr.translate(-TIP_X, -TIP_Y);
      // The cursor draws no action marks: every action is the plain arrow.
      drawCursorBody(cr, progress, this._action, this._fillColor);
      cr.restore();
      cr.$dispose();
    });
    this._cursor.set_pivot_point(0.5, 0.5);
    Main.layoutManager.addTopChrome(this._cursor);
    this._badgeLabel = new St.Label({
      text: '',
      visible: false,
      y_align: Clutter.ActorAlign.CENTER,
      style: 'font-size: 11px; font-weight: 600; color: white;',
    });
    this._deliveryChip = new St.DrawingArea({
      width: BADGE_CHIP_SIZE,
      height: BADGE_CHIP_SIZE,
      visible: false,
    });
    this._deliveryChip.connect('repaint', (area) => {
      const cr = area.get_context();
      drawBadgeChip(cr, this._delivery, true, this._fillColor);
      cr.$dispose();
    });
    this._targetChip = new St.DrawingArea({
      width: BADGE_CHIP_SIZE,
      height: BADGE_CHIP_SIZE,
      visible: false,
    });
    this._targetChip.connect('repaint', (area) => {
      const cr = area.get_context();
      drawBadgeChip(cr, this._target, false, this._fillColor);
      cr.$dispose();
    });
    this._badge = new St.BoxLayout({
      visible: false,
      reactive: false,
      can_focus: false,
      style: badgeStyle(this._fillColor),
    });
    this._badge.add_child(this._badgeLabel);
    this._badge.add_child(this._deliveryChip);
    this._badge.add_child(this._targetChip);
    Main.layoutManager.addTopChrome(this._badge);
    this._cursorX = null;
    this._cursorY = null;
    this._badgeRevealedAt = null;
    this._modifierFadeAt = null;
    this._frameId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 33, () => {
      if (!this._cursor) return GLib.SOURCE_REMOVE;
      const now = nowSeconds();
      if (this._endingAt !== null && now >= this._endingAt) this._setCursorState('idle', '', '');
      if (
        ONE_SHOT_ACTIONS.has(this._action) &&
        now - this._actionStarted >= ACTION_DURATIONS[this._action]
      )
        this._setCursorState('idle', '', '');
      if (this._cursor.visible) this._cursor.queue_repaint();
      let labelAlpha = this._badgeRevealedAt === null ? 0 : 1;
      if (this._badgeRevealedAt !== null) {
        const badgeElapsed = now - this._badgeRevealedAt;
        if (
          badgeElapsed > BADGE_HOLD_SECONDS &&
          badgeElapsed < BADGE_HOLD_SECONDS + BADGE_FADE_SECONDS
        ) {
          const fade = (badgeElapsed - BADGE_HOLD_SECONDS) / BADGE_FADE_SECONDS;
          labelAlpha = 1 - easeInOut(fade);
        } else if (badgeElapsed >= BADGE_HOLD_SECONDS + BADGE_FADE_SECONDS) {
          labelAlpha = 0;
          this._badgeRevealedAt = null;
        }
      }
      let chipAlpha = this._delivery || this._target ? 1 : 0;
      if (this._modifierFadeAt !== null) {
        const fade = (now - this._modifierFadeAt) / BADGE_FADE_SECONDS;
        chipAlpha = 1 - easeInOut(fade);
        if (fade >= 1) {
          chipAlpha = 0;
          this._modifierFadeAt = null;
          this._delivery = '';
          this._target = '';
          this._updateModifierChips();
        }
      }
      if (this._badgeLabel) {
        this._badgeLabel.opacity = Math.round(255 * labelAlpha);
        if (labelAlpha <= 0.001 && this._badgeLabel.visible) {
          this._badgeLabel.hide();
          if (this._cursorX !== null && this._cursorY !== null)
            this._positionBadge(this._cursorX, this._cursorY, 0);
        }
      }
      if (this._deliveryChip) this._deliveryChip.opacity = Math.round(255 * chipAlpha);
      if (this._targetChip) this._targetChip.opacity = Math.round(255 * chipAlpha);
      if (this._badge) {
        if (labelAlpha > 0.001 || chipAlpha > 0.001) {
          this._badge.opacity = 255;
          this._badge.show();
        } else {
          this._badge.hide();
        }
      }
      return GLib.SOURCE_CONTINUE;
    });
  }
  disable() {
    for (const cancel of this._pendingMoveResizes ?? []) cancel();
    for (const entry of this._captureClones.values()) {
      GLib.source_remove(entry.timeout);
      entry.clone.destroy();
    }
    this._captureClones.clear();
    if (this._frameId) {
      GLib.source_remove(this._frameId);
      this._frameId = 0;
    }
    this._stopPath();
    if (this._cursor) {
      this._cursor.destroy();
      this._cursor = null;
    }
    if (this._badge) {
      this._badge.destroy();
      this._badge = null;
    }
    this._badgeLabel = null;
    this._deliveryChip = null;
    this._targetChip = null;
    if (this._glowSurface) {
      this._glowSurface.finish();
      this._glowSurface = null;
    }
    if (this._impl) {
      this._impl.unexport();
      this._impl = null;
    }
    if (this._nameId) {
      Gio.bus_unown_name(this._nameId);
      this._nameId = 0;
    }
  }
  GetVersion() {
    return 15;
  }
  GetRects() {
    const actors = global.get_window_actors();
    const actorByWindow = new Map();
    for (const actor of actors) {
      if (actor.meta_window) actorByWindow.set(actor.meta_window, actor);
    }
    const windows = global.display.sort_windows_by_stacking([...actorByWindow.keys()]);
    const focusedWindow = global.display.focus_window;
    const out = [];
    for (let stacking = 0; stacking < windows.length; stacking++) {
      const w = windows[stacking];
      const actor = actorByWindow.get(w);
      const r = w.get_frame_rect();
      let buffer = r;
      try {
        buffer = w.get_buffer_rect();
      } catch (_error) {
        // Older Shell releases may not expose the buffer rectangle.
      }
      const minimized = Boolean(w.minimized);
      out.push({
        id: w.get_stable_sequence(),
        pid: w.get_pid(),
        title: w.get_title() ?? '',
        x: r.x,
        y: r.y,
        w: r.width,
        h: r.height,
        buffer_x: buffer.x,
        buffer_y: buffer.y,
        focused: focusedWindow === w,
        minimized,
        visible: Boolean(actor?.visible) && !minimized,
        stacking,
        popup: POPUP_TYPES.has(w.get_window_type()),
      });
    }
    return JSON.stringify(out);
  }
  // The state a key press goes through. Mutter tells an EIS client none of it.
  GetKeyboard() {
    const manager = getKeyboardManager();
    // An XKB group switch key changes the layout without the Shell knowing.
    const switched = (manager._xkbOptions ?? []).some(option => option.startsWith('grp'));
    const keymap = Clutter.get_default_backend().get_default_seat().get_keymap();
    const [, , modifiers] = global.get_pointer();
    return JSON.stringify({
      layout: switched ? null : manager._current?.groupIndex ?? null,
      caps: keymap.get_caps_lock_state(),
      num: keymap.get_num_lock_state(),
      modifier_held: (modifiers & HELD_MODIFIERS) !== 0,
    });
  }
  CaptureWindowAsync([id, pid], invocation) {
    return this._captureWindow(id, pid, 0, invocation);
  }
  CaptureWindowPreviewAsync([id, pid, maxDimension], invocation) {
    if (maxDimension < 1 || maxDimension > 4096) {
      invocation.return_dbus_error('org.cua.WinRects.InvalidSize', 'Invalid preview size');
      return;
    }
    return this._captureWindow(id, pid, maxDimension, invocation);
  }
  async _captureWindow(id, pid, maxDimension, invocation) {
    let stream;
    try {
      if (Main.sessionMode.isLocked || Main.sessionMode.isGreeter)
        throw new Error('Desktop is unavailable');
      const actor = global.get_window_actors().find(
        candidate => candidate.meta_window?.get_stable_sequence() === id);
      const window = actor?.meta_window;
      if (!window || (pid !== 0 && window.get_pid() !== pid) || window.minimized)
        throw new Error('Target window is unavailable');
      // A mapped clone keeps Mutter from suspending a fully covered source.
      // It paints no pixels and expires when capture requests stop.
      let entry = this._captureClones.get(id);
      if (entry) GLib.source_remove(entry.timeout);
      else {
        const clone = new Clutter.Clone({source: actor, opacity: 0, width: 1, height: 1, reactive: false});
        global.stage.add_child(clone);
        entry = {clone, timeout: 0};
        this._captureClones.set(id, entry);
      }
      entry.timeout = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 4000, () => {
        entry.clone.destroy();
        this._captureClones.delete(id);
        return GLib.SOURCE_REMOVE;
      });
      // Snapshot this actor, never the stage. Covered windows retain their own
      // content; neither activation nor a desktop crop is needed.
      const frame = window.get_frame_rect();
      const buffer = window.get_buffer_rect();
      const scale = actor.get_resource_scale();
      const content = actor.paint_to_content(null);
      const texture = content?.get_texture();
      if (!texture || !Number.isFinite(scale) || scale <= 0)
        throw new Error('Window content is unavailable');
      const x = Math.round((frame.x - buffer.x) * scale);
      const y = Math.round((frame.y - buffer.y) * scale);
      const width = Math.round(frame.width * scale);
      const height = Math.round(frame.height * scale);
      if (x < 0 || y < 0 || width <= 0 || height <= 0 ||
          x + width > texture.get_width() || y + height > texture.get_height())
        throw new Error('Window content does not match its frame');
      stream = Gio.MemoryOutputStream.new_resizable();
      let captureTexture = texture;
      let captureX = x, captureY = y, captureWidth = width, captureHeight = height;
      if (maxDimension > 0 && Math.max(width, height) > maxDimension) {
        const ratio = maxDimension / Math.max(width, height);
        captureWidth = Math.max(1, Math.round(width * ratio));
        captureHeight = Math.max(1, Math.round(height * ratio));
        const context = global.stage.get_context().get_backend().get_cogl_context();
        captureTexture = Cogl.Texture2D.new_with_size(context, captureWidth, captureHeight);
        const framebuffer = Cogl.Offscreen.new_with_texture(captureTexture);
        framebuffer.allocate();
        framebuffer.set_viewport(0, 0, captureWidth, captureHeight);
        framebuffer.orthographic(0, 0, captureWidth, captureHeight, -1, 1);
        const pipeline = Cogl.Pipeline.new(context);
        pipeline.set_layer_texture(0, texture);
        framebuffer.draw_textured_rectangle(pipeline, 0, 0, captureWidth, captureHeight,
          x / texture.get_width(), y / texture.get_height(),
          (x + width) / texture.get_width(), (y + height) / texture.get_height());
        framebuffer.finish();
        captureX = 0;
        captureY = 0;
      }
      await Shell.Screenshot.composite_to_stream(
        captureTexture, captureX, captureY, captureWidth, captureHeight, 1, null, 0, 0, 1, stream);
      stream.close(null);
      if (Main.sessionMode.isLocked || Main.sessionMode.isGreeter)
        throw new Error('Desktop became unavailable');
      if (stream.get_data_size() > 32 * 1024 * 1024)
        throw new Error('Window capture is too large');
      const encoded = GLib.base64_encode(stream.steal_as_bytes().get_data());
      invocation.return_value(maxDimension > 0
        ? new GLib.Variant('(suu)', [encoded, width, height])
        : new GLib.Variant('(s)', [encoded]));
    } catch (error) {
      invocation.return_dbus_error('org.cua.WinRects.CaptureFailed', String(error));
    } finally {
      if (stream && !stream.is_closed()) stream.close(null);
    }
  }
  async CaptureAsync(_params, invocation) {
    try {
      const shooter = new Shell.Screenshot();
      const stream = Gio.MemoryOutputStream.new_resizable();
      const [width, height] = global.display.get_size();
      if (width <= 0 || height <= 0) throw new Error(`Invalid display size ${width}x${height}`);
      // GNOME 50's stage-content capture copies the real cursor sprite
      // after painting the stage. Remote/headless pointer seats can
      // expose a 0x0 sprite, and that copy can crash Shell. The stream
      // API has an explicit include_cursor flag, so keep cursor capture
      // disabled; cua-driver draws its own agent cursor.
      await shooter.screenshot(false, stream);
      stream.close(null);
      const encoded = GLib.base64_encode(stream.steal_as_bytes().get_data());
      invocation.return_value(new GLib.Variant('(s)', [encoded]));
    } catch (error) {
      invocation.return_dbus_error('org.cua.WinRects.CaptureFailed', String(error));
    }
  }
  // One lookup for every window-addressed call: the id is the Shell stable
  // sequence, which survives restacking and title changes, and it is the same
  // id GetRects() and Activate() already use.
  _windowForId(id) {
    return (
      global
        .get_window_actors()
        .map((actor) => actor.meta_window)
        .find((window) => window?.get_stable_sequence() === id) ?? null
    );
  }

  // Mutter ignores a geometry request for a maximized window, so the maximized
  // state is dropped first: "put that window in the corner" has to mean exactly
  // that. Fullscreen is refused instead: silently shrinking a fullscreen app is
  // not what the caller asked for, and the caller can see the refusal.
  _prepareForGeometry(window) {
    if (window.is_fullscreen() || !window.allows_move()) return false;
    // Mutter 49 replaced get_maximized()/unmaximize(flags) with
    // is_maximized()/unmaximize(); GNOME 45-48 only have the older pair.
    if (typeof window.is_maximized === 'function') {
      if (window.is_maximized()) window.unmaximize();
    } else if (window.get_maximized()) {
      window.unmaximize(Meta.MaximizeFlags.BOTH);
    }
    return true;
  }

  ActivateAsync([id], invocation) {
    const target = this._windowForId(id);
    if (!target) {
      invocation.return_value(new GLib.Variant('(b)', [false]));
      return;
    }
    target.activate(global.get_current_time());
    GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
      invocation.return_value(new GLib.Variant('(b)', [global.display.focus_window === target]));
      return GLib.SOURCE_REMOVE;
    });
  }
  Move(id, x, y) {
    const window = this._windowForId(id);
    if (!window || !this._prepareForGeometry(window)) return false;
    window.move_frame(true, x, y);
    return true;
  }
  MoveResizeAsync([id, pid, x, y, width, height], invocation) {
    const reply = payload =>
      invocation.return_value(new GLib.Variant('(s)', [JSON.stringify(payload)]));
    const replyFrame = frame => reply({
      ok: true, id, x: frame.x, y: frame.y, w: frame.width, h: frame.height,
    });
    const refuse = (error, message) => reply({ ok: false, error, message });
    const missing = () => refuse('window_not_found', `Window ${id} is not mapped`);
    let cleanup;
    const fail = error => {
      cleanup?.();
      invocation.return_dbus_error('org.cua.WinRects.MoveResizeFailed', String(error));
    };
    try {
      if (
        !Number.isInteger(x) ||
        !Number.isInteger(y) ||
        !Number.isInteger(width) ||
        !Number.isInteger(height) ||
        width <= 0 ||
        height <= 0
      ) {
        return refuse('invalid_size',
          'Window coordinates must be integers and width and height must be positive integers');
      }
      const window = this._windowForId(id);
      if (!window) return missing();
      if (pid > 0) {
        const actualPid = window.get_pid();
        if (actualPid !== pid) {
          return reply({
            ok: false,
            error: 'owner_mismatch',
            actual_pid: actualPid,
            message: `Window ${id} belongs to pid ${actualPid}, not pid ${pid}`,
          });
        }
      }
      if (window.is_fullscreen())
        return refuse('fullscreen', 'Fullscreen window cannot be moved or resized');
      if (window.minimized)
        return refuse('minimized', 'Minimized window cannot be moved or resized');
      const before = window.get_frame_rect();
      const sameSize = width === before.width && height === before.height;
      const sameFrame = x === before.x && y === before.y && sameSize;
      if (sameFrame) return replyFrame(before);

      const wasMaximized =
        typeof window.is_maximized === 'function'
          ? Boolean(window.is_maximized())
          : Boolean(window.get_maximized?.());
      const wantsResize = !sameSize || wasMaximized;
      const wantsMove = x !== before.x || y !== before.y || wasMaximized;
      // Mutter's allows_resize() is always false while maximized.
      const canResize = wasMaximized
        ? window.resizeable !== false
        : typeof window.allows_resize !== 'function' || window.allows_resize();
      if (wantsResize && !canResize)
        return refuse('not_resizable', 'Window does not allow resizing');
      if (wantsMove && typeof window.allows_move === 'function' && !window.allows_move())
        return refuse('not_movable', 'Window does not allow moving');

      const apply = () => {
        if (wantsResize) window.move_resize_frame(true, x, y, width, height);
        else if (wantsMove) window.move_frame(true, x, y);
        replyFrame(window.get_frame_rect());
      };
      if (!wasMaximized) return apply();
      if (typeof window.is_maximized === 'function') window.unmaximize();
      else window.unmaximize(Meta.MaximizeFlags.BOTH);

      // Mutter 45–48 can skip a configure matching the still-maximized
      // frame while the client's restore configure is in flight.
      const restored = () => {
        const cur = window.get_frame_rect();
        return cur.width !== before.width || cur.height !== before.height;
      };
      if (!sameSize || restored()) return apply();

      const pending = this._pendingMoveResizes ??= new Set();
      let sizeId, unmanagedId, timer;
      const cancel = () => {
        if (cleanup())
          invocation.return_dbus_error('org.cua.WinRects.Disabled', 'WinRects extension disabled');
      };
      cleanup = () => {
        if (!pending.delete(cancel)) return false;
        if (sizeId) window.disconnect(sizeId);
        if (unmanagedId) window.disconnect(unmanagedId);
        if (timer) GLib.source_remove(timer);
        return true;
      };
      const stillMaximized = () =>
        typeof window.is_maximized === 'function'
          ? Boolean(window.is_maximized())
          : Boolean(window.get_maximized?.());
      const resume = () => {
        if (!pending.has(cancel)) return;
        try {
          if (!restored()) return;
          cleanup();
          if (this._windowForId(id) !== window || (pid > 0 && window.get_pid() !== pid)) {
            return invocation.return_dbus_error(
              'org.cua.WinRects.WindowLost',
              `Window ${id} is no longer the verified target after unmaximize`,
            );
          }
          if (
            window.is_fullscreen() ||
            window.minimized ||
            stillMaximized() ||
            (typeof window.allows_resize === 'function' && !window.allows_resize()) ||
            (typeof window.allows_move === 'function' && !window.allows_move())
          ) {
            return invocation.return_dbus_error(
              'org.cua.WinRects.StateChanged',
              `Window ${id} changed state while restoring after unmaximize`,
            );
          }
          apply();
        } catch (error) {
          fail(error);
        }
      };
      pending.add(cancel);
      if (typeof window.connect === 'function') {
        sizeId = window.connect('size-changed', () => resume());
        unmanagedId = window.connect('unmanaged', () => {
          if (cleanup()) {
            invocation.return_dbus_error(
              'org.cua.WinRects.WindowLost',
              `Window ${id} closed while restoring after unmaximize`,
            );
          }
        });
      }
      // Do not apply if restoration is still unproven: a late client restore
      // commit would otherwise shrink the window after readback confirmed it.
      timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 250, () => {
        timer = 0;
        if (cleanup()) {
          invocation.return_dbus_error(
            'org.cua.WinRects.RestorePending',
            `Window ${id} did not restore before MoveResize timeout`,
          );
        }
        return GLib.SOURCE_REMOVE;
      });
    } catch (error) {
      fail(error);
    }
  }
  MoveCursor(x, y) {
    if (!this._cursor) return;
    this._stopPath();
    const revealBadge = !this._cursor.visible;
    this._cursorX = x;
    this._cursorY = y;
    this._cursor.show();
    this._cursor.ease({
      x: x - ACTOR_CENTER,
      y: y - ACTOR_CENTER,
      duration: 480,
      mode: Clutter.AnimationMode.EASE_OUT_CUBIC,
    });
    this._positionBadge(x, y, 480);
    if (revealBadge) this._revealBadge();
  }
  ClickPulse(x, y) {
    if (!this._cursor) return;
    const revealBadge = !this._cursor.visible;
    // A move still settling onto the click point finishes by itself.
    const end = this._path?.samples[this._path.samples.length - 1];
    const settling = end && Math.hypot(end[1] - x, end[2] - y) <= 2;
    if (!settling) {
      this._stopPath();
      this._cursor.remove_all_transitions();
      this._cursorX = x;
      this._cursorY = y;
      this._cursor.set_position(x - ACTOR_CENTER, y - ACTOR_CENTER);
      this._positionBadge(x, y, 0);
    }
    if (['idle', 'navigate', 'click'].includes(this._action)) {
      this._setCursorState('click', this._delivery, this._target);
      this._cueRequested = false;
    }
    this._settleFloat();
    this._cursor.show();
    this._cursor.queue_repaint();
    if (revealBadge) this._revealBadge();
  }
  SetCursorColor(fillColor) {
    const match = /^#([0-9a-fA-F]{6})$/.exec(fillColor);
    if (!match) return;
    const rgb = Number.parseInt(match[1], 16);
    this._fillColor = [(rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff];
    this._fillColorCss = `#${match[1].toLowerCase()}`;
    if (this._badge) this._badge.set_style(badgeStyle(this._fillColor));
    this._deliveryChip?.queue_repaint();
    this._targetChip?.queue_repaint();
    if (this._glowSurface) this._glowSurface.finish();
    this._glowSurface = createGlowSurface(this._fillColor);
    if (this._cursor) this._cursor.queue_repaint();
  }
  SetCursorLook(lookJson) {
    const look = parseCursorLook(lookJson);
    if (!look) return;
    this._look = look;
    if (this._cursor) this._cursor.queue_repaint();
  }
  PlayCursorPath(trackJson) {
    if (!this._cursor) return;
    const track = parseCursorPath(trackJson);
    if (!track) return;
    const revealBadge = !this._cursor.visible;
    const now = nowSeconds();
    this._stopPath();
    this._cursor.remove_all_transitions();
    this._badge?.remove_all_transitions();
    // At rest the float carries on from the clock the track ends on.
    const end = track.samples[track.samples.length - 1][0];
    this._rest = { at: now + end, ...track.rest };
    const first = track.samples[0];
    this._placeCursor(first[1], first[2]);
    this._cursor.show();
    if (track.samples.length > 1) {
      this._path = { samples: track.samples, start: now };
      this._pathFrameId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, PATH_FRAME_MS, () => {
        if (!this._cursor || !this._path) {
          this._pathFrameId = 0;
          return GLib.SOURCE_REMOVE;
        }
        const t = nowSeconds() - this._path.start;
        const samples = this._path.samples;
        const [, x, y] = samplePath(samples, t);
        this._placeCursor(x, y);
        this._cursor.queue_repaint();
        if (t >= samples[samples.length - 1][0]) {
          this._path = null;
          this._pathFrameId = 0;
          return GLib.SOURCE_REMOVE;
        }
        return GLib.SOURCE_CONTINUE;
      });
    }
    this._cursor.queue_repaint();
    if (revealBadge) this._revealBadge();
  }
  // Float offset (points) and rotation (radians) painted at `now`.
  _pose(now) {
    if (this._path) {
      const [, , , dx, dy, rotation] = samplePath(this._path.samples, now - this._path.start);
      return { dx, dy, rotation };
    }
    return restingFloat(this._look, this._rest, now);
  }
  // RenderStateCore::settle_float: a click or cue at rest eases the float
  // out from where it is and holds it at 0. The phase runs on. A path in
  // flight already settles at its arrival.
  _settleFloat() {
    if (this._path || !this._look?.float) return;
    const now = nowSeconds();
    // Negative when a click cut a path short: the phase is linear in time.
    const elapsed = now - this._rest.at;
    const amp = restAmplitude(
      this._look.float,
      Math.max(0, this._rest.hold + elapsed),
      this._rest.from
    );
    this._rest = { at: now, phase: this._rest.phase + elapsed, hold: 0, from: amp };
  }
  _placeCursor(x, y) {
    this._cursorX = x;
    this._cursorY = y;
    this._cursor.set_position(Math.round(x - ACTOR_CENTER), Math.round(y - ACTOR_CENTER));
    this._positionBadge(x, y, 0);
  }
  _stopPath() {
    if (this._pathFrameId) {
      GLib.source_remove(this._pathFrameId);
      this._pathFrameId = 0;
    }
    this._path = null;
  }
  SetCursorState(action, delivery, target, active) {
    if (!ACTIONS.has(action)) return;
    if (active) {
      this._setCursorState(action, delivery, target);
      this._cueRequested = true;
      this._settleFloat();
    } else if (this._action === action && !ONE_SHOT_ACTIONS.has(action)) {
      this._endingAt = nowSeconds() + 0.4;
    }
  }
  SetSessionLabel(label) {
    if (!this._badgeLabel || !this._badge) return;
    this._badgeLabel.set_text(label);
    if (label.length === 0 || !this._cursor?.visible) {
      this._badgeLabel.hide();
      this._badgeRevealedAt = null;
      if (!this._delivery && !this._target) this._badge.hide();
      return;
    }
    if (this._cursorX !== null && this._cursorY !== null) {
      this._positionBadge(this._cursorX, this._cursorY, 0);
      this._revealBadge();
    }
  }
  _positionBadge(x, y, duration) {
    if (!this._badge) return;
    const [, naturalWidth] = this._badge.get_preferred_width(-1);
    const badgeX = Math.round(x - naturalWidth / 2);
    const badgeY = Math.round(y + BADGE_Y_OFFSET);
    if (duration > 0) {
      this._badge.ease({
        x: badgeX,
        y: badgeY,
        duration,
        mode: Clutter.AnimationMode.EASE_OUT_CUBIC,
      });
    } else {
      this._badge.set_position(badgeX, badgeY);
    }
  }
  _revealBadge() {
    if (!this._badge || !this._badgeLabel || this._badgeLabel.get_text().length === 0) return;
    this._badgeLabel.show();
    if (this._cursorX !== null && this._cursorY !== null)
      this._positionBadge(this._cursorX, this._cursorY, 0);
    this._badgeRevealedAt = nowSeconds();
    this._badge.opacity = 255;
    this._badge.show();
  }
  _setCursorState(action, delivery, target) {
    this._action = ACTIONS.has(action) ? action : 'idle';
    const nextDelivery = delivery ?? '';
    const nextTarget = target ?? '';
    if (nextDelivery || nextTarget) {
      this._delivery = nextDelivery;
      this._target = nextTarget;
      this._modifierFadeAt = null;
    } else if ((this._delivery || this._target) && this._modifierFadeAt === null) {
      this._modifierFadeAt = nowSeconds();
    }
    this._updateModifierChips();
    this._actionStarted = nowSeconds();
    this._endingAt = null;
    if (this._cursor) this._cursor.queue_repaint();
    if (this._cursorX !== null && this._cursorY !== null)
      this._positionBadge(this._cursorX, this._cursorY, 0);
  }
  _updateModifierChips() {
    if (this._deliveryChip) {
      this._deliveryChip.visible = this._delivery.length > 0;
      this._deliveryChip.queue_repaint();
    }
    if (this._targetChip) {
      this._targetChip.visible = this._target.length > 0;
      this._targetChip.queue_repaint();
    }
  }
  HideCursor() {
    this._stopPath();
    if (this._cursor) this._cursor.hide();
    if (this._badge) this._badge.hide();
    this._badgeRevealedAt = null;
    this._modifierFadeAt = null;
    this._delivery = '';
    this._target = '';
    this._updateModifierChips();
  }
}
