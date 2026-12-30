// The real PostHog client with a fake network: what reaches the server, and when.
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { gunzipSync } from 'node:zlib';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { Telemetry } from '../src/';

interface SentEvent {
  event: string;
  properties: Record<string, unknown>;
}

let sent: SentEvent[];
let home: string;
let telemetry: Telemetry;

beforeEach(() => {
  sent = [];
  vi.stubGlobal('fetch', async (_url: string, init: RequestInit) => {
    const body = Buffer.from(await new Response(init.body).arrayBuffer());
    const json = body[0] === 0x1f ? gunzipSync(body) : body;
    sent.push(...JSON.parse(json.toString('utf-8')).batch);
    return new Response('{}');
  });
  home = fs.mkdtempSync(path.join(os.tmpdir(), 'cua-telemetry-test-'));
  telemetry = new Telemetry({ env: {}, homeDir: home });
});

afterEach(async () => {
  await telemetry.shutdown();
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
  fs.rmSync(home, { recursive: true, force: true });
});

const names = () => sent.map((e) => e.event);

it('has sent the events recorded just before flush() when it resolves', async () => {
  telemetry.recordEvent('evt');
  expect(await telemetry.flush()).toBe(true);
  expect(names()).toEqual(['evt', 'telemetry_counters']);
});

it.each([
  ['a BigInt', () => ({ size: 1n })],
  [
    'a circular object',
    () => {
      const node: Record<string, unknown> = {};
      node.self = node;
      return { node };
    },
  ],
])('still sends other events after one with %s', async (_name, properties) => {
  telemetry.recordEvent('bad', properties());
  telemetry.recordEvent('good');
  await telemetry.shutdown();
  expect(names()).toEqual(['good', 'telemetry_counters']);
});

it('counts names that every object inherits', async () => {
  for (const name of ['constructor', 'toString', '__proto__']) telemetry.increment(name, 2);
  await telemetry.shutdown();
  const counters = sent[0].properties.counters as Record<string, unknown>;
  expect(Object.entries(counters)).toEqual([
    ['constructor', 2],
    ['toString', 2],
    ['__proto__', 2],
  ]);
});

it('reports its own version, not that of the program that uses it', async () => {
  vi.stubEnv('npm_package_version', '9.9.9-host');
  telemetry.recordEvent('evt');
  await telemetry.shutdown();
  expect(sent[0].properties.version).toBe('test');
});

it.each([
  ['off', []],
  ['0', []],
  ['100%', ['evt', 'telemetry_counters']],
  ['', ['evt', 'telemetry_counters']],
])('with a sample rate of "%s" sends %j', async (rate, expected) => {
  const sampled = new Telemetry({ env: { CUA_TELEMETRY_SAMPLE_RATE: rate }, homeDir: home });
  sampled.recordEvent('evt');
  await sampled.shutdown();
  expect(names()).toEqual(expected);
});

it('sends what is counted after shutdown()', async () => {
  await telemetry.shutdown();
  telemetry.increment('clicks');
  await telemetry.shutdown();
  expect(sent.map((e) => e.properties.counters)).toEqual([{ clicks: 1 }]);
});
