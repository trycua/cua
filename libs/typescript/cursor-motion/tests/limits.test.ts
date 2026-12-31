// Inputs at the edge of what the planner takes: far, long, tiny, straight or not a number.
import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import {
  defaultSpec,
  DEFAULT_TRAIL,
  effects,
  MOTION_TIMINGS,
  type MotionParams,
  type MotionSpec,
  paramsSnippet,
  planDubins,
  planMove,
  planSpec,
  specSnippet,
  type Trajectory,
  wrapAngle,
} from '../src/index';

const from = { x: 0, y: 0 };
const to = { x: 500, y: 0 };

/** The fastest the tip goes between two samples, pt/s. */
const topSpeed = ({ samples }: Trajectory) =>
  Math.max(
    ...samples.slice(1).map((b, i) => {
      const a = samples[i]!;
      return Math.hypot(b.x - a.x, b.y - a.y) / (b.t - a.t);
    })
  );

describe('long moves', () => {
  it.each([6000, 20_000, 1e6])('magnetic glides all of %d pt', (x) => {
    const trajectory = planMove({ style: 'magnetic' }, { from, to: { x, y: 0 } });
    expect(topSpeed(trajectory)).toBeLessThan(x);
    expect(trajectory.end()).toMatchObject({ x, y: 0 });
  });

  it('classic takes the whole of a long fixed time', () => {
    const trajectory = planMove({ style: 'classic', glideDurationMs: 300_000 }, { from, to });
    expect(trajectory.arrivalT).toBeCloseTo(300, 1);
  });

  it('classic glides all the way at its lowest speed', () => {
    const slow = { peakSpeed: 0, minStartSpeed: 0, minEndSpeed: 0 };
    const far = { x: 20_000, y: 0 };
    expect(topSpeed(planMove({ style: 'classic', ...slow }, { from, to: far }))).toBeLessThan(100);
  });
});

it('magnetic takes the asked time over a fraction of a point', () => {
  const trajectory = planMove(
    { style: 'magnetic', timing: 'fixed', glideDurationMs: 600 },
    { from, to: { x: 0.3, y: 0 } }
  );
  expect(trajectory.duration()).toBeCloseTo(0.6);
  expect(trajectory.snapT).toBeLessThanOrEqual(trajectory.duration());
});

describe('planDubins', () => {
  it.each([
    [0.0137, 2],
    [0.0274, 3],
    [0.1096, 9],
  ])('does not circle on a straight line at %d rad', (heading, d) => {
    const x = 3 + Math.cos(heading) * d;
    const y = 7 + Math.sin(heading) * d;
    expect(planDubins(3, 7, heading, x, y, heading, 80).length).toBeCloseTo(d);
  });

  it('turns to a heading of many turns by the short way', () => {
    const heading = 1e9;
    const end = planDubins(0, 0, 0, 0, 0, heading, 80).sample(1).heading;
    expect(Math.abs(end)).toBeLessThanOrEqual(Math.PI);
    expect(Math.cos(end)).toBeCloseTo(Math.cos(heading), 5);
    expect(Math.sin(end)).toBeCloseTo(Math.sin(heading), 5);
  });
});

describe('classic timing modes', () => {
  it('deliberate rescales classic to the deliberate formula', () => {
    const req = { from: { x: 0, y: 0 }, to: { x: 500, y: 0 } };
    const native = planMove({ style: 'classic', timing: 'native' }, req);
    const deliberate = planMove({ style: 'classic', timing: 'deliberate' }, req);
    expect(deliberate.duration()).not.toBeCloseTo(native.duration(), 1);
    const want = Math.min(Math.max(400 + 120 * Math.log2(500 / 24 + 1), 450), 1300) / 1000;
    expect(deliberate.duration()).toBeCloseTo(want, 2);
    expect(deliberate.end()).toMatchObject({ x: 500, y: 0 });
  });

  it('deliberate rescales classic with a known target', () => {
    const req = {
      from: { x: 100, y: 100 },
      to: { x: 600, y: 420 },
      target: [560, 400, 80, 40] as [number, number, number, number],
    };
    const native = planMove({ style: 'classic', timing: 'native' }, req);
    const deliberate = planMove({ style: 'classic', timing: 'deliberate' }, req);
    const d = Math.hypot(500, 320);
    const want = Math.min(Math.max(400 + 120 * Math.log2(d / 40 + 1), 450), 1300) / 1000;
    expect(deliberate.duration()).toBeCloseTo(want, 2);
    expect(deliberate.duration()).toBeLessThan(native.duration());
    expect(deliberate.end()).toMatchObject({ x: 600, y: 420 });
  });

  it('floor does not shrink a classic move whose settle exceeds it', () => {
    const req = { from: { x: 0, y: 0 }, to: { x: 500, y: 0 } };
    const native = planMove({ style: 'classic', timing: 'native' }, req);
    for (const timing of ['relaxed', 'steady', 'calm'] as const) {
      const floored = planMove({ style: 'classic', timing }, req);
      expect(floored.duration()).toBeCloseTo(native.duration(), 4);
    }
  });
});

