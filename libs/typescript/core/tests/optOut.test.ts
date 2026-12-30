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

it('does not send events from before disable() when enable() follows at once', async () => {
  const telemetry = await start();
  void telemetry.disable();
  telemetry.enable();
  await telemetry.shutdown();
  expect(send).not.toHaveBeenCalled();
});

it('sends events again after disable() and enable()', async () => {
  const telemetry = await start();
  void telemetry.disable();
  telemetry.enable();
  await new Promise((resolve) => setTimeout(resolve, 20));
  telemetry.recordEvent('after');
  await telemetry.shutdown();
  expect(send).toHaveBeenCalledTimes(1);
});

it('drops pending events when the user turns telemetry off for the machine', async () => {
  const telemetry = await start();
  fs.mkdirSync(path.join(home, '.cua'));
  fs.writeFileSync(path.join(home, '.cua', 'config.toml'), '[telemetry]\nenabled = "off"\n');
  await telemetry.shutdown();
  expect(send).not.toHaveBeenCalled();
});

it('drops an event that PostHog is still preparing', async () => {
  const telemetry = new Telemetry({ env: {}, homeDir: home });
  telemetry.recordEvent('before');
  void telemetry.disable();
  telemetry.enable();
  await telemetry.shutdown();
  expect(send).not.toHaveBeenCalled();
});

it('drops events that shutdown() is still sending on disable(), even if enable() follows', async () => {
  const telemetry = await start();
  const closing = telemetry.shutdown();
  void telemetry.disable();
  telemetry.enable();
  await closing;
  expect(send).not.toHaveBeenCalled();
});

it('says that flush() did not send when the user turned telemetry off for the machine', async () => {
  const telemetry = await start();
  fs.mkdirSync(path.join(home, '.cua'));
  fs.writeFileSync(path.join(home, '.cua', 'config.toml'), '[telemetry]\nenabled = "off"\n');
  expect(await telemetry.flush()).toBe(false);
  expect(send).not.toHaveBeenCalled();
});

it('stops an upload in progress on disable(), and sends later events after enable()', async () => {
  const telemetry = await start();
  let upload: AbortSignal | null | undefined;
  send.mockImplementationOnce(
    (_url, init) =>
      new Promise((_, reject) => {
        upload = init.signal;
        upload?.addEventListener('abort', () => reject(new Error('aborted')));
      })
  );
  void telemetry.flush();
  await vi.waitFor(() => expect(upload).toBeDefined());

  const disabled = vi.fn();
  void telemetry.disable().then(disabled);
  expect(upload?.aborted).toBe(true);
  await vi.waitFor(() => expect(disabled).toHaveBeenCalled(), { timeout: 500 });

  telemetry.enable();
  telemetry.recordEvent('after');
  await telemetry.shutdown();
  expect(send).toHaveBeenCalledTimes(2);
});
