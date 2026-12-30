// HOME set to an empty string, as some service managers and containers do.
import * as fs from 'node:fs';
import * as path from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { type PostHogLike, Telemetry } from '../src/';

const account = vi.hoisted(() => ({ home: '' }));

vi.mock('node:os', async (original) => {
  const os = await original<typeof import('node:os')>();
  return {
    ...os,
    homedir: () => '', // what Node returns then
    userInfo: () => ({ ...os.userInfo(), homedir: account.home }),
  };
});

beforeEach(async () => {
  const { tmpdir } = await import('node:os');
  account.home = fs.mkdtempSync(path.join(tmpdir(), 'cua-telemetry-test-'));
});

afterEach(() => fs.rmSync(account.home, { recursive: true, force: true }));

const make = () => {
  const capture = vi.fn();
  const clientFactory = () => ({ capture }) as unknown as PostHogLike;
  return { capture, telemetry: new Telemetry({ env: { HOME: '' }, clientFactory }) };
};

it("honors the machine setting in the account's home", () => {
  fs.mkdirSync(path.join(account.home, '.cua'));
  fs.writeFileSync(
    path.join(account.home, '.cua', 'config.toml'),
    '[telemetry]\nenabled = "off"\n'
  );
  expect(make().telemetry.enabled).toBe(false);
});

it('keeps one installation id across runs', () => {
  const ids = [make(), make()].map(({ capture, telemetry }) => {
    telemetry.recordEvent('evt');
    return capture.mock.calls[0][0].distinctId;
  });
  expect(ids[0]).toBe(ids[1]);
});