it('wrapAngle gives PI for half a turn either way', () => {
  expect(wrapAngle(Math.PI)).toBe(Math.PI);
  expect(wrapAngle(-Math.PI)).toBe(Math.PI);
});

it.each<Partial<MotionParams>>([
  { turnRadius: Number.NaN },
  { glideDurationMs: Number.NaN },
  { glideDurationMs: Number.POSITIVE_INFINITY },
  { spring: -1 },
])('classic refuses %o', (params) => {
  expect(() => planMove({ style: 'classic', ...params }, { from, to })).toThrow(RangeError);
});

it('refuses a speed curve that is not a number', () => {
  const ease = { type: 'cubic_bezier' as const, x1: Number.NaN, y1: 0, x2: 0.1, y2: 1 };
  expect(() => planSpec({ ...defaultSpec(), ease }, { from, to })).toThrow(RangeError);
});

it.each([-1, 1.5, Number.NaN])('refuses a glide that ends at %d of the move', (glideEnd) => {
  const settle = {
    type: 'spring' as const,
    amount: 0.05,
    maxPt: 6,
    cycles: 1.3,
    decay: 2.6,
    start: 0.55,
    glideEnd,
  };
  expect(() => planSpec({ ...defaultSpec(), settle }, { from, to })).toThrow(RangeError);
});

it('a trail with a fractional number of steps reaches the cursor', () => {
  const spec = { ...defaultSpec(), trail: { ...DEFAULT_TRAIL, steps: 2.4 } };
  const trajectory = planSpec(spec, { from, to });
  const t = trajectory.duration() * 0.3;
  const tip = trajectory.sampleAt(t);
  const head = effects.trail(trajectory, t).at(-1)!;
  expect(head.b[0]).toBeCloseTo(tip.x + Math.cos(tip.heading) * DEFAULT_TRAIL.anchorOffset);
  expect(head.alpha).toBeCloseTo(DEFAULT_TRAIL.alpha);
});

describe('snippets', () => {
  /** The object literal a snippet assigns. */
  const valueIn = (snippet: string) =>
    new Function(`return (${/ = (\{[^]*?\n?\});\n/.exec(snippet)![1]})`)();

  it('keep a limit of infinity and small values', () => {
    const spec: MotionSpec = {
      ...defaultSpec(),
      settle: { type: 'follow_through', amount: 0.0004, maxPt: Number.POSITIVE_INFINITY, at: 0.8 },
    };
    expect(valueIn(specSnippet(spec))).toEqual(spec);
    expect(valueIn(paramsSnippet({ arcSize: 0.0004 }))).toEqual({ arcSize: 0.0004 });
  });

  it('hide float noise', () => {
    expect(valueIn(paramsSnippet({ arcSize: 0.1 + 0.2 }))).toEqual({ arcSize: 0.3 });
  });
});

it('the playground offers every timing', () => {
  const html = readFileSync(new URL('../playground/index.html', import.meta.url), 'utf8');
  const select = /<select id="timing">([^]*?)<\/select>/.exec(html)![1]!;
  expect([...select.matchAll(/value="(\w+)"/g)].map((m) => m[1])).toEqual(MOTION_TIMINGS);
});
