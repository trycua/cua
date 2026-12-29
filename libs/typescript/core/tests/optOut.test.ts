// The real PostHog client with a fake network: what was collected before an opt-out must not be sent.
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { Telemetry } from '../src/';

const send = vi.fn(async (_url: string, _init: RequestInit) => new Response('{}'));
let home: string;

beforeEach(() => {
  vi.stubGlobal('fetch', send.mockClear());
  home = fs.mkdtempSync(path.join(os.tmpdir(), 'cua-telemetry-test-'));
});

afterEach(() => {
  vi.unstubAllGlobals();
  fs.rmSync(home, { recursive: true, force: true });
});

async function start(env: Record<string, string> = {}) {
  const telemetry = new Telemetry({ env, homeDir: home });
  telemetry.recordEvent('before');
  // PostHog prepares an event asynchronously before it queues it
  await new Promise((resolve) => setTimeout(resolve, 20));
  return telemetry;
}

it('sends events while telemetry is on', async () => {
  await (await start()).shutdown();
  expect(send).toHaveBeenCalled();
});

it('drops pending events on disable()', async () => {
  const telemetry = await start();
  await telemetry.disable();
  await telemetry.shutdown();
  expect(send).not.toHaveBeenCalled();
});

it('does not send events from before disable() after enable()', async () => {
  const telemetry = await start();
  await telemetry.disable();
  telemetry.enable();
  await telemetry.shutdown();
  expect(send).not.toHaveBeenCalled();
});

it('drops pending events when an opt-out appears in the environment', async () => {
  const env: Record<string, string> = {};
  const telemetry = await start(env);
  env.DO_NOT_TRACK = '1';
  await telemetry.shutdown();
  expect(send).not.toHaveBeenCalled();
});
