import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  defaultSpec,
  MOTION_STYLES,
  MotionPlayer,
  type MotionParams,
  type PlayerOptions,
  planMove,
  planSpec,
} from '../src/index';

let frames: Map<number, FrameRequestCallback>;
let now: number;

// Run the frames that are due, as a browser would, `count` times.
function runFrames(count: number) {
  for (let i = 0; i < count; i++) {
    now += 50;
    for (const [id, callback] of [...frames]) {
      frames.delete(id);
      callback(now);
    }
  }
}

function createPlayer(options?: PlayerOptions) {
  const gradient = { addColorStop: () => {} };
  const context = new Proxy({} as Record<string, unknown>, {
    get: (target, key: string) =>
      target[key] ?? (key === 'createRadialGradient' ? () => gradient : () => {}),
  });
  const canvas = { clientWidth: 800, clientHeight: 600, getContext: () => context };
  return new MotionPlayer(canvas as unknown as HTMLCanvasElement, options);
}

beforeEach(() => {
  frames = new Map();
  now = 0;
  let next = 1;
  vi.stubGlobal('window', { devicePixelRatio: 1 });
  vi.stubGlobal('Path2D', class {});
  vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => {
    frames.set(next, callback);
    return next++;
  });
  vi.stubGlobal('cancelAnimationFrame', (id: number) => frames.delete(id));
});
afterEach(() => vi.unstubAllGlobals());

const isSettled = async (promise: Promise<void>) => {
  let settled = false;
  void promise.then(() => (settled = true));
  await new Promise((resolve) => setTimeout(resolve));
  return settled;
};

describe('MotionPlayer', () => {
  it('stops when it is destroyed while drawing a frame', () => {
    const player = createPlayer({ drawScene: () => player.destroy() });
    runFrames(1);
    expect(frames.size).toBe(0);
  });

  it('does not leave a move waiting forever when it is destroyed', async () => {
    const player = createPlayer();
    const move = player.moveTo({ x: 300, y: 200 });
    runFrames(1);
    player.destroy();
    expect(await isSettled(move)).toBe(true);
    expect(await isSettled(player.moveTo({ x: 10, y: 10 }))).toBe(true);
  });

  it('finishes the move after an error in drawScene', async () => {
    let failures = 1;
    const player = createPlayer({
      drawScene: () => {
        if (failures-- > 0) throw new Error('scene');
      },
    });
    const move = player.moveTo({ x: 300, y: 200 });
    expect(() => runFrames(1)).toThrow('scene');
    runFrames(60);
    expect(await isSettled(move)).toBe(true);
    expect(player.pos).toEqual({ x: 300, y: 200 });
  });

  it('refuses a point that is not a number and keeps the current move', async () => {
    const player = createPlayer();
    const move = player.moveTo({ x: 300, y: 200 });
    expect(() => player.moveTo({ x: Number.NaN, y: 0 })).toThrow(RangeError);
    expect(() => player.place({ x: 0, y: Number.POSITIVE_INFINITY })).toThrow(RangeError);
    expect(await isSettled(move)).toBe(false);
    runFrames(60);
    expect(await isSettled(move)).toBe(true);
    expect(player.pos).toEqual({ x: 300, y: 200 });
  });

  it('refuses a motion that is not a number and can still move', async () => {
    const player = createPlayer();
    expect(() => player.moveTo({ x: 300, y: 200 }, { params: { arcSize: Number.NaN } })).toThrow(
      RangeError
    );
    const move = player.moveTo({ x: 300, y: 200 });
    runFrames(60);
    expect(await isSettled(move)).toBe(true);
    expect(player.pos).toEqual({ x: 300, y: 200 });
  });

  it('reaches the target of a move that takes no time', async () => {
    const player = createPlayer();
    const spec = { ...defaultSpec(), duration: { type: 'fixed' as const, ms: 0 } };
    const move = player.moveTo({ x: 300, y: 200 }, { spec });
    runFrames(3);
    expect(await isSettled(move)).toBe(true);
    expect(player.pos).toEqual({ x: 300, y: 200 });
  });
});

describe('planMove', () => {
  const from = { x: 0, y: 0 };
  const to = { x: 500, y: 300 };

  it.each([
    { from: { x: Number.NaN, y: 0 }, to },
    { from, to: { x: 500, y: Number.NEGATIVE_INFINITY } },
    { from, to, fromHeading: Number.NaN },
    { from, to, endHeading: Number.NaN },
  ])('refuses %j', (request) => {
    expect(() => planMove({ style: 'signature_arc' }, request)).toThrow(RangeError);
    expect(() => planMove({ style: 'classic' }, request)).toThrow(RangeError);
  });

  it.each(MOTION_STYLES)('takes the default for a param that is undefined (%s)', (style) => {
    const unset: Partial<MotionParams> = {
      timing: undefined,
      effects: undefined,
      startHandle: undefined,
      endHandle: undefined,
      arcSize: undefined,
      arcFlow: undefined,
      spring: undefined,
      glideDurationMs: undefined,
      peakSpeed: undefined,
      minStartSpeed: undefined,
      minEndSpeed: undefined,
      turnRadius: undefined,
    };
    expect(planMove({ style, ...unset }, { from, to })).toEqual(planMove({ style }, { from, to }));
  });

  it.each<Partial<MotionParams>>([
    { arcSize: Number.NaN },
    { timing: 'fixed', glideDurationMs: Number.POSITIVE_INFINITY },
    { style: 'classic', spring: Number.NaN },
    { style: 'classic', peakSpeed: Number.NaN },
  ])('refuses params that give no finite motion: %o', (params) => {
    expect(() => planMove(params, { from, to })).toThrow(RangeError);
  });

  it.each<Partial<MotionParams>>([{ minStartSpeed: 0 }, { minEndSpeed: 0 }])(
    'classic does not stall with %j',
    (params) => {
      const trajectory = planMove({ style: 'classic', ...params }, { from, to });
      expect(trajectory.arrivalT).toBeLessThan(5);
      expect(trajectory.end()).toMatchObject(to);
    }
  );
});

describe('planSpec', () => {
  it('refuses a duration that is not a number', () => {
    const spec = { ...defaultSpec(), duration: { type: 'fixed' as const, ms: Number.NaN } };
    expect(() => planSpec(spec, { from: { x: 0, y: 0 }, to: { x: 500, y: 300 } })).toThrow(
      RangeError
    );
  });
});
