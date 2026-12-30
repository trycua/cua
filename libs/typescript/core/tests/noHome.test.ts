// A user without a home directory, such as an arbitrary user id in a container.
import * as fs from 'node:fs';
import * as path from 'node:path';
import { expect, it, vi } from 'vitest';
import { type PostHogLike, Telemetry } from '../src/';

vi.mock('node:os', async (original) => ({
  ...(await original<typeof import('node:os')>()),
  homedir: () => {
    throw new Error('ENOENT: no such file or directory, uv_os_homedir');
  },
}));

it('does not crash the program, nor write to its current directory', () => {
  const capture = vi.fn();
  const clientFactory = () => ({ capture }) as unknown as PostHogLike;
  const config = path.resolve('.config');
  expect(fs.existsSync(config)).toBe(false);

  const telemetry = new Telemetry({ env: {}, clientFactory });
  telemetry.recordEvent('evt');

  expect(capture).toHaveBeenCalledTimes(1);
  expect(capture.mock.calls[0][0].distinctId).toMatch(/^[0-9a-f-]{36}$/);
  expect(fs.existsSync(config)).toBe(false);
});
