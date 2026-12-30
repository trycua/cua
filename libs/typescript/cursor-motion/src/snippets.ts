/** The TypeScript that plays a motion. */
import { DEFAULT_PARAMS, motionParams, type MotionParams } from './params';
import type { MotionSpec } from './spec';
import { EFFECT_NAMES } from './style';

/** Six significant digits: hides float noise and keeps small values. */
const round = (v: number) => Number(v.toPrecision(6));

/** `v` as TypeScript. JSON has no infinity and would print `null` for it. */
const literal = (v: unknown): string =>
  JSON.stringify(v, (_, x) => (x === Infinity || x === -Infinity ? `\0${x}` : x), 2).replace(
    /"\\u0000(-?Infinity)"/g,
    '$1'
  );

/** Knobs that differ from the defaults, rounded for display. */
function changedKnobs(p: MotionParams): Partial<MotionParams> {
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(DEFAULT_PARAMS) as (keyof MotionParams)[]) {
    if (key === 'effects') continue;
    const v = p[key];
    if (v !== DEFAULT_PARAMS[key]) out[key] = typeof v === 'number' ? round(v) : v;
  }
  const effects = Object.fromEntries(
    EFFECT_NAMES.filter((n) => p.effects[n] != null).map((n) => [n, p.effects[n]])
  );
  if (Object.keys(effects).length) out.effects = effects;
  return out as Partial<MotionParams>;
}

/** TypeScript for planning these params with `@trycua/cursor-motion`. */
export function paramsSnippet(params: Partial<MotionParams>): string {
  return [
    "import { planMove } from './vendor/cua-cursor-motion.js';",
    '',
    `const params = ${literal(changedKnobs(motionParams(params)))};`,
    'const trajectory = planMove(params, { from, to, target });',
  ].join('\n');
}

/** TypeScript for a custom spec. */
export function specSnippet(spec: MotionSpec): string {
  const r = (v: unknown): unknown =>
    typeof v === 'number'
      ? round(v)
      : v && typeof v === 'object'
        ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, r(x)]))
        : v;
  return [
    "import { planSpec, type MotionSpec } from './vendor/cua-cursor-motion.js';",
    '',
    `const spec: MotionSpec = ${literal(r(spec))};`,
    'const trajectory = planSpec(spec, { from, to, target });',
  ].join('\n');
}
