import { describe, expect, it } from 'vitest';
import { planMove, planSpec, specForStyle, MOTION_STYLES } from '../src/index';

describe('api', () => {
  it('the arc styles are specs', () => {
    const req = { from: { x: 80, y: 640 }, to: { x: 900, y: 120 } };
    for (const style of ['signature_arc', 'spring_settle', 'comet_swoop'] as const) {
      const spec = specForStyle(style, { arcSize: 0.4 })!;
      // A raw spec matches the planned move under native timing; the default (steady) adds a floor.
      expect(planSpec(spec, req).samples).toEqual(
        planMove({ style, arcSize: 0.4, timing: 'native' }, req).samples
      );
    }
    expect(specForStyle('magnetic')).toBeNull();
  });

  it('every style lands on the target', () => {
    for (const style of MOTION_STYLES) {
      const traj = planMove({ style }, { from: { x: 0, y: 0 }, to: { x: 500, y: 300 } });
      expect(traj.end()).toMatchObject({ x: 500, y: 300 });
      expect(traj.arrivalT).toBeLessThanOrEqual(traj.duration());
    }
  });
});
